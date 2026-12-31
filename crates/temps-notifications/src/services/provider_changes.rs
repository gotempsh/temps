// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Changing or deleting a notification provider for somebody.
//!
//! Whoever can edit a provider approved to receive security notifications
//! can send them somewhere else, or nowhere, so who may do it is decided
//! here, next to the write: under the lock every channel change shares, the
//! provider's approval is read, the caller is refused or the change is made,
//! and the destinations it took away are told.

use super::*;
use crate::security_events::departed::departed_destination_notice;

/// The operation a changed provider is audited and announced as.
pub const PROVIDER_UPDATED_OPERATION: &str = "NOTIFICATION_PROVIDER_UPDATED";
/// The operation a deleted provider is audited and announced as.
pub const PROVIDER_DELETED_OPERATION: &str = "NOTIFICATION_PROVIDER_DELETED";

/// Who changes a provider, and what they may decide.
#[derive(Debug, Clone)]
pub struct ProviderEditor {
    /// The account, as [`crate::security_events::departed::actor_name`]
    /// gives it, for the notice to a destination the change takes away.
    pub name: String,
    pub ip_address: Option<String>,
    /// The change was asked for by the account's assistant, which acts on
    /// text others can write.
    pub from_assistant: bool,
    /// The projects the account may change this provider for: a provider
    /// whose routes forward another one is not changed.
    pub approval: ProviderChangeApproval,
    /// Whether the account may decide who receives security notifications.
    /// Being allowed to edit providers, as ordinary users are, is not enough.
    pub decides_security_destinations: bool,
}

/// A provider that was changed.
#[derive(Debug, Clone)]
pub struct ChangedProvider {
    pub provider: notification_providers::Model,
    /// Whether it was approved to receive security notifications.
    pub receives_security_events: bool,
}

/// A provider that was deleted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeletedProvider {
    /// Whether it was approved to receive security notifications.
    pub receives_security_events: bool,
}

/// Why a provider was not changed or deleted.
#[derive(Debug, thiserror::Error)]
pub enum ProviderChangeError {
    #[error(
        "Could not check whether provider {provider_id} receives security notifications, \
         so it was not changed: {source}"
    )]
    NotChecked {
        provider_id: i32,
        #[source]
        source: sea_orm::DbErr,
    },

    #[error(
        "Provider {provider_id} receives security notifications, so the assistant cannot \
         change or delete it. An administrator can, in the notification settings."
    )]
    AssistantRefused { provider_id: i32 },

    #[error(
        "Provider {provider_id} receives security notifications, so only an account that \
         may decide who receives them can change or delete it"
    )]
    AdministratorOnly { provider_id: i32 },

    /// The change itself failed; the source names the provider.
    #[error(transparent)]
    Write(#[from] NotificationError),
}

/// A change to a provider in progress: from
/// [`NotificationService::begin_provider_change`], before anything is
/// written, to [`NotificationService::finish_provider_change`], after it
/// succeeded.
struct ProviderChange {
    /// Held so the comparison after the change sees this change alone, and so
    /// the provider is not approved between the check and the write.
    channel_change: tokio::sync::OwnedMutexGuard<()>,
    /// Set for a provider approved to receive security notifications: who
    /// receives them now.
    approved: Option<DestinationSnapshot>,
}

impl NotificationService {
    /// Change provider `provider_id` for `editor`, and tell the destinations
    /// that no longer receive security notifications after it. A type-specific
    /// endpoint names the type it changes. `None` when there is no such
    /// provider.
    ///
    /// It takes the lock every channel change shares, so whatever the update
    /// waits for on the network comes first
    /// ([`UpdateProviderRequest::check_destination`]).
    pub async fn change_provider(
        self: &Arc<Self>,
        provider_id: i32,
        expected_type: Option<&'static str>,
        update: CheckedProviderUpdate,
        editor: &ProviderEditor,
    ) -> std::result::Result<Option<ChangedProvider>, ProviderChangeError> {
        let change = self.begin_provider_change(provider_id, editor).await?;
        let receives_security_events = change.approved.is_some();
        let updated = match expected_type {
            Some(expected) => {
                self.update_provider_of_type(provider_id, expected, update, &editor.approval)
                    .await?
            }
            None => {
                self.update_provider_authorized(provider_id, update, &editor.approval)
                    .await?
            }
        };
        let Some(provider) = updated else {
            return Ok(None);
        };
        self.finish_provider_change(
            change,
            editor,
            PROVIDER_UPDATED_OPERATION,
            &[
                ("provider_id", provider.id.to_string()),
                ("provider_type", provider.provider_type.clone()),
            ],
        );
        Ok(Some(ChangedProvider {
            provider,
            receives_security_events,
        }))
    }

    /// Delete provider `provider_id` for `editor`, and tell the destinations
    /// that no longer receive security notifications after it. `None` when
    /// there is no such provider. See [`Self::delete_provider_authorized`] for the
    /// providers that cannot be deleted.
    pub async fn remove_provider(
        self: &Arc<Self>,
        provider_id: i32,
        editor: &ProviderEditor,
    ) -> std::result::Result<Option<DeletedProvider>, ProviderChangeError> {
        let change = self.begin_provider_change(provider_id, editor).await?;
        let receives_security_events = change.approved.is_some();
        if !self
            .delete_provider_authorized(provider_id, &editor.approval)
            .await?
        {
            return Ok(None);
        }
        self.finish_provider_change(
            change,
            editor,
            PROVIDER_DELETED_OPERATION,
            &[("provider_id", provider_id.to_string())],
        );
        Ok(Some(DeletedProvider {
            receives_security_events,
        }))
    }

    /// Before provider `provider_id` is changed or deleted: refuse it when
    /// the provider was approved to receive security notifications and
    /// `editor` may not decide who does.
    async fn begin_provider_change(
        &self,
        provider_id: i32,
        editor: &ProviderEditor,
    ) -> std::result::Result<ProviderChange, ProviderChangeError> {
        let not_checked = |source| ProviderChangeError::NotChecked {
            provider_id,
            source,
        };
        let channel_change = self.lock_channel_changes().await;
        if !self
            .receives_security_events(provider_id)
            .await
            .map_err(not_checked)?
        {
            return Ok(ProviderChange {
                channel_change,
                approved: None,
            });
        }
        if editor.from_assistant {
            return Err(ProviderChangeError::AssistantRefused { provider_id });
        }
        if !editor.decides_security_destinations {
            return Err(ProviderChangeError::AdministratorOnly { provider_id });
        }
        let approved = self.snapshot_destinations().await.map_err(not_checked)?;
        Ok(ProviderChange {
            channel_change,
            approved: Some(approved),
        })
    }

    /// Right after a change to a provider that receives security
    /// notifications succeeded, before anything else is awaited: tell the
    /// destinations the change took away, in the background
    /// ([`Self::tell_departed_in_background`]). Does nothing for a provider
    /// that does not receive them.
    fn finish_provider_change(
        self: &Arc<Self>,
        change: ProviderChange,
        editor: &ProviderEditor,
        operation: &'static str,
        values: &[(&str, String)],
    ) {
        let ProviderChange {
            channel_change,
            approved: Some(before),
        } = change
        else {
            return;
        };
        let Some(notice) = departed_destination_notice(
            operation,
            &editor.name,
            values,
            editor.ip_address.as_deref(),
            Utc::now(),
        ) else {
            return;
        };
        self.tell_departed_in_background(channel_change, before, notice, operation);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt;
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};
    use temps_entities::{notification_route_providers, security_notification_destinations};

    const PROVIDER: i32 = 9;

    fn service_over(db: MockDatabase) -> Arc<NotificationService> {
        Arc::new(NotificationService::new(
            Arc::new(db.into_connection()),
            Arc::new(temps_core::EncryptionService::new_from_password(
                "provider-change-test",
            )),
        ))
    }

    fn administrator() -> ProviderEditor {
        ProviderEditor {
            name: "Ada".to_string(),
            ip_address: Some("203.0.113.7".to_string()),
            from_assistant: false,
            approval: ProviderChangeApproval::EveryProject,
            decides_security_destinations: true,
        }
    }

    fn approval() -> security_notification_destinations::Model {
        security_notification_destinations::Model {
            id: 1,
            provider_id: Some(PROVIDER),
            approved_by: None,
            approved_at: Utc::now(),
        }
    }

    fn provider() -> notification_providers::Model {
        notification_providers::Model {
            id: PROVIDER,
            name: "Alerts".to_string(),
            provider_type: "slack".to_string(),
            config: String::new(),
            enabled: true,
            use_for_account_email: false,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    /// The answers a deletion that goes through asks for.
    fn deletion(db: MockDatabase) -> MockDatabase {
        db.append_query_results([vec![provider()]])
            .append_query_results([Vec::<notification_route_providers::Model>::new()])
            .append_exec_results([MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
    }

    async fn switch_off(
        service: &Arc<NotificationService>,
        editor: &ProviderEditor,
    ) -> std::result::Result<Option<ChangedProvider>, ProviderChangeError> {
        let update = UpdateProviderRequest {
            name: None,
            config: None,
            enabled: Some(false),
            use_for_account_email: None,
        };
        service
            .change_provider(PROVIDER, None, update.check_destination().await, editor)
            .await
    }

    /// An approved provider is neither changed nor deleted by an assistant,
    /// not even an administrator's, or by an account that may only edit
    /// ordinary providers. The refusal comes before anything else is read or
    /// written: the database has only the approval to give.
    #[tokio::test]
    async fn an_approved_provider_is_changed_only_by_an_administrator_in_person() {
        let assistant = ProviderEditor {
            from_assistant: true,
            ..administrator()
        };
        let operator = ProviderEditor {
            decides_security_destinations: false,
            ..administrator()
        };
        let approved = || {
            service_over(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([vec![approval()]]),
            )
        };

        let service = approved();
        assert!(matches!(
            service.remove_provider(PROVIDER, &assistant).await,
            Err(ProviderChangeError::AssistantRefused {
                provider_id: PROVIDER
            })
        ));
        // A refusal does not leave the lock behind.
        assert!(service.lock_channel_changes().now_or_never().is_some());
        assert!(matches!(
            switch_off(&approved(), &assistant).await,
            Err(ProviderChangeError::AssistantRefused {
                provider_id: PROVIDER
            })
        ));
        assert!(matches!(
            approved().remove_provider(PROVIDER, &operator).await,
            Err(ProviderChangeError::AdministratorOnly {
                provider_id: PROVIDER
            })
        ));
        assert!(matches!(
            switch_off(&approved(), &operator).await,
            Err(ProviderChangeError::AdministratorOnly {
                provider_id: PROVIDER
            })
        ));
    }

    /// A provider nobody approved is an ordinary one: the same callers change
    /// it as before, it is not reported as a security destination, and nobody
    /// is told.
    #[tokio::test]
    async fn an_ordinary_provider_needs_no_administrator() {
        for from_assistant in [false, true] {
            let service = service_over(deletion(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results(
                        [Vec::<security_notification_destinations::Model>::new()],
                    ),
            ));
            let editor = ProviderEditor {
                from_assistant,
                decides_security_destinations: false,
                ..administrator()
            };
            let deleted = service
                .remove_provider(PROVIDER, &editor)
                .await
                .expect("an ordinary provider is not protected");
            assert_eq!(
                deleted,
                Some(DeletedProvider {
                    receives_security_events: false
                })
            );
            // No notice took the lock with it.
            assert!(service.lock_channel_changes().now_or_never().is_some());
        }
    }

    /// When it cannot be told whether the provider is approved, or who
    /// receives security notifications now, it is not changed.
    #[tokio::test]
    async fn a_provider_whose_approval_cannot_be_read_is_not_changed() {
        let unavailable = || sea_orm::DbErr::Custom("unavailable".to_string());
        for db in [
            MockDatabase::new(DatabaseBackend::Postgres).append_query_errors([unavailable()]),
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![approval()]])
                .append_query_errors([unavailable()]),
        ] {
            let service = service_over(db);
            assert!(matches!(
                service.remove_provider(PROVIDER, &administrator()).await,
                Err(ProviderChangeError::NotChecked {
                    provider_id: PROVIDER,
                    ..
                })
            ));
        }
    }

    /// The notice to destinations a change took away is owned by its own
    /// task from the moment the change succeeds: the task holds the
    /// channel-change lock through the comparison, so a request dropped by a
    /// disconnecting client takes neither with it, and releases the lock
    /// once it knows what the change took away.
    #[tokio::test]
    async fn a_departed_notice_owns_the_channel_change_until_its_comparison() {
        // Provider 9 is approved, and is gone once it is deleted.
        let service = service_over(
            deletion(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([vec![approval()]])
                    .append_query_results([vec![(
                        approval(),
                        None::<notification_providers::Model>,
                    )]]),
            )
            .append_query_results([Vec::<security_notification_destinations::Model>::new()]),
        );
        let deleted = service
            .remove_provider(PROVIDER, &administrator())
            .await
            .expect("an administrator may delete an approved provider");
        assert_eq!(
            deleted,
            Some(DeletedProvider {
                receives_security_events: true
            })
        );

        // The caller has its answer; the task still holds the lock.
        assert!(service.lock_channel_changes().now_or_never().is_none());
        // And lets it go once it has compared.
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            service.lock_channel_changes(),
        )
        .await
        .expect("the notice task releases the channel-change lock after comparing");
    }

    /// A change that did not happen takes no destination away: the lock is
    /// free at once, with no notice on its way.
    #[tokio::test]
    async fn a_provider_that_does_not_exist_tells_nobody() {
        let service = service_over(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![approval()]])
                .append_query_results([vec![(approval(), None::<notification_providers::Model>)]])
                .append_query_results([Vec::<notification_providers::Model>::new()]),
        );
        let changed = switch_off(&service, &administrator())
            .await
            .expect("the lookup works");
        assert!(changed.is_none());
        assert!(service.lock_channel_changes().now_or_never().is_some());
    }
}
