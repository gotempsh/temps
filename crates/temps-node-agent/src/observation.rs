// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! This agent process's [`ObservationStamp`]s: one per observation of its
//! containers' overlay addresses (a heartbeat report, a status answer, a
//! create answer), in the order it made them. The control plane orders
//! what it is told by them, never by when it heard it (see
//! [`temps_service_protocol::observation`]).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex as StdMutex, Weak};
use std::time::Duration;

use temps_service_protocol::ObservationStamp;

/// This process's identifier, chosen at random when it first stamps.
static BOOT: LazyLock<String> = LazyLock::new(|| uuid::Uuid::new_v4().to_string());

/// The last sequence handed out by [`next`].
static SEQ: AtomicU64 = AtomicU64::new(0);

/// The stamp of an observation made now: later than every stamp this
/// process handed out before. A read of Docker takes it through
/// [`observe_container`] or [`observe_all`], so stamps follow the order
/// the reads were made in.
pub fn next() -> ObservationStamp {
    ObservationStamp {
        boot: BOOT.clone(),
        seq: SEQ.fetch_add(1, Ordering::Relaxed) + 1,
    }
}

/// Held shared by a read of one container and exclusively by the
/// heartbeat's listing of all of them: the listing and a container read
/// never overlap, so their stamps follow the order they read Docker.
static ALL_CONTAINERS: LazyLock<tokio::sync::RwLock<()>> =
    LazyLock::new(|| tokio::sync::RwLock::new(()));

/// One lock per container being read, so two reads of one container are
/// stamped in the order they read it, and reads of different containers
/// still run side by side. Entries go once nothing holds them.
static CONTAINERS: LazyLock<StdMutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(|| StdMutex::new(HashMap::new()));

/// The lock of container `name`, shared with every read of it in progress.
fn container_lock(name: &str) -> Arc<tokio::sync::Mutex<()>> {
    // Held only to look the entry up, never across an await. A panic while
    // it was held left the map whole (it only inserts and prunes).
    let mut locks = CONTAINERS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(lock) = locks.get(name).and_then(Weak::upgrade) {
        return lock;
    }
    locks.retain(|_, lock| lock.strong_count() > 0);
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    locks.insert(name.to_string(), Arc::downgrade(&lock));
    lock
}

/// How long a read of one container (a Docker inspect) may take under its
/// lock. A Docker that does not answer for one container fails that read
/// instead of holding up the others, and the heartbeat's listing.
pub const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the heartbeat's listing waits for the reads of single
/// containers in progress before it goes without addresses for this beat.
pub const LISTING_LOCK_WAIT: Duration = Duration::from_secs(2);

/// How long the heartbeat's listing of every container may take.
pub const LISTING_TIMEOUT: Duration = Duration::from_secs(5);

/// Why a read of Docker was not made, or not stamped.
#[derive(Debug, thiserror::Error)]
pub enum ObserveError {
    #[error("reading container {container} from Docker took longer than {timeout:?}")]
    ReadTimedOut {
        container: String,
        timeout: Duration,
    },
    #[error(
        "reads of single containers kept Docker busy for {waited:?}; the overlay address \
         listing was skipped for this heartbeat"
    )]
    ListingLockBusy { waited: Duration },
    #[error("listing the containers' overlay addresses took longer than {timeout:?}")]
    ListingTimedOut { timeout: Duration },
}

/// Read container `name` (`read`, a Docker inspect) and stamp what it read
/// before any other read of it starts: a read that waited for Docker longer
/// cannot be stamped after one that started later and read a newer state.
/// Reads of other containers are not held back; the heartbeat's listing
/// ([`observe_all`]) is, but only while a read is with Docker: a read
/// waiting for its container's lock does not hold the listing up, and a
/// read with Docker gives up after [`READ_TIMEOUT`].
pub async fn observe_container<T>(
    name: &str,
    read: impl std::future::Future<Output = T>,
) -> Result<(T, ObservationStamp), ObserveError> {
    let lock = container_lock(name);
    let _container = lock.lock().await;
    let _all = ALL_CONTAINERS.read().await;
    let value = tokio::time::timeout(READ_TIMEOUT, read)
        .await
        .map_err(|_| ObserveError::ReadTimedOut {
            container: name.to_string(),
            timeout: READ_TIMEOUT,
        })?;
    Ok((value, next()))
}

/// Why a read of one container through [`observe_fallible`] gave nothing:
/// it timed out under its lock, or Docker answered with an error.
#[derive(Debug, thiserror::Error)]
pub enum ObservedError<E: std::error::Error + 'static> {
    #[error(transparent)]
    Observe(#[from] ObserveError),
    #[error("reading container {container} from Docker failed: {source}")]
    Read {
        container: String,
        #[source]
        source: E,
    },
}

/// [`observe_container`] for a read that can fail (a Docker inspect): its
/// value, or why there is none ([`ObservedError`], keeping the read's own
/// error), and the stamp of a read that was made (`None` for one that
/// timed out).
pub async fn observe_fallible<T, E: std::error::Error + 'static>(
    name: &str,
    read: impl std::future::Future<Output = Result<T, E>>,
) -> (Result<T, ObservedError<E>>, Option<ObservationStamp>) {
    match observe_container(name, read).await {
        Ok((read, stamp)) => (
            read.map_err(|source| ObservedError::Read {
                container: name.to_string(),
                source,
            }),
            Some(stamp),
        ),
        Err(timed_out) => (Err(ObservedError::Observe(timed_out)), None),
    }
}

/// Read every container (`read`, the heartbeat's listing) and stamp what it
/// read, with no read of one container ([`observe_container`]) in progress
/// meanwhile. Bounded so it never holds the heartbeat up: it waits at most
/// [`LISTING_LOCK_WAIT`] for reads in progress and [`LISTING_TIMEOUT`] for
/// the listing, and fails otherwise (the beat goes without addresses).
pub async fn observe_all<T>(
    read: impl std::future::Future<Output = T>,
) -> Result<(T, ObservationStamp), ObserveError> {
    let _all = tokio::time::timeout(LISTING_LOCK_WAIT, ALL_CONTAINERS.write())
        .await
        .map_err(|_| ObserveError::ListingLockBusy {
            waited: LISTING_LOCK_WAIT,
        })?;
    let value = tokio::time::timeout(LISTING_TIMEOUT, read)
        .await
        .map_err(|_| ObserveError::ListingTimedOut {
            timeout: LISTING_TIMEOUT,
        })?;
    Ok((value, next()))
}

/// What the control plane last accepted from a heartbeat's address report,
/// and how many status or create answers have named another address for a
/// container since: the control plane may have stored and published that
/// one, so the heartbeat cannot skip an unchanged listing until a report
/// made after them is accepted.
#[derive(Default)]
struct Reported {
    addresses: HashMap<String, String>,
    answers_other: u64,
    covered: u64,
}

static REPORTED: LazyLock<StdMutex<Reported>> = LazyLock::new(Default::default);

fn reported() -> std::sync::MutexGuard<'static, Reported> {
    // Never held across an await; a panic while held left plain data.
    REPORTED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A status or create answer named `ip` for `container`.
pub fn answered(container: &str, ip: &str) {
    let mut reported = reported();
    if reported.addresses.get(container).map(String::as_str) != Some(ip) {
        reported.answers_other += 1;
    }
}

/// A mark of the answers made so far, taken before the heartbeat lists the
/// addresses it may report.
pub fn answers_mark() -> u64 {
    reported().answers_other
}

/// The control plane accepted the heartbeat's report of `addresses`, listed
/// after `mark` ([`answers_mark`]) was taken.
pub fn report_accepted(addresses: &[crate::overlay_addresses::OverlayAddress], mark: u64) {
    let mut reported = reported();
    reported.addresses = addresses
        .iter()
        .map(|a| (a.container_name.clone(), a.ip.clone()))
        .collect();
    reported.covered = reported.covered.max(mark);
}

/// Whether an answer named another address than the last accepted report
/// since that report was listed.
pub fn answered_other_since_report() -> bool {
    let reported = reported();
    reported.answers_other > reported.covered
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::oneshot;

    /// The locks are the process's: tests that hold them run one at a time,
    /// or one's listing queued for the write lock holds back another's read.
    static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// A container whose inspect hangs does not hold the heartbeat up: the
    /// listing gives up within a bounded wait (and the beat goes without
    /// addresses), and the hung inspect itself times out. A read waiting
    /// for that container's lock does not hold the listing up either.
    #[tokio::test(start_paused = true)]
    async fn a_hung_inspect_does_not_delay_the_heartbeat() {
        let _serial = SERIAL.lock().await;
        let hung = tokio::spawn(observe_container(
            "postgres-hung",
            std::future::pending::<()>(),
        ));
        tokio::task::yield_now().await;
        let queued = tokio::spawn(observe_container("postgres-hung", async { "queued" }));
        tokio::task::yield_now().await;
        let started = tokio::time::Instant::now();
        let listing =
            tokio::time::timeout(Duration::from_secs(3), observe_all(async { "listing" })).await;
        assert!(
            matches!(listing, Ok(Err(ObserveError::ListingLockBusy { .. }))),
            "the listing gave up within 3 s: {listing:?}"
        );
        assert!(started.elapsed() <= LISTING_LOCK_WAIT);

        assert!(matches!(
            hung.await.unwrap(),
            Err(ObserveError::ReadTimedOut { .. })
        ));
        assert!(started.elapsed() <= READ_TIMEOUT);
        let (answer, _) = queued.await.unwrap().unwrap();
        assert_eq!(
            answer, "queued",
            "the next read goes ahead once it timed out"
        );
        let (listed, _) = observe_all(async { "listing" }).await.unwrap();
        assert_eq!(listed, "listing");
    }

    /// A fallible read that timed out is a timeout error without a stamp;
    /// one Docker answered with an error keeps that error (its kind, not
    /// only its text), stamped.
    #[tokio::test(start_paused = true)]
    async fn a_fallible_read_keeps_the_kind_of_its_error() {
        let _serial = SERIAL.lock().await;
        let (read, stamp) = observe_fallible(
            "postgres-slow",
            std::future::pending::<Result<(), std::io::Error>>(),
        )
        .await;
        assert!(matches!(
            read,
            Err(ObservedError::Observe(ObserveError::ReadTimedOut { ref container, .. }))
                if container == "postgres-slow"
        ));
        assert!(stamp.is_none());

        let (read, stamp) = observe_fallible("postgres-gone", async {
            Err::<(), _>(std::io::Error::from(std::io::ErrorKind::NotFound))
        })
        .await;
        match read {
            Err(ObservedError::Read { container, source }) => {
                assert_eq!(container, "postgres-gone");
                assert_eq!(source.kind(), std::io::ErrorKind::NotFound);
            }
            other => panic!("expected the read's own error, got {other:?}"),
        }
        assert!(stamp.is_some());
    }

    /// A status answer that named another address than the last accepted
    /// report makes the next listing go out even when it is unchanged; an
    /// answer naming the reported address does not, and a report listed
    /// after the answer covers it.
    #[tokio::test]
    async fn an_answer_naming_another_address_is_confirmed_by_the_next_report() {
        let _serial = SERIAL.lock().await;
        let listed = vec![crate::overlay_addresses::OverlayAddress {
            container_name: "postgres-confirmed".to_string(),
            ip: "10.0.4.254".to_string(),
        }];
        let mark = answers_mark();
        report_accepted(&listed, mark);
        answered("postgres-confirmed", "10.0.4.254");
        assert!(!answered_other_since_report(), "the reported address");

        answered("postgres-confirmed", "10.0.4.252");
        assert!(
            answered_other_since_report(),
            "another address was answered"
        );
        // A report listed before the answer does not cover it.
        report_accepted(&listed, mark);
        assert!(answered_other_since_report());
        // One listed after it does.
        let mark = answers_mark();
        report_accepted(&listed, mark);
        assert!(!answered_other_since_report());
    }

    /// A listing that hangs gives up after its own timeout.
    #[tokio::test(start_paused = true)]
    async fn a_hung_listing_gives_up() {
        let _serial = SERIAL.lock().await;
        let listing = observe_all(std::future::pending::<()>()).await;
        assert!(matches!(listing, Err(ObserveError::ListingTimedOut { .. })));
        let read = observe_container("postgres-after", async { "read" }).await;
        assert!(read.is_ok(), "the lock is released");
    }

    /// A read of `name` that answers `ip` once `release` fires.
    async fn held_read(release: oneshot::Receiver<()>, ip: &'static str) -> &'static str {
        let _ = release.await;
        ip
    }

    /// Two reads of one container are stamped in the order they read
    /// Docker: a read that started first and is still waiting for Docker
    /// holds back a second one, which reads (and is stamped) after it. A
    /// read of another container is not held back.
    #[tokio::test]
    async fn reads_of_one_container_are_stamped_in_the_order_they_read() {
        let _serial = SERIAL.lock().await;
        let (release, held) = oneshot::channel();
        let first = tokio::spawn(observe_container(
            "postgres-ordered",
            held_read(held, "10.0.4.252"),
        ));
        tokio::time::sleep(Duration::from_millis(20)).await;
        let read_second = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let second = tokio::spawn({
            let read_second = read_second.clone();
            observe_container("postgres-ordered", async move {
                read_second.store(true, Ordering::SeqCst);
                "10.0.4.251"
            })
        });
        let other = tokio::time::timeout(
            Duration::from_secs(5),
            observe_container("postgres-other", async { "10.0.4.9" }),
        )
        .await;
        assert!(
            matches!(other, Ok(Ok(_))),
            "another container is not held back"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !read_second.load(Ordering::SeqCst),
            "the second read waits for the first"
        );
        release.send(()).unwrap();
        let (first_ip, first_stamp) = first.await.unwrap().unwrap();
        let (second_ip, second_stamp) = second.await.unwrap().unwrap();
        assert_eq!((first_ip, second_ip), ("10.0.4.252", "10.0.4.251"));
        assert!(second_stamp.is_newer_than(&first_stamp));
    }

    /// The heartbeat's listing reads every container: it waits for a read
    /// of one container in progress, and holds back reads that start
    /// while it lists, so each is stamped in the order it read Docker.
    #[tokio::test]
    async fn the_listing_is_ordered_with_every_container_read() {
        let _serial = SERIAL.lock().await;
        let (release, held) = oneshot::channel();
        let container = tokio::spawn(observe_container(
            "postgres-listed",
            held_read(held, "10.0.4.252"),
        ));
        tokio::time::sleep(Duration::from_millis(20)).await;
        let listing = tokio::spawn(observe_all(async { "listing" }));
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!listing.is_finished(), "the listing waits for the read");
        release.send(()).unwrap();
        let (_, container_stamp) = container.await.unwrap().unwrap();
        let (_, listing_stamp) = listing.await.unwrap().unwrap();
        assert!(listing_stamp.is_newer_than(&container_stamp));

        let (release, held) = oneshot::channel();
        let listing = tokio::spawn(observe_all(held_read(held, "listing")));
        tokio::time::sleep(Duration::from_millis(20)).await;
        let read_container = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let container = tokio::spawn({
            let read_container = read_container.clone();
            observe_container("postgres-listed", async move {
                read_container.store(true, Ordering::SeqCst);
                "10.0.4.251"
            })
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !read_container.load(Ordering::SeqCst),
            "a read waits for the listing"
        );
        release.send(()).unwrap();
        let (_, listing_stamp) = listing.await.unwrap().unwrap();
        let (_, container_stamp) = container.await.unwrap().unwrap();
        assert!(container_stamp.is_newer_than(&listing_stamp));
    }

    #[test]
    fn each_stamp_is_newer_than_the_ones_before_it() {
        let first = next();
        let second = next();
        assert_eq!(first.boot, second.boot);
        assert!(second.is_newer_than(&first));
        assert!(!first.is_newer_than(&second));
    }
}
