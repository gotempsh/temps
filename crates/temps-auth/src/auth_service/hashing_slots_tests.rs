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
    dummy_password_hash, verify_against_dummy_hash, AuthError, AuthService, LoginRequest,
    UserAuthError, LOGIN_REJECTION_FLOOR,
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

/// The finding this guards against: with two async workers, sixteen
/// sign-ins in flight kept every other request waiting, because each worker
/// spent its time inside Argon2. Any other task must still be picked up at
/// once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sixteen_sign_ins_on_two_workers_do_not_hold_up_another_task() {
    const SIGN_INS: usize = 16;

    // What one verification costs on this machine and build, so the bound
    // below scales with both. The first call also prepares the dummy hash.
    dummy_password_hash();
    let started = Instant::now();
    assert!(!verify_against_dummy_hash("Wrong-Password-1!"));
    let one_verification = started.elapsed();

    let mut db = MockDatabase::new(DatabaseBackend::Postgres);
    for _ in 0..SIGN_INS {
        db = unknown_address(db);
    }
    let auth = Arc::new(auth_over(db));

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

    // A trivial request, over and over while the sign-ins run: each is a new
    // task that a worker has to pick up.
    let mut slowest = Duration::ZERO;
    let mut probes = 0_u32;
    while sign_ins.iter().any(|sign_in| !sign_in.is_finished()) {
        let asked = Instant::now();
        tokio::spawn(async {}).await.unwrap();
        slowest = slowest.max(asked.elapsed());
        probes += 1;
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    for sign_in in sign_ins {
        assert!(matches!(
            sign_in.await.unwrap(),
            Err(UserAuthError::InvalidCredentials)
        ));
    }

    assert!(probes > 0, "the sign-ins ended before any probe ran");
    // Hashing on the workers, the first probe queues behind the sixteen
    // sign-ins on two workers and waits about eight verifications. Off the
    // workers it waits for none; two leaves room for a loaded machine.
    assert!(
        slowest < one_verification * 2,
        "a trivial task waited {slowest:?} during {SIGN_INS} sign-ins (one verification takes {one_verification:?})"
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
            admitted_account(
                MockDatabase::new(DatabaseBackend::Postgres),
                account(7, Some(hash.clone())),
            ),
            "Wrong-Password-1!",
        ),
        (
            "account, right password",
            admitted_account(
                MockDatabase::new(DatabaseBackend::Postgres),
                account(7, Some(hash.clone())),
            ),
            PASSWORD,
        ),
        (
            "account without a password",
            admitted_account(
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
            started.elapsed() >= LOGIN_REJECTION_FLOOR,
            "{case}: the refusal is held to the same floor as any other"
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
