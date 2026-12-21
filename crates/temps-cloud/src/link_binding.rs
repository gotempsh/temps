// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The record of which Temps Cloud link belongs to this database.
//!
//! The link lives in the data directory and the telemetry in the database;
//! nothing else ties them together. The server records its link here when it
//! applies one, so a tool that loads a link from a data directory can prove
//! it belongs to the database it is about to read from before sending
//! anything (`temps cloud-telemetry-backfill`).

use sea_orm::sea_query::OnConflict;
use sea_orm::{ActiveValue::Set, ConnectionTrait, EntityTrait};
use temps_cloud_client::LinkedDestination;
use temps_entities::cloud_link_binding;
use thiserror::Error;

const BINDING_ROW: i32 = 1;

#[derive(Debug, Error)]
pub enum CloudLinkBindingError {
    #[error("Could not record Cloud link instance {instance_id} ({backend_url}) as this database's link: {source}")]
    Record {
        instance_id: uuid::Uuid,
        backend_url: String,
        #[source]
        source: sea_orm::DbErr,
    },
    #[error("Could not read which Cloud link this database belongs to: {source}")]
    Read {
        #[source]
        source: sea_orm::DbErr,
    },
}

/// Record `destination` as the link this database's installation uses,
/// replacing whatever was recorded before.
pub async fn record_link_binding<C: ConnectionTrait>(
    db: &C,
    destination: &LinkedDestination,
) -> Result<(), CloudLinkBindingError> {
    let row = cloud_link_binding::ActiveModel {
        id: Set(BINDING_ROW),
        link_instance_id: Set(destination.instance_id),
        backend_url: Set(destination.base_url.clone()),
        recorded_at: Set(chrono::Utc::now()),
    };
    cloud_link_binding::Entity::insert(row)
        .on_conflict(
            OnConflict::column(cloud_link_binding::Column::Id)
                .update_columns([
                    cloud_link_binding::Column::LinkInstanceId,
                    cloud_link_binding::Column::BackendUrl,
                    cloud_link_binding::Column::RecordedAt,
                ])
                .to_owned(),
        )
        .exec_without_returning(db)
        .await
        .map_err(|source| CloudLinkBindingError::Record {
            instance_id: destination.instance_id,
            backend_url: destination.base_url.clone(),
            source,
        })?;
    Ok(())
}

/// The link the server last recorded for this database, `None` when it has
/// recorded none (a database the server has not started on with a linked
/// instance since this record was introduced).
pub async fn recorded_link_binding<C: ConnectionTrait>(
    db: &C,
) -> Result<Option<LinkedDestination>, CloudLinkBindingError> {
    let row = cloud_link_binding::Entity::find_by_id(BINDING_ROW)
        .one(db)
        .await
        .map_err(|source| CloudLinkBindingError::Read { source })?;
    Ok(row.map(|row| LinkedDestination {
        instance_id: row.link_instance_id,
        base_url: row.backend_url,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn postgres_or_skip(name: &str) -> Option<temps_test_utils::TestDatabase> {
        match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(database) => Some(database),
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Docker unavailable; skipping {name}: {error}");
                None
            }
            Err(error) => panic!("failed to create the {name} test database: {error}"),
        }
    }

    #[tokio::test]
    async fn the_recorded_link_is_replaced_by_the_next_one_and_read_back() {
        let Some(database) = postgres_or_skip("link binding round trip").await else {
            return;
        };
        let db = database.connection();
        assert_eq!(recorded_link_binding(db).await.unwrap(), None);

        let first = LinkedDestination {
            instance_id: uuid::Uuid::new_v4(),
            base_url: "https://cloud.example.test".into(),
        };
        record_link_binding(db, &first).await.unwrap();
        assert_eq!(recorded_link_binding(db).await.unwrap(), Some(first));

        let second = LinkedDestination {
            instance_id: uuid::Uuid::new_v4(),
            base_url: "https://other-cloud.example.test".into(),
        };
        record_link_binding(db, &second).await.unwrap();
        assert_eq!(
            recorded_link_binding(db).await.unwrap(),
            Some(second),
            "a re-enrollment replaces the recorded link rather than adding one"
        );
    }
}
