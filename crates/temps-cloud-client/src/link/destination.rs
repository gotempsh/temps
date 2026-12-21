// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Where a linked credential sends data, and the origin check that keeps it
//! from being pointed anywhere else.

use uuid::Uuid;

use super::CloudLink;
use crate::state::EnrollmentState;
use crate::BackendUrl;

/// The Cloud instance and origin a linked credential belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedDestination {
    pub instance_id: Uuid,
    pub base_url: String,
}

/// A linked credential is bound to its origin: pointing it elsewhere would
/// send the token, and the telemetry buffered for that origin, to another
/// backend.
pub(super) fn refuse_origin_change(
    existing: &EnrollmentState,
    requested: &str,
) -> Result<(), crate::state::StateError> {
    if existing.is_linked() && existing.base_url != requested {
        return Err(crate::state::StateError::BackendChangeRequiresDisconnect {
            current: existing.base_url.clone(),
            requested: requested.to_string(),
        });
    }
    Ok(())
}

impl CloudLink {
    /// The instance and origin of the credential this link holds, `None`
    /// when it holds none. What the server records as this database's link
    /// ([`Self::linked_destination`] is the checked read).
    pub fn destination(&self) -> Option<LinkedDestination> {
        self.state
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .filter(|state| state.is_linked())
            .map(|state| LinkedDestination {
                instance_id: state.instance_id,
                base_url: state.base_url.clone(),
            })
    }

    /// Where this link's credential would send data, checked against the
    /// backend the settings row names: the comparison [`Self::configure`]
    /// makes at server startup, without changing anything. `Ok(None)` when
    /// the link holds no credential; a backend the credential was not issued
    /// by is refused with `BackendChangeRequiresDisconnect`, as the server
    /// refuses it.
    pub fn linked_destination(
        &self,
        configured: &BackendUrl,
    ) -> Result<Option<LinkedDestination>, crate::state::StateError> {
        self.ensure_state_readable()?;
        let guard = self.state.read().unwrap_or_else(|p| p.into_inner());
        let Some(existing) = guard.as_ref().filter(|state| state.is_linked()) else {
            return Ok(None);
        };
        refuse_origin_change(existing, configured.as_str())?;
        Ok(Some(LinkedDestination {
            instance_id: existing.instance_id,
            base_url: existing.base_url.clone(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link_with_state(state: Option<serde_json::Value>) -> (tempfile::TempDir, CloudLink) {
        let directory = tempfile::tempdir().expect("temporary data directory");
        if let Some(state) = state {
            let state_dir = directory.path().join("cloud-link");
            std::fs::create_dir_all(&state_dir).expect("state dir");
            std::fs::write(state_dir.join("state.json"), state.to_string()).expect("state file");
        }
        let link =
            CloudLink::load_for_loopback_development(directory.path().to_path_buf(), "test-agent");
        (directory, link)
    }

    fn backend(value: &str) -> BackendUrl {
        BackendUrl::loopback_development(value).expect("a loopback test backend")
    }

    #[test]
    fn the_destination_is_checked_against_the_backend_the_way_startup_checks_it() {
        let origin = backend("http://127.0.0.1:9");
        let instance_id = Uuid::new_v4();
        let (_directory, link) = link_with_state(Some(serde_json::json!({
            "instance_id": instance_id,
            "base_url": origin.as_str(),
            "allow_loopback_development": true,
            "token": "test-link-token",
            "tenant_id": serde_json::Value::Null,
            "account_email": serde_json::Value::Null,
        })));
        let expected = LinkedDestination {
            instance_id,
            base_url: origin.as_str().to_string(),
        };

        assert_eq!(link.destination(), Some(expected.clone()));
        assert_eq!(link.linked_destination(&origin).unwrap(), Some(expected));

        let elsewhere = backend("http://127.0.0.1:10");
        let refused = link
            .linked_destination(&elsewhere)
            .expect_err("a backend that did not issue the credential is refused");
        assert!(
            matches!(
                &refused,
                crate::state::StateError::BackendChangeRequiresDisconnect { current, requested }
                    if current == origin.as_str() && requested == elsewhere.as_str()
            ),
            "{refused}"
        );
        // The same refusal `configure` gives at startup.
        assert!(matches!(
            link.configure(elsewhere),
            Err(crate::state::StateError::BackendChangeRequiresDisconnect { .. })
        ));
    }

    #[test]
    fn a_link_without_a_credential_has_no_destination() {
        let (_directory, link) = link_with_state(None);
        assert_eq!(link.destination(), None);
        assert_eq!(
            link.linked_destination(&backend("http://127.0.0.1:9"))
                .unwrap(),
            None
        );
    }
}
