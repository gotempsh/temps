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

/// Read container `name` (`read`, a Docker inspect) and stamp what it read
/// before any other read of it starts: a read that waited for Docker longer
/// cannot be stamped after one that started later and read a newer state.
/// Reads of other containers are not held back; the heartbeat's listing
/// ([`observe_all`]) is.
pub async fn observe_container<T>(
    name: &str,
    read: impl std::future::Future<Output = T>,
) -> (T, ObservationStamp) {
    let _all = ALL_CONTAINERS.read().await;
    let lock = container_lock(name);
    let _container = lock.lock().await;
    let value = read.await;
    (value, next())
}

/// Read every container (`read`, the heartbeat's listing) and stamp what it
/// read, with no read of one container ([`observe_container`]) in progress
/// meanwhile.
pub async fn observe_all<T>(read: impl std::future::Future<Output = T>) -> (T, ObservationStamp) {
    let _all = ALL_CONTAINERS.write().await;
    let value = read.await;
    (value, next())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::sync::oneshot;

    /// The locks are the process's: tests that hold them run one at a time,
    /// or one's listing queued for the write lock holds back another's read.
    static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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
        assert!(other.is_ok(), "another container is not held back");
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !read_second.load(Ordering::SeqCst),
            "the second read waits for the first"
        );
        release.send(()).unwrap();
        let (first_ip, first_stamp) = first.await.unwrap();
        let (second_ip, second_stamp) = second.await.unwrap();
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
        let (_, container_stamp) = container.await.unwrap();
        let (_, listing_stamp) = listing.await.unwrap();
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
        let (_, listing_stamp) = listing.await.unwrap();
        let (_, container_stamp) = container.await.unwrap();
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
