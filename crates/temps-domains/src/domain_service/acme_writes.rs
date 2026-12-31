// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Telling a caller which ACME writes the domain service committed.

use std::sync::Arc;

use super::DomainService;

/// A change to a domain's certificate or orders that this service committed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcmeWrite {
    OrderPlaced,
    OrderRemoved,
    CertificateStored,
}

/// See [`DomainService::with_acme_write_observer`].
pub type AcmeWriteObserver = Arc<dyn Fn(AcmeWrite) + Send + Sync>;

impl DomainService {
    /// Call `observer` after each write an order or challenge operation of
    /// this service commits, also when the operation then fails. Unlike the
    /// stored state, it never shows what another process did meanwhile.
    pub fn with_acme_write_observer(mut self, observer: AcmeWriteObserver) -> Self {
        self.acme_write_observer = Some(observer);
        self
    }

    pub(super) fn acme_written(&self, write: AcmeWrite) {
        if let Some(observer) = &self.acme_write_observer {
            observer(write);
        }
    }
}
