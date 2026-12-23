// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

pub mod anthropic_messages;
pub mod coding_agents;
pub mod gateway;
pub mod limits;
pub mod model_catalog;
pub mod native;
pub mod pricing;
pub mod project_usage;
mod provider_audit;
pub mod provider_status;
pub mod providers;
pub(crate) mod sse_usage;
pub mod structured_output;
pub mod types;
pub mod usage;

pub use anthropic_messages::configure_anthropic_routes;
pub use coding_agents::configure_coding_agent_routes;
pub use gateway::configure_gateway_routes;
pub use limits::configure_limits_routes;
pub use model_catalog::configure_model_catalog_routes;
pub use native::configure_native_routes;
pub use pricing::configure_pricing_routes;
pub use project_usage::configure_project_usage_routes;
pub use provider_status::configure_provider_status_routes;
pub use providers::configure_admin_routes;
pub use structured_output::configure_structured_output_routes;
pub use types::{create_ai_gateway_app_state, AiGatewayAppState};
pub use usage::configure_usage_routes;
