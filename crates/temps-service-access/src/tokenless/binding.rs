// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! One strict session per sandbox binding. Rules retain their own deadlines,
//! including when multiple services share a destination. Preparation grants no
//! authority: the coordinator must authorize every input before signing.
use super::*;
use std::collections::HashSet;

pub const MAX_BINDING_GRANTS: usize = 16;

#[derive(Debug)]
pub struct PreparedBinding {
    target: BindingTarget,
    version: u64,
    grants: Vec<PreparedSession>,
    claims: SessionClaims,
}

/// Labels the data plane copies into every audit event of this binding as
/// `label.<key>`. A refused request that matched no rule carries no grant, and
/// its scope names only the project, so these are what tell the access log
/// which sandbox or agent key, and which run or session of it, made the
/// request.
pub const SANDBOX_LABEL: &str = "sandbox_id";
pub const AGENT_KEY_LABEL: &str = "api_key_id";
pub const RUNTIME_LABEL: &str = "runtime_id";

/// The access session an agent binding serves, read from the session row
/// when the binding is planned, never from anything the agent sends. The
/// data plane copies them into every event as `label.<key>`, so a refusal
/// that matched no rule (and so names no grant) is still stored with its
/// consumer, session, vault and project (ADR-132 §5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionLabels {
    pub consumer_id: String,
    pub session_id: String,
    pub vault_id: String,
    pub project_id: Option<i32>,
}

pub const CONSUMER_LABEL: &str = "consumer_id";
pub const SESSION_LABEL: &str = "session_id";
pub const VAULT_LABEL: &str = "vault_id";
pub const PROJECT_LABEL: &str = "project_id";

fn binding_labels(
    target: &BindingTarget,
    session: Option<&SessionLabels>,
) -> BTreeMap<String, String> {
    let consumer = match target.consumer {
        BindingConsumer::Sandbox(id) => (SANDBOX_LABEL.to_owned(), id.to_string()),
        BindingConsumer::ApiKey(id) => (AGENT_KEY_LABEL.to_owned(), id.to_string()),
    };
    let mut labels = BTreeMap::from([
        consumer,
        (RUNTIME_LABEL.to_owned(), target.incarnation_id.to_string()),
    ]);
    if let Some(session) = session {
        labels.insert(CONSUMER_LABEL.to_owned(), session.consumer_id.clone());
        labels.insert(SESSION_LABEL.to_owned(), session.session_id.clone());
        labels.insert(VAULT_LABEL.to_owned(), session.vault_id.clone());
        if let Some(project_id) = session.project_id {
            labels.insert(PROJECT_LABEL.to_owned(), project_id.to_string());
        }
    }
    labels
}

impl PreparedBinding {
    pub fn prepare(
        requests: Vec<PrepareSession>,
        version: u64,
        now: DateTime<Utc>,
    ) -> Result<Self, PreparationError> {
        Self::prepare_labelled(requests, version, now, None)
    }

    /// [`Self::prepare`] for a binding that serves one access session, whose
    /// labels it carries.
    pub fn prepare_labelled(
        requests: Vec<PrepareSession>,
        version: u64,
        now: DateTime<Utc>,
        session: Option<&SessionLabels>,
    ) -> Result<Self, PreparationError> {
        let invalid = |reason| PreparationError::Invalid {
            grant_id: "binding".into(),
            reason,
        };
        if version == 0 || requests.is_empty() || requests.len() > MAX_BINDING_GRANTS {
            return Err(invalid(
                "binding version must be positive and contain 1 to 16 grants",
            ));
        }
        let grants = requests
            .into_iter()
            .map(|request| PreparedSession::prepare(request, now))
            .collect::<Result<Vec<_>, _>>()?;
        let first = grants
            .first()
            .ok_or_else(|| invalid("binding needs a grant"))?;
        let target = first.target.clone();
        let mut ids = HashSet::new();
        let mut rules = Vec::new();
        let mut deadlines = BTreeMap::new();
        let mut expires_at = first.claims.exp;
        for grant in &grants {
            if grant.target != target {
                return Err(invalid(
                    "all grants must address the same project, consumer, node and incarnation",
                ));
            }
            if !ids.insert(grant.grant_id.clone()) {
                return Err(invalid("a grant cannot occur twice in a binding"));
            }
            for rule in &grant.claims.rules {
                rules.push(*rule);
                deadlines.insert(*rule, grant.claims.exp);
            }
            expires_at = expires_at.max(grant.claims.exp);
        }
        let ttl = u64::try_from((expires_at - now).num_seconds())
            .map_err(|_| invalid("binding deadline cannot be represented"))?;
        let sdk = |operation, source| PreparationError::Sdk {
            grant_id: "binding".into(),
            operation,
            source,
        };
        let claims = SessionClaims::new(
            first.claims.scope.clone(),
            rules,
            ttl,
            None,
            binding_labels(&target, session),
            now,
            86400,
        )
        .map_err(|source| sdk("binding claims", source))?
        .strict()
        .for_node(NodeId(target.node_id))
        .for_binding(&target.incarnation_id.to_string(), 1)
        .map_err(|source| sdk("binding identity", source))?
        .with_rule_deadlines(&deadlines, now)
        .map_err(|source| sdk("grant deadlines", source))?;
        Ok(Self {
            target,
            version,
            grants,
            claims,
        })
    }

    pub fn target(&self) -> &BindingTarget {
        &self.target
    }
    pub fn version(&self) -> u64 {
        self.version
    }
    pub fn grants(&self) -> &[PreparedSession] {
        &self.grants
    }
    pub fn claims(&self) -> &SessionClaims {
        &self.claims
    }
}
