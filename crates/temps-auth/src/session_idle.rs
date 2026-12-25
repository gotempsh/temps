// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Ending a console session after a period without use
//! (`session_idle_minutes`), and the other rule every request of a session is
//! checked against (`require_mfa_for_all_users`).
//!
//! A session's last use is written at most once per [`LAST_SEEN_INTERVAL`],
//! never on every request: the request already read the row, so whether a
//! write is due is known without another read. That keeps it in the database,
//! where every process that checks the session sees the same time.
//!
//! An open console page keeps asking the server for news with nobody in front
//! of it. The console marks those requests ([`BACKGROUND_HEADER`]), and they
//! do not count as use. The mark can only shorten a session, never extend it,
//! so it needs no trust in whoever sends it.

use axum::http::{header, HeaderMap};
use chrono::{DateTime, Duration, Utc};
use sea_orm::sea_query::{Expr, SimpleExpr};
use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, FromQueryResult, QueryFilter};
use temps_entities::sessions;

/// Set by the console on a request no person asked for.
pub const BACKGROUND_HEADER: &str = "x-temps-background";

/// The least time between two writes of one session's last use. Well below
/// the shortest idle limit, so a session in use never looks idle.
pub(crate) const LAST_SEEN_INTERVAL: Duration = Duration::seconds(30);

/// The least time between two reports of input from an open console page:
/// `REPORT_MS` in `web/src/lib/session-activity.ts`, which has to stay equal.
const CONSOLE_REPORT_INTERVAL: Duration = Duration::seconds(30);

/// How far the stored time can be behind the last use. The two intervals add
/// up: the last request stored nothing because one was stored just before it,
/// and the input after it was not reported because of that request.
const LAST_SEEN_LAG: Duration =
    Duration::seconds(LAST_SEEN_INTERVAL.num_seconds() + CONSOLE_REPORT_INTERVAL.num_seconds());

/// Whether a request shows that somebody is using the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionUse {
    Person,
    /// A page refreshing itself, or a stream it (re)opened: checked like any
    /// other request, but it does not keep the session alive.
    Background,
}

impl SessionUse {
    pub fn of(headers: &HeaderMap) -> Self {
        let streams = headers
            .get(header::ACCEPT)
            .and_then(|accept| accept.to_str().ok())
            .is_some_and(|accept| accept.contains("text/event-stream"));
        if headers.contains_key(BACKGROUND_HEADER)
            || headers.contains_key(header::UPGRADE)
            || streams
        {
            Self::Background
        } else {
            Self::Person
        }
    }
}

/// How long a session may go unused, from the stored settings, as an SQL
/// interval that is null when there is no limit. The one place that reads the
/// setting, so every check and the deletion agree.
///
/// A value outside the allowed range is brought into it, and one of the wrong
/// type is the shortest limit, never "no limit". [`LAST_SEEN_LAG`] is
/// added because the last use may be that much later than the stored time: a
/// session may end that much late, never early.
fn idle_limit_sql() -> String {
    format!(
        "(SELECT CASE COALESCE(jsonb_typeof(data::jsonb -> 'session_idle_minutes'), 'null') \
            WHEN 'null' THEN NULL \
            WHEN 'number' THEN make_interval(mins => LEAST(GREATEST(floor( \
                (data::jsonb ->> 'session_idle_minutes')::numeric), {min}), {max})::int) \
            ELSE make_interval(mins => {min}) \
          END + make_interval(secs => {recorded}) \
          FROM settings WHERE id = 1)",
        min = temps_config::SESSION_IDLE_MINUTES_MIN,
        max = temps_config::SESSION_IDLE_MINUTES_MAX,
        recorded = LAST_SEEN_LAG.num_seconds(),
    )
}

/// Matches the `sessions` rows unused for longer than the limit stored when
/// the statement runs. Null, so no match, without a limit.
fn is_idle(now: DateTime<Utc>) -> SimpleExpr {
    Expr::cust_with_values(
        format!("sessions.last_seen_at <= $1 - {}", idle_limit_sql()),
        [now],
    )
}

/// Matches the `sessions` rows that have not been unused for too long, for a
/// caller that looks a session up without going through
/// [`crate::AuthService`].
pub fn session_not_idle(now: DateTime<Utc>) -> SimpleExpr {
    Expr::cust_with_values(not_idle_sql("$1"), [now])
}

/// [`session_not_idle`] at the time the statement runs, for a statement
/// written as SQL that reads the table under its own name.
pub fn session_not_idle_sql() -> String {
    not_idle_sql("statement_timestamp()")
}

fn not_idle_sql(now: &str) -> String {
    format!(
        "COALESCE(sessions.last_seen_at > {now} - {}, true)",
        idle_limit_sql()
    )
}

/// The settings a session is checked against on every request.
#[derive(Debug, Clone, Copy, Default, PartialEq, FromQueryResult)]
pub(crate) struct SessionRules {
    pub second_factor_for_everybody: bool,
    idle_seconds: Option<f64>,
}

impl SessionRules {
    /// How long after its stored last use a session ends, or `None` for no
    /// limit.
    pub fn idle_limit(&self) -> Option<Duration> {
        self.idle_seconds
            .map(|seconds| Duration::seconds(seconds as i64))
    }
}

/// Reads only the values it needs rather than the whole settings document,
/// because it runs on every request a session makes.
pub(crate) async fn session_rules_on<C: ConnectionTrait>(
    conn: &C,
) -> Result<SessionRules, sea_orm::DbErr> {
    Ok(
        SessionRules::find_by_statement(sea_orm::Statement::from_string(
            conn.get_database_backend(),
            format!(
                "SELECT COALESCE(data::jsonb -> 'require_mfa_for_all_users' = 'true'::jsonb, false) \
                    AS second_factor_for_everybody, \
                    EXTRACT(EPOCH FROM {})::double precision AS idle_seconds \
                 FROM settings WHERE id = 1",
                idle_limit_sql()
            ),
        ))
        .one(conn)
        .await?
        .unwrap_or_default(),
    )
}

/// Note that `session` is in use, unless that was noted a moment ago.
///
/// Requests arrive in bursts; the condition on the stored time makes all but
/// the first of them write nothing. A failure only risks the session looking
/// idle too early, so it is logged and the request goes on.
pub(crate) async fn note_use<C: ConnectionTrait>(
    conn: &C,
    session: &sessions::Model,
    now: DateTime<Utc>,
) {
    let due = now - LAST_SEEN_INTERVAL;
    if session.last_seen_at > due {
        return;
    }
    let written = sessions::Entity::update_many()
        .col_expr(sessions::Column::LastSeenAt, Expr::value(now))
        .filter(sessions::Column::Id.eq(session.id))
        .filter(sessions::Column::LastSeenAt.lte(due))
        .exec(conn)
        .await;
    if let Err(error) = written {
        tracing::warn!(
            session_id = session.id,
            user_id = session.user_id,
            %error,
            "Could not record that a session is in use; it may end as idle too early"
        );
    }
}

/// Delete `session_id` if it has been unused for too long, and return it as
/// it is stored when it has not: another request may have used it, or an
/// administrator may have raised the limit, since the caller looked. `None`
/// when the session is gone.
pub(crate) async fn end_if_idle<C: ConnectionTrait>(
    conn: &C,
    session_id: i32,
    now: DateTime<Utc>,
) -> Result<Option<sessions::Model>, sea_orm::DbErr> {
    let ended = sessions::Entity::delete_many()
        .filter(sessions::Column::Id.eq(session_id))
        .filter(is_idle(now))
        .exec(conn)
        .await?
        .rows_affected;
    if ended > 0 {
        return Ok(None);
    }
    sessions::Entity::find_by_id(session_id).one(conn).await
}

/// Delete every session unused for longer than the limit, and return how
/// many. The check on each request already refuses them; this also ends what
/// refers to a session without making a request with it.
pub(crate) async fn end_idle_sessions<C: ConnectionTrait>(conn: &C) -> Result<u64, sea_orm::DbErr> {
    Ok(sessions::Entity::delete_many()
        .filter(sessions::Column::MfaPending.eq(false))
        .filter(is_idle(Utc::now()))
        .exec(conn)
        .await?
        .rows_affected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_test_support::{auth_state, insert_user, router, send_with_headers};
    use axum::http::StatusCode;
    use sea_orm::{ActiveModelTrait, ActiveValue::Set, DatabaseConnection};
    use std::sync::Arc;
    use temps_test_utils::TestDatabase;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        pairs
            .iter()
            .map(|(name, value)| {
                (
                    axum::http::HeaderName::try_from(*name).unwrap(),
                    value.parse().unwrap(),
                )
            })
            .collect()
    }

    #[test]
    fn a_page_refreshing_itself_is_not_somebody_using_it() {
        assert_eq!(SessionUse::of(&headers(&[])), SessionUse::Person);
        assert_eq!(
            SessionUse::of(&headers(&[("accept", "application/json")])),
            SessionUse::Person
        );
        for background in [
            ("x-temps-background", "1"),
            ("accept", "text/event-stream"),
            ("upgrade", "websocket"),
        ] {
            assert_eq!(
                SessionUse::of(&headers(&[background])),
                SessionUse::Background,
                "{background:?}"
            );
        }
    }

    struct Fixture {
        _test_db: TestDatabase,
        db: Arc<DatabaseConnection>,
        state: Arc<crate::AuthState>,
        app: axum::Router,
    }

    impl Fixture {
        async fn new(settings: serde_json::Value) -> Option<Self> {
            let test_db = match TestDatabase::with_migrations().await {
                Ok(db) => db,
                Err(error)
                    if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
                {
                    println!("Docker not available, skipping test: {error}");
                    return None;
                }
                Err(error) => panic!("test database setup failed: {error}"),
            };
            let db = test_db.db.clone();
            temps_entities::settings::ActiveModel {
                id: Set(1),
                data: Set(settings),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .unwrap();
            let state = auth_state(db.clone());
            state.user_service.initialize_roles().await.unwrap();
            let app = router(state.clone(), db.clone());
            Some(Self {
                _test_db: test_db,
                db,
                state,
                app,
            })
        }

        async fn store(&self, settings: serde_json::Value) {
            temps_entities::settings::Entity::update_many()
                .col_expr(
                    temps_entities::settings::Column::Data,
                    Expr::value(settings),
                )
                .exec(self.db.as_ref())
                .await
                .unwrap();
        }

        /// A session last used `minutes` ago: its cookie and its id.
        async fn session(&self, user_id: i32, minutes: i64) -> (String, i32) {
            let cookie = crate::http_test_support::session_cookie(&self.state, user_id).await;
            let newest = {
                use sea_orm::QueryOrder;
                sessions::Entity::find()
                    .filter(sessions::Column::UserId.eq(user_id))
                    .order_by_desc(sessions::Column::Id)
                    .one(self.db.as_ref())
                    .await
                    .unwrap()
                    .unwrap()
            };
            let id = newest.id;
            let mut row: sessions::ActiveModel = newest.into();
            row.last_seen_at = Set(Utc::now() - Duration::minutes(minutes));
            row.update(self.db.as_ref()).await.unwrap();
            (cookie, id)
        }

        async fn get(&self, cookie: &str, extra: &[(&str, &str)]) -> StatusCode {
            let mut request = vec![("cookie", cookie)];
            request.extend_from_slice(extra);
            send_with_headers(&self.app, "GET", "/user/me", &request, None)
                .await
                .0
        }

        async fn idle_for(&self, session_id: i32) -> Option<Duration> {
            sessions::Entity::find_by_id(session_id)
                .one(self.db.as_ref())
                .await
                .unwrap()
                .map(|row| Utc::now() - row.last_seen_at)
        }
    }

    #[tokio::test]
    async fn an_unused_session_ends_and_one_in_use_does_not() {
        let Some(fx) = Fixture::new(serde_json::json!({ "session_idle_minutes": 30 })).await else {
            return;
        };
        let user = insert_user(&fx.db, "idle@example.test").await;
        let (idle, idle_id) = fx.session(user.id, 32).await;
        let (in_use, in_use_id) = fx.session(user.id, 29).await;

        assert_eq!(fx.get(&idle, &[]).await, StatusCode::UNAUTHORIZED);
        assert!(
            fx.idle_for(idle_id).await.is_none(),
            "ended for good, so raising the limit does not bring it back"
        );
        assert_eq!(fx.get(&in_use, &[]).await, StatusCode::OK);
        let idle_for = fx.idle_for(in_use_id).await.unwrap();
        assert!(idle_for < Duration::minutes(1), "{idle_for}");
    }

    #[tokio::test]
    async fn a_page_refreshing_itself_does_not_keep_the_session_alive() {
        let Some(fx) = Fixture::new(serde_json::json!({ "session_idle_minutes": 30 })).await else {
            return;
        };
        let user = insert_user(&fx.db, "background@example.test").await;
        let (cookie, id) = fx.session(user.id, 20).await;
        let background = [(BACKGROUND_HEADER, "1")];
        assert_eq!(fx.get(&cookie, &background).await, StatusCode::OK);
        assert!(fx.idle_for(id).await.unwrap() > Duration::minutes(19));

        // The mark does not get a request past the limit either.
        let (expired, _) = fx.session(user.id, 32).await;
        assert_eq!(
            fx.get(&expired, &background).await,
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn without_a_limit_nothing_ends_and_use_is_still_recorded() {
        let Some(fx) = Fixture::new(serde_json::json!({})).await else {
            return;
        };
        let user = insert_user(&fx.db, "no-limit@example.test").await;
        let (cookie, id) = fx.session(user.id, 60 * 24 * 3).await;
        assert_eq!(end_idle_sessions(fx.db.as_ref()).await.unwrap(), 0);
        assert_eq!(fx.get(&cookie, &[]).await, StatusCode::OK);
        assert!(fx.idle_for(id).await.unwrap() < Duration::minutes(1));
    }

    /// The row says it was used a moment ago, so a second request writes
    /// nothing: the stored time does not move.
    #[tokio::test]
    async fn use_is_written_at_most_once_per_interval() {
        let Some(fx) = Fixture::new(serde_json::json!({})).await else {
            return;
        };
        let user = insert_user(&fx.db, "burst@example.test").await;
        let (cookie, id) = fx.session(user.id, 5).await;
        assert_eq!(fx.get(&cookie, &[]).await, StatusCode::OK);
        let stored = || async {
            sessions::Entity::find_by_id(id)
                .one(fx.db.as_ref())
                .await
                .unwrap()
                .unwrap()
                .last_seen_at
        };
        let first = stored().await;
        for _ in 0..3 {
            assert_eq!(fx.get(&cookie, &[]).await, StatusCode::OK);
        }
        assert_eq!(stored().await, first);

        // One interval later it is written again: any longer and the lag the
        // limit allows for would be too short.
        let earlier = Utc::now() - LAST_SEEN_INTERVAL - Duration::seconds(1);
        sessions::Entity::update_many()
            .col_expr(sessions::Column::LastSeenAt, Expr::value(earlier))
            .filter(sessions::Column::Id.eq(id))
            .exec(fx.db.as_ref())
            .await
            .unwrap();
        assert_eq!(fx.get(&cookie, &[]).await, StatusCode::OK);
        assert!(stored().await > earlier + LAST_SEEN_INTERVAL);
    }

    #[tokio::test]
    async fn the_sweep_ends_idle_sessions_only() {
        let Some(fx) = Fixture::new(serde_json::json!({ "session_idle_minutes": 30 })).await else {
            return;
        };
        let user = insert_user(&fx.db, "sweep@example.test").await;
        let (_, idle_id) = fx.session(user.id, 45).await;
        let (_, in_use_id) = fx.session(user.id, 10).await;
        assert_eq!(end_idle_sessions(fx.db.as_ref()).await.unwrap(), 1);
        assert!(fx.idle_for(idle_id).await.is_none());
        assert!(fx.idle_for(in_use_id).await.is_some());
    }

    /// Stored settings can hold anything. A limit that is not a number must
    /// not read as "no limit", nor may one out of range fail every request.
    #[tokio::test]
    async fn a_limit_that_makes_no_sense_is_brought_into_range() {
        let Some(fx) = Fixture::new(serde_json::json!({})).await else {
            return;
        };
        for (stored, minutes) in [
            (serde_json::json!({}), None),
            (serde_json::json!({ "session_idle_minutes": null }), None),
            (serde_json::json!({ "session_idle_minutes": "30" }), Some(5)),
            (serde_json::json!({ "session_idle_minutes": 0 }), Some(5)),
            (serde_json::json!({ "session_idle_minutes": 30 }), Some(30)),
            (
                serde_json::json!({ "session_idle_minutes": 30.9 }),
                Some(30),
            ),
            (
                serde_json::json!({ "session_idle_minutes": 1e12 }),
                Some(7 * 24 * 60),
            ),
        ] {
            fx.store(stored.clone()).await;
            assert_eq!(
                session_rules_on(fx.db.as_ref()).await.unwrap().idle_limit(),
                minutes.map(|minutes| Duration::minutes(minutes) + LAST_SEEN_LAG),
                "{stored}"
            );
        }
    }

    /// The stored time can be a minute behind the last use, so a session is
    /// not ended until even that would be too long ago.
    #[tokio::test]
    async fn the_time_between_two_records_never_shortens_the_limit() {
        let Some(fx) = Fixture::new(serde_json::json!({ "session_idle_minutes": 30 })).await else {
            return;
        };
        let user = insert_user(&fx.db, "granularity@example.test").await;
        let (cookie, id) = fx.session(user.id, 30).await;
        assert_eq!(end_idle_sessions(fx.db.as_ref()).await.unwrap(), 0);
        assert_eq!(fx.get(&cookie, &[]).await, StatusCode::OK);
        assert!(fx.idle_for(id).await.is_some());
    }

    /// Between a request finding a session idle and ending it, somebody may
    /// have used it or raised the limit: it goes on.
    #[tokio::test]
    async fn a_session_is_judged_by_what_is_stored_when_it_would_end() {
        let Some(fx) = Fixture::new(serde_json::json!({ "session_idle_minutes": 30 })).await else {
            return;
        };
        let user = insert_user(&fx.db, "race@example.test").await;
        let (_, used) = fx.session(user.id, 1).await;
        let (_, idle) = fx.session(user.id, 45).await;
        let end = |id| end_if_idle(fx.db.as_ref(), id, Utc::now());
        assert_eq!(end(used).await.unwrap().map(|row| row.id), Some(used));

        fx.store(serde_json::json!({ "session_idle_minutes": 60 }))
            .await;
        assert_eq!(end(idle).await.unwrap().map(|row| row.id), Some(idle));
        fx.store(serde_json::json!({ "session_idle_minutes": 30 }))
            .await;
        assert_eq!(end(idle).await.unwrap(), None);
        assert!(fx.idle_for(idle).await.is_none());
        assert_eq!(end(idle).await.unwrap(), None, "already gone");
    }

    #[tokio::test]
    async fn a_lookup_elsewhere_can_leave_out_idle_sessions() {
        let Some(fx) = Fixture::new(serde_json::json!({ "session_idle_minutes": 30 })).await else {
            return;
        };
        let user = insert_user(&fx.db, "lookup@example.test").await;
        let (_, in_use) = fx.session(user.id, 10).await;
        let (_, idle) = fx.session(user.id, 45).await;
        let db = fx.db.as_ref();
        let found = |id| async move {
            sessions::Entity::find_by_id(id)
                .filter(session_not_idle(Utc::now()))
                .one(db)
                .await
                .unwrap()
                .is_some()
        };
        assert!(found(in_use).await);
        assert!(!found(idle).await);
        fx.store(serde_json::json!({})).await;
        assert!(found(idle).await, "no limit");
    }
}
