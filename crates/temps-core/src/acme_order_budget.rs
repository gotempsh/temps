// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The budget an on-demand certificate attempt spends when, and only when,
//! it sends an order to the certificate authority.
//!
//! The proxy owns the cap (`OnDemandCertManager` in `temps-proxy`); the ACME
//! flow (`DomainService::provision_on_demand` in `temps-domains`) is the only
//! code that knows whether an attempt will reach the CA. This trait lets the
//! second spend the first's budget without either crate depending on the
//! other.

/// Slots for ACME orders. An attempt reserves one before its first step
/// that could lead to an order, spends it at the moment it sends the order,
/// and gives it back if it ends without sending one.
pub trait AcmeOrderBudget: Send + Sync {
    /// Reserve one slot for an order this attempt may send. `false` means the
    /// cap is reached: no order may be sent now.
    fn try_take(&self) -> bool;

    /// The order the slot was reserved for is being sent: it stays spent.
    fn spend(&self);

    /// Return a slot reserved by [`Self::try_take`] for an attempt that ended
    /// without sending an order.
    fn give_back(&self);
}
