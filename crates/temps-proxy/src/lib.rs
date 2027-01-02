// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Temps Proxy - Pingora-based reverse proxy with advanced features
//!
//! This crate provides a high-performance reverse proxy built on Pingora
//! with features like:
//! - Dynamic certificate management
//! - Visitor and session tracking
//! - Load balancing
//! - Static file serving
//! - Request/response filtering

pub mod ai_agent_detector;
pub mod branded_404;
pub mod bunny_ips;
mod client_ip;
pub mod cloudflare_ips;
pub mod config;
mod connection_limiter;
pub mod console_unavailable;
pub mod crawler_detector;
pub mod edge_rules;
pub mod fatal_service;
pub mod handler;
pub mod ingress;
pub mod ip_access;
pub mod metrics;
pub mod on_demand;
pub mod on_demand_cert;
mod password_check;
pub mod plugin;
pub mod preview_auth;
pub mod proxy;
pub mod rate_limiter;
pub mod redaction;
pub mod server;
pub mod service;
pub mod services;
pub mod shield;
mod static_file_serving;
pub mod storage;
pub mod tls_cert_loader;
pub mod tls_fingerprint;
pub mod traffic_aggregation;
pub mod traits;
pub use crawler_detector::CrawlerDetector;
pub use handler::*;
pub use temps_routes::{CachedPeerTable, RouteInfo, RouteTableListener};

#[cfg(test)]
pub mod chunked_integration_test;
#[cfg(test)]
pub mod chunked_streaming_test;
#[cfg(test)]
pub mod e2e_static_test;
#[cfg(test)]
pub mod integration_test;
#[cfg(test)]
pub mod proxy_test;
#[cfg(test)]
pub mod streaming_normal_test;
#[cfg(test)]
pub mod test_utils;
#[cfg(test)]
pub mod tests;

// Re-export main types and functions
pub use config::*;
pub use plugin::*;
pub use proxy::*;
pub use server::*;
pub use services::*;
pub use traits::*;
