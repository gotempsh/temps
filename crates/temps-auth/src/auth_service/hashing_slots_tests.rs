// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Password sign-in runs its Argon2 work in the hashing slots
//! (`crate::password_hashing`), off the async workers, for an address with
//! an account and for one without alike.

use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};
use temps_entities::{user_login_guards, users};

use super::{
    dummy_password_hash, AuthError, AuthService, LoginRequest, UserAuthError, LOGIN_REJECTION_FLOOR,
};
use crate::password_hashing::test_support::use_slots;
use crate::password_hashing::HashingSlots;

const PASSWORD: &str = "Correct-Horse-9!";

fn auth_over(db: MockDatabase) -> AuthService {
    AuthService::new(
        Arc::new(db.into_connection()),
        crate::http_test_support::notifications(),
        crate::mfa_guard::test_support::encryption(),
    )
}

fn account(id: i32, password_hash: Option<String>) -> users::Model {
    let now = Utc::now();
    users::Model {
        id,
        name: format!("User {id}"),
        email: format!("user-{id}@example.test"),
        password_hash,
        email_verified: true,
        email_verification_token: None,
        email_verification_expires: None,
        password_reset_token: None,
        password_reset_expires: None,
        must_change_password: false,
        deleted_at: None,
        mfa_secret: None,
        mfa_enabled: false,
        mfa_recovery_codes: None,
        oidc_subject: None,
        oidc_provider_id: None,
        created_at: now,
        updated_at: now,
    }
}

fn attempt(email: &str, password: &str) -> LoginRequest {
    LoginRequest {
        email: email.to_string(),
        password: password.to_string(),
    }
}

/// An address with no account: the lookup finds nobody, and the throttle is
/// probed against an id no row has.
fn unknown_address(db: MockDatabase) -> MockDatabase {
    db.append_query_results([Vec::<users::Model>::new()])
        .append_query_results([Vec::<user_login_guards::Model>::new()])
}

/// An address with an account whose attempt the throttle admits.
fn admitted_account(db: MockDatabase, user: users::Model) -> MockDatabase {
    let user_id = user.id;
    db.append_query_results([vec![user]])
        .append_exec_results([MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }])
        .append_query_results([vec![user_login_guards::Model {
            user_id,
            failed_attempts: 1,
            locked_until: None,
            updated_at: Utc::now(),
        }]])
}

/// The same, with the write that gives the attempt back when the password
/// could not be evaluated.
fn admitted_then_released(db: MockDatabase, user: users::Model) -> MockDatabase {
    admitted_account(db, user).append_exec_results([MockExecResult {
        last_insert_id: 0,
        rows_affected: 1,
    }])
}

/// Every statement a service ran, as text, once the service is gone.
fn statements_of(db: Arc<sea_orm::DatabaseConnection>) -> Vec<String> {
    Arc::try_unwrap(db)
        .expect("the service must be dropped first")
        .into_transaction_log()
        .iter()
        .map(|transaction| format!("{transaction:?}"))
        .collect()
}

fn auth_sharing(db: &Arc<sea_orm::DatabaseConnection>) -> AuthService {
    AuthService::new(
        Arc::clone(db),
        crate::http_test_support::notifications(),
        crate::mfa_guard::test_support::encryption(),
    )
}

const RELEASE: &str = "GREATEST(failed_attempts - 1, 0)";

/// The finding this guards against: with two async workers, a burst of
/// sign-ins in flight kept every other request waiting, because each worker
/// spent its time inside Argon2. Any other task must still be picked up at
/// once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_burst_of_sign_ins_on_two_workers_does_not_hold_up_another_task() {
    const SIGN_INS: usize = 32;

    // Prepared ahead, so its one-off cost is not part of the burst.
    dummy_password_hash();

    let mut db = MockDatabase::new(DatabaseBackend::Postgres);
    for _ in 0..SIGN_INS {
        db = unknown_address(db);
    }
    let auth = Arc::new(auth_over(db));

    // Taken before the first sign-in can start, so the burst measured below
    // covers every sign-in from its beginning.
    let burst_started = Instant::now();
    let sign_ins: Vec<_> = (0..SIGN_INS)
        .map(|n| {
            let auth = Arc::clone(&auth);
            tokio::spawn(async move {
                auth.login(attempt(
                    &format!("nobody-{n}@example.test"),
                    "Wrong-Password-1!",
                ))
                .await
            })
        })
        .collect();

    // A trivial request, over and over until the first sign-in is answered:
    // each is a new task that a worker has to pick up. A refused sign-in is
    // held to the rejection floor, so that is the floor's length at least,
    // and the verifications of the burst fall inside it.
    let mut waited = Duration::ZERO;
    let mut slowest = Duration::ZERO;
    let mut probes = 0_u32;
    while sign_ins.iter().all(|sign_in| !sign_in.is_finished()) {
        let asked = Instant::now();
        tokio::spawn(async {}).await.unwrap();
        let took = asked.elapsed();
        waited += took;
        slowest = slowest.max(took);
        probes += 1;
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    let burst = burst_started.elapsed();
    for sign_in in sign_ins {
        assert!(matches!(
            sign_in.await.unwrap(),
            Err(UserAuthError::InvalidCredentials)
        ));
    }

    assert!(probes > 0, "a sign-in was answered before any probe ran");
    assert!(
        burst >= LOGIN_REJECTION_FLOOR,
        "the probes stopped after {burst:?}, before the rejection floor"
    );
    // Hashing on the workers, both are inside a verification for most of
    // that time, so a probe is only picked up between two of them and the
    // probes spend it waiting. Off the workers a probe is picked up at once
    // and the time goes to the pauses between probes. Half is far from both,
    // so one slow probe on a busy machine does not decide the test.
    assert!(
        waited * 2 < burst,
        "trivial tasks waited {waited:?} of the first {burst:?} of {SIGN_INS} sign-ins for a worker \
         ({probes} probes, the slowest {slowest:?})"
    );
}

/// Every way a sign-in is refused costs exactly one piece of Argon2 work in
/// the slots, whether the address has an account or not.
#[tokio::test]
async fn every_rejection_runs_one_verification_in_the_slots() {
    let slots = Arc::new(HashingSlots::new(4, Duration::from_secs(120)));
    let _own = use_slots(Arc::clone(&slots));
    let real_hash = crate::password_hashing::hash_blocking(PASSWORD.as_bytes()).unwrap();

    let cases: Vec<(&str, MockDatabase)> = vec![
        (
            "no account",
            unknown_address(MockDatabase::new(DatabaseBackend::Postgres)),
        ),
        (
            "wrong password",
            admitted_account(
                MockDatabase::new(DatabaseBackend::Postgres),
                account(7, Some(real_hash.clone())),
            ),
        ),
        (
            "no password set",
            admitted_account(
                MockDatabase::new(DatabaseBackend::Postgres),
                account(8, None),
            ),
        ),
        (
            "unsupported hash format",
            admitted_account(
                MockDatabase::new(DatabaseBackend::Postgres),
                account(9, Some("$2b$12$abcdefghijklmnopqrstuv".to_string())),
            ),
        ),
        (
            "unreadable Argon2 hash",
            admitted_account(
                MockDatabase::new(DatabaseBackend::Postgres),
                account(10, Some("$argon2id$not-a-hash".to_string())),
            ),
        ),
        (
            "throttled account",
            // The conditional UPDATE matches nothing, then the deadline is read.
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![account(11, Some(real_hash.clone()))]])
                .append_exec_results([MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .append_query_results([Vec::<user_login_guards::Model>::new()])
                .append_query_results([vec![user_login_guards::Model {
                    user_id: 11,
                    failed_attempts: 10,
                    locked_until: Some(Utc::now() + chrono::Duration::minutes(5)),
                    updated_at: Utc::now(),
                }]]),
        ),
        (
            "throttle unreadable, no account",
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([Vec::<users::Model>::new()])
                .append_query_errors([sea_orm::DbErr::Custom("connection reset".to_string())]),
        ),
        (
            "throttle unwritable, account",
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![account(12, Some(real_hash.clone()))]])
                .append_exec_errors([sea_orm::DbErr::Custom("read-only".to_string())]),
        ),
    ];

    for (case, db) in cases {
        let auth = auth_over(db);
        let before = slots.admitted();
        let started = Instant::now();
        let refused = auth
            .login(attempt("someone@example.test", "Wrong-Password-1!"))
            .await;
        assert!(
            matches!(refused, Err(UserAuthError::InvalidCredentials)),
            "{case}: {refused:?}"
        );
        assert_eq!(
            slots.admitted(),
            before + 1,
            "{case}: exactly one verification must run in the slots"
        );
        assert!(
            started.elapsed() >= LOGIN_REJECTION_FLOOR,
            "{case}: a rejection must be held to the floor"
        );
    }
    assert_eq!(slots.free_slots(), 4, "every slot was given back");
}

/// The right password is verified in the slots too, and still signs in.
#[tokio::test]
async fn the_right_password_is_verified_in_the_slots_and_accepted() {
    let slots = Arc::new(HashingSlots::new(2, Duration::from_secs(120)));
    let _own = use_slots(Arc::clone(&slots));
    let hash = crate::password_hashing::hash_blocking(PASSWORD.as_bytes()).unwrap();
    // A temporary password: once it is verified the account is returned
    // as it is, for the required change, with no further lookups.
    let mut user = account(7, Some(hash));
    user.must_change_password = true;
    let db = admitted_account(MockDatabase::new(DatabaseBackend::Postgres), user)
        // The throttle is cleared once the password is right.
        .append_exec_results([MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }]);
    let auth = auth_over(db);

    let signed_in = auth
        .login(attempt("user-7@example.test", PASSWORD))
        .await
        .expect("the right password is accepted");

    assert_eq!(signed_in.id, 7);
    assert_eq!(slots.admitted(), 1);
    assert_eq!(slots.free_slots(), 2);
}

/// A mock database that notes how many hashing slots are free each time a
/// statement reaches it, which is how a test sees where in a sign-in the
/// slot is held.
struct NotingFreeSlots {
    inner: MockDatabase,
    slots: Arc<HashingSlots>,
    seen: Arc<std::sync::Mutex<Vec<(String, usize)>>>,
}

impl NotingFreeSlots {
    fn note(&self, statement: &sea_orm::Statement) {
        self.seen
            .lock()
            .unwrap()
            .push((statement.sql.clone(), self.slots.free_slots()));
    }
}

impl std::fmt::Debug for NotingFreeSlots {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NotingFreeSlots").finish_non_exhaustive()
    }
}

impl sea_orm::MockDatabaseTrait for NotingFreeSlots {
    fn execute(
        &mut self,
        counter: usize,
        statement: sea_orm::Statement,
    ) -> Result<sea_orm::ExecResult, sea_orm::DbErr> {
        self.note(&statement);
        sea_orm::MockDatabaseTrait::execute(&mut self.inner, counter, statement)
    }
    fn query(
        &mut self,
        counter: usize,
        statement: sea_orm::Statement,
    ) -> Result<Vec<sea_orm::QueryResult>, sea_orm::DbErr> {
        self.note(&statement);
        sea_orm::MockDatabaseTrait::query(&mut self.inner, counter, statement)
    }
    fn begin(&mut self) {
        sea_orm::MockDatabaseTrait::begin(&mut self.inner);
    }
    fn commit(&mut self) {
        sea_orm::MockDatabaseTrait::commit(&mut self.inner);
    }
    fn rollback(&mut self) {
        sea_orm::MockDatabaseTrait::rollback(&mut self.inner);
    }
    fn drain_transaction_log(&mut self) -> Vec<sea_orm::Transaction> {
        sea_orm::MockDatabaseTrait::drain_transaction_log(&mut self.inner)
    }
    fn get_database_backend(&self) -> DatabaseBackend {
        sea_orm::MockDatabaseTrait::get_database_backend(&self.inner)
    }
    fn ping(&self) -> Result<(), sea_orm::DbErr> {
        sea_orm::MockDatabaseTrait::ping(&self.inner)
    }
}

/// A sign-in holds its slot for the verification only. What a successful
/// sign-in does afterwards is database work, and a slow database must not
/// keep the slot from the next password meanwhile.
#[tokio::test]
async fn a_sign_in_frees_its_slot_before_its_database_work_after_the_password() {
    const CLEAR: &str = "SET failed_attempts = 0";

    let slots = Arc::new(HashingSlots::new(1, Duration::from_secs(120)));
    let _own = use_slots(Arc::clone(&slots));
    let hash = crate::password_hashing::hash_blocking(PASSWORD.as_bytes()).unwrap();

    // A temporary password: clearing the throttle is the last thing such a
    // sign-in asks of the database.
    let mut user = account(7, Some(hash));
    user.must_change_password = true;
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let db = NotingFreeSlots {
        inner: admitted_account(MockDatabase::new(DatabaseBackend::Postgres), user)
            .append_exec_results([MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }]),
        slots: Arc::clone(&slots),
        seen: Arc::clone(&seen),
    };
    let auth = AuthService::new(
        Arc::new(sea_orm::DatabaseConnection::MockDatabaseConnection(
            Arc::new(sea_orm::MockDatabaseConnection::new(db)),
        )),
        crate::http_test_support::notifications(),
        crate::mfa_guard::test_support::encryption(),
    );

    let signed_in = auth.login(attempt("user-7@example.test", PASSWORD)).await;
    assert!(signed_in.is_ok(), "{signed_in:?}");
    assert_eq!(slots.admitted(), 1, "the password was verified in the slot");

    let seen = seen.lock().unwrap().clone();
    let (last, free_slots) = seen.last().expect("the sign-in ran statements");
    assert!(last.contains(CLEAR), "{seen:#?}");
    assert_eq!(
        *free_slots, 1,
        "the slot was free again when the throttle was cleared: {seen:#?}"
    );
}

/// With every slot taken for the whole wait, a sign-in is refused as busy,
/// and refused the same way whether or not the address has an account: the
/// refusal must not say which it is.
#[tokio::test]
async fn saturated_slots_refuse_known_and_unknown_addresses_alike() {
    let slots = Arc::new(HashingSlots::new(2, Duration::from_millis(40)));
    let _own = use_slots(Arc::clone(&slots));
    let hash = crate::password_hashing::hash_blocking(PASSWORD.as_bytes()).unwrap();
    let held = slots.occupy();
    assert_eq!(held.len(), 2);

    let cases: Vec<(&str, MockDatabase, &str)> = vec![
        (
            "no account",
            unknown_address(MockDatabase::new(DatabaseBackend::Postgres)),
            "Wrong-Password-1!",
        ),
        (
            "account, wrong password",
            admitted_then_released(
                MockDatabase::new(DatabaseBackend::Postgres),
                account(7, Some(hash.clone())),
            ),
            "Wrong-Password-1!",
        ),
        (
            "account, right password",
            admitted_then_released(
                MockDatabase::new(DatabaseBackend::Postgres),
                account(7, Some(hash.clone())),
            ),
            PASSWORD,
        ),
        (
            "account without a password",
            admitted_then_released(
                MockDatabase::new(DatabaseBackend::Postgres),
                account(8, None),
            ),
            "Wrong-Password-1!",
        ),
        (
            "throttle unreadable",
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([Vec::<users::Model>::new()])
                .append_query_errors([sea_orm::DbErr::Custom("connection reset".to_string())]),
            "Wrong-Password-1!",
        ),
    ];
    for (case, db, password) in cases {
        let auth = auth_over(db);
        let started = Instant::now();
        let refused = auth.login(attempt("someone@example.test", password)).await;
        assert!(
            matches!(
                refused,
                Err(UserAuthError::PasswordHashingBusy { waited_ms: 40 })
            ),
            "{case}: {refused:?}"
        );
        assert!(
            started.elapsed() >= Duration::from_millis(40) + LOGIN_REJECTION_FLOOR,
            "{case}: the refusal is held to the floor on top of the slot wait, \
             so the database work that differs between the cases does not show"
        );
    }
    assert_eq!(slots.admitted(), 0, "nothing was hashed while saturated");

    // Once a slot is free the same sign-in is evaluated again.
    drop(held);
    let auth = auth_over(unknown_address(MockDatabase::new(
        DatabaseBackend::Postgres,
    )));
    let evaluated = auth
        .login(attempt("someone@example.test", "Wrong-Password-1!"))
        .await;
    assert!(matches!(evaluated, Err(UserAuthError::InvalidCredentials)));
    assert_eq!(slots.admitted(), 1);
}

/// Registration and the password changes hash in the slots, and are refused
/// as busy (with nothing written) when none frees in time.
#[tokio::test]
async fn saturated_slots_refuse_a_password_change_without_writing() {
    let slots = Arc::new(HashingSlots::new(1, Duration::from_millis(40)));
    let _own = use_slots(Arc::clone(&slots));
    let hash = crate::password_hashing::hash_blocking(PASSWORD.as_bytes()).unwrap();
    let _held = slots.occupy();

    // Only the read of the account is scripted: any write would fail the
    // mock with "no more results".
    let auth = auth_over(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![account(7, Some(hash))]]),
    );
    let refused = auth
        .change_password_self(7, PASSWORD, "Another-Horse-10!", None, false, None)
        .await;
    assert!(
        matches!(
            refused,
            Err(AuthError::PasswordHashingBusy {
                user_id: 7,
                waited_ms: 40
            })
        ),
        "{refused:?}"
    );

    // Registration: the address is free, then the hash is refused.
    let auth = auth_over(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<users::Model>::new()]),
    );
    let refused = auth
        .register_user(super::RegisterRequest {
            email: "new@example.test".to_string(),
            password: PASSWORD.to_string(),
            name: "New".to_string(),
        })
        .await;
    assert!(
        matches!(
            refused,
            Err(UserAuthError::PasswordHashingBusy { waited_ms: 40 })
        ),
        "{refused:?}"
    );
    assert_eq!(slots.admitted(), 0);
}

/// A sign-in refused as busy was never evaluated, so the attempt the
/// throttle reserved for it is given back: retrying the right password
/// through a saturated server must not end in a lockout. A password that
/// *was* evaluated and found wrong keeps its count.
#[tokio::test]
async fn a_busy_refusal_gives_back_its_reserved_attempt_and_a_wrong_password_does_not() {
    let slots = Arc::new(HashingSlots::new(1, Duration::from_millis(40)));
    let _own = use_slots(Arc::clone(&slots));
    let hash = crate::password_hashing::hash_blocking(PASSWORD.as_bytes()).unwrap();

    // Saturated: the right password for a real account is refused as busy.
    let held = slots.occupy();
    let db = Arc::new(
        admitted_then_released(
            MockDatabase::new(DatabaseBackend::Postgres),
            account(7, Some(hash.clone())),
        )
        .into_connection(),
    );
    let auth = auth_sharing(&db);
    let refused = auth.login(attempt("user-7@example.test", PASSWORD)).await;
    assert!(
        matches!(refused, Err(UserAuthError::PasswordHashingBusy { .. })),
        "{refused:?}"
    );
    drop(auth);
    let statements = statements_of(db);
    let released: Vec<&String> = statements
        .iter()
        .filter(|statement| statement.contains(RELEASE))
        .collect();
    assert_eq!(released.len(), 1, "{statements:#?}");
    assert!(
        released[0].contains("locked_until = NULL") && released[0].contains("Int(Some(7))"),
        "the give-back is for this account and lifts a window this attempt set: {}",
        released[0]
    );
    assert!(
        statements.last().is_some_and(|last| last.contains(RELEASE)),
        "the give-back comes after the reservation: {statements:#?}"
    );

    // An address without an account reserved nothing, so gives nothing back.
    let db =
        Arc::new(unknown_address(MockDatabase::new(DatabaseBackend::Postgres)).into_connection());
    let auth = auth_sharing(&db);
    let refused = auth.login(attempt("nobody@example.test", PASSWORD)).await;
    assert!(
        matches!(refused, Err(UserAuthError::PasswordHashingBusy { .. })),
        "{refused:?}"
    );
    drop(auth);
    let statements = statements_of(db);
    assert!(
        !statements
            .iter()
            .any(|statement| statement.contains(RELEASE)),
        "{statements:#?}"
    );

    // With a slot free, a wrong password is evaluated and stays counted.
    drop(held);
    let db = Arc::new(
        admitted_account(
            MockDatabase::new(DatabaseBackend::Postgres),
            account(7, Some(hash)),
        )
        .into_connection(),
    );
    let auth = auth_sharing(&db);
    let refused = auth
        .login(attempt("user-7@example.test", "Wrong-Password-1!"))
        .await;
    assert!(
        matches!(refused, Err(UserAuthError::InvalidCredentials)),
        "{refused:?}"
    );
    drop(auth);
    let statements = statements_of(db);
    assert!(
        !statements
            .iter()
            .any(|statement| statement.contains(RELEASE)),
        "an evaluated guess keeps its count: {statements:#?}"
    );
}

/// A reset hashes inside the transaction that locks the account's row, so
/// it takes its hashing slot before it opens that transaction. With no slot
/// to be had it is refused without having touched the database: nothing was
/// locked, and no connection was kept, while it waited.
#[tokio::test]
async fn a_reset_refused_as_busy_never_opened_its_transaction() {
    let slots = Arc::new(HashingSlots::new(1, Duration::from_millis(40)));
    let _own = use_slots(Arc::clone(&slots));
    let _held = slots.occupy();

    for required in [false, true] {
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let auth = auth_sharing(&db);
        let request = super::ResetPasswordRequest {
            token: "a-reset-token".to_string(),
            new_password: "Another-Horse-10!".to_string(),
        };
        let refused = if required {
            auth.reset_required_password(request).await
        } else {
            auth.reset_password(request).await
        };
        assert!(
            matches!(
                refused,
                Err(UserAuthError::PasswordHashingBusy { waited_ms: 40 })
            ),
            "required = {required}: {refused:?}"
        );
        drop(auth);
        let statements = statements_of(db);
        assert!(
            statements.is_empty(),
            "required = {required}: {statements:#?}"
        );
    }
    assert_eq!(slots.admitted(), 0);
}

/// A password change hashes the new password before it asks for the second
/// factor. If hashing is refused as busy, the answer is "try again" with
/// nothing spent: the MFA verifier, which uses up a recovery code or a TOTP
/// step, has not run.
#[tokio::test]
async fn a_busy_password_change_has_not_spent_the_mfa_code() {
    // The current password is verified (one admission); the hash of the new
    // one then finds the slots saturated.
    let slots = Arc::new(HashingSlots::admitting_only(
        1,
        Duration::from_millis(40),
        1,
    ));
    let _own = use_slots(Arc::clone(&slots));
    let hash = crate::password_hashing::hash_blocking(PASSWORD.as_bytes()).unwrap();
    let mut user = account(9, Some(hash));
    user.mfa_enabled = true;

    // Only the account lookup is scripted: the MFA verifier reads and
    // writes the database, so it would show in the statements.
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![user]])
            .into_connection(),
    );
    let auth = auth_sharing(&db);
    let refused = auth
        .change_password_self(
            9,
            PASSWORD,
            "Another-Horse-10!",
            Some("123456"),
            false,
            None,
        )
        .await;
    assert!(
        matches!(
            refused,
            Err(AuthError::PasswordHashingBusy {
                user_id: 9,
                waited_ms: 40
            })
        ),
        "{refused:?}"
    );
    assert_eq!(slots.admitted(), 1, "only the current password was checked");
    drop(auth);
    let statements = statements_of(db);
    assert_eq!(
        statements.len(),
        1,
        "nothing but the account lookup ran: {statements:#?}"
    );
}

/// A new password that can only be refused (unchanged, or too weak) is not
/// hashed: it takes no slot, and is refused for what is wrong with it even
/// while no slot is free, where hashing it first would have answered "busy".
#[tokio::test]
async fn a_new_password_that_will_be_refused_is_not_hashed() {
    let hash = crate::password_hashing::hash_blocking(PASSWORD.as_bytes()).unwrap();
    for (new_password, what) in [(PASSWORD, "unchanged"), ("short", "weak")] {
        // One admission, for the current password. A second would find the
        // slots saturated.
        let slots = Arc::new(HashingSlots::admitting_only(
            1,
            Duration::from_millis(40),
            1,
        ));
        let _own = use_slots(Arc::clone(&slots));
        let auth = auth_over(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![account(7, Some(hash.clone()))]]),
        );
        let refused = auth
            .change_password_self(7, PASSWORD, new_password, None, false, None)
            .await;
        match what {
            "unchanged" => assert!(
                matches!(refused, Err(AuthError::SamePassword)),
                "{refused:?}"
            ),
            _ => assert!(
                matches!(refused, Err(AuthError::WeakPassword(_))),
                "{refused:?}"
            ),
        }
        assert_eq!(
            slots.admitted(),
            1,
            "only the current password was checked ({what})"
        );
    }
}

/// A sign-in whose client goes away while it waits for a hashing slot was
/// never evaluated either: its request is dropped mid-wait, and the attempt
/// the throttle had counted for it is still given back.
#[tokio::test]
async fn a_sign_in_abandoned_while_waiting_for_a_slot_gives_back_its_attempt() {
    let slots = Arc::new(HashingSlots::new(1, Duration::from_secs(120)));
    let _own = use_slots(Arc::clone(&slots));
    let hash = crate::password_hashing::hash_blocking(PASSWORD.as_bytes()).unwrap();
    let _held = slots.occupy();

    let db = Arc::new(
        admitted_then_released(
            MockDatabase::new(DatabaseBackend::Postgres),
            account(7, Some(hash)),
        )
        .into_connection(),
    );
    let auth = auth_sharing(&db);
    let waiting =
        tokio::spawn(async move { auth.login(attempt("user-7@example.test", PASSWORD)).await });
    // Long enough for the lookup and the reservation; the slot never frees.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!waiting.is_finished(), "the sign-in is waiting for a slot");

    waiting.abort();
    assert!(waiting.await.unwrap_err().is_cancelled());

    // The give-back runs as its own task and holds the connection until it
    // is done.
    for _ in 0..400 {
        if Arc::strong_count(&db) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let statements = statements_of(db);
    let released: Vec<&String> = statements
        .iter()
        .filter(|statement| statement.contains(RELEASE))
        .collect();
    assert_eq!(released.len(), 1, "{statements:#?}");
    assert!(released[0].contains("Int(Some(7))"), "{}", released[0]);
    assert!(
        statements.last().is_some_and(|last| last.contains(RELEASE)),
        "the give-back comes after the reservation: {statements:#?}"
    );
}

/// The give-back of a refused sign-in is written by a task of its own, not by
/// the request: a client that goes away while the refusal is being prepared
/// drops the request, and the attempt must still go back, once.
#[tokio::test]
async fn a_refusal_dropped_before_its_give_back_is_written_still_gives_back() {
    use std::future::Future;

    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_exec_results([MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection(),
    );
    let reserved = super::UnevaluatedAttempt {
        db: Arc::clone(&db),
        user_id: 7,
        reserved: true,
    };
    let mut refusing = Box::pin(reserved.refuse(
        crate::password_hashing::PasswordHashingError::Busy {
            slots: 1,
            waited_ms: 40,
        },
    ));

    // The request gets as far as asking for the give-back, and is dropped
    // there, before the write has run.
    let first = std::future::poll_fn(|cx| std::task::Poll::Ready(refusing.as_mut().poll(cx))).await;
    assert!(
        first.is_pending(),
        "the refusal waits for the give-back instead of writing it itself"
    );
    drop(refusing);

    for _ in 0..400 {
        if Arc::strong_count(&db) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let statements = statements_of(db);
    assert_eq!(statements.len(), 1, "{statements:#?}");
    assert!(statements[0].contains(RELEASE), "{statements:#?}");
    assert!(statements[0].contains("Int(Some(7))"), "{statements:#?}");
}

/// A sign-in whose client goes away once the request has its slot is another
/// matter: the verification runs to its end without the request, so the
/// password was evaluated and the attempt stays counted. Otherwise a client
/// that hangs up at the right moment would guess without being counted.
#[test]
fn a_sign_in_abandoned_while_its_password_is_verified_keeps_its_attempt() {
    // One blocking thread, kept busy, so the verification is started but
    // cannot finish before the request is dropped.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let slots = Arc::new(HashingSlots::new(1, Duration::from_secs(120)));
        let _own = use_slots(Arc::clone(&slots));
        let hash = crate::password_hashing::hash_blocking(PASSWORD.as_bytes()).unwrap();

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let blocker = tokio::task::spawn_blocking(move || {
            entered_tx.send(()).ok();
            release_rx.recv().ok();
        });
        entered_rx.await.unwrap();

        let db = Arc::new(
            admitted_account(
                MockDatabase::new(DatabaseBackend::Postgres),
                account(7, Some(hash)),
            )
            .into_connection(),
        );
        let auth = auth_sharing(&db);
        let verifying = tokio::spawn(async move {
            auth.login(attempt("user-7@example.test", "Not-The-Password-1!"))
                .await
        });
        for _ in 0..400 {
            if slots.free_slots() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(slots.free_slots(), 0, "the sign-in has its slot");
        assert!(!verifying.is_finished(), "its verification cannot end yet");

        verifying.abort();
        assert!(verifying.await.unwrap_err().is_cancelled());

        // The verification still runs, and frees the slot when it ends.
        release_tx.send(()).unwrap();
        blocker.await.unwrap();
        for _ in 0..2000 {
            if slots.free_slots() == 1 && Arc::strong_count(&db) == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(slots.free_slots(), 1, "the verification ended");
        assert_eq!(slots.admitted(), 1, "one verification ran");

        let statements = statements_of(db);
        assert!(
            statements
                .iter()
                .all(|statement| !statement.contains(RELEASE)),
            "an evaluated password keeps its count: {statements:#?}"
        );
    });
}

/// A password change checks the current password in the slots and still
/// refuses a wrong one as wrong, before anything else is hashed.
#[tokio::test]
async fn a_wrong_current_password_is_still_refused_as_wrong() {
    let slots = Arc::new(HashingSlots::new(1, Duration::from_secs(120)));
    let _own = use_slots(Arc::clone(&slots));
    let hash = crate::password_hashing::hash_blocking(PASSWORD.as_bytes()).unwrap();

    let auth = auth_over(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![account(7, Some(hash))]]),
    );
    let refused = auth
        .change_password_self(
            7,
            "Not-The-Password-1!",
            "Another-Horse-10!",
            None,
            false,
            None,
        )
        .await;
    assert!(
        matches!(refused, Err(AuthError::InvalidCurrentPassword)),
        "{refused:?}"
    );
    assert_eq!(slots.admitted(), 1, "only the current password was checked");

    // A stored hash that cannot be read matches nothing, as before.
    let auth = auth_over(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![account(7, Some("$argon2id$not-a-hash".to_string()))]]),
    );
    let refused = auth
        .change_password_self(7, PASSWORD, "Another-Horse-10!", None, false, None)
        .await;
    assert!(
        matches!(refused, Err(AuthError::InvalidCurrentPassword)),
        "{refused:?}"
    );
}
