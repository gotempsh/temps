// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! External plugin types shared between the platform and the plugin SDK.
//!
//! External plugins are standalone binaries that Temps discovers, spawns, and
//! communicates with over Unix domain sockets. This crate contains the shared
//! types used by both the plugin SDK (`temps-plugin-sdk`) and the
//! plugin management crate (`temps-external-plugins`).
//!
//! The actual lifecycle management, proxying, and API handlers live in the
//! `temps-external-plugins` crate, as does the actor token: a plugin only ever
//! echoes one back as the opaque [`channel::ActorToken`].

pub mod channel;
pub mod headers;
pub mod manifest;
pub mod watch;
#[cfg(test)]
mod wire_format_tests;

pub use channel::{
    ActorToken, ApiCall, ApiCallResult, CallOutcome, ChannelError, ChannelErrorCode, ChannelEvent,
    ChannelMessage, ChannelRequest, ChannelResponse, DenialReason, DeploymentInfo, EnvironmentInfo,
    HttpMethod, JsonBody, JsonBodyError, PlatformCall, PlatformCallRequest, PlatformCallResponse,
    ProjectInfo, ProtocolMismatch, VerifiedPluginApiCaller, PLUGIN_CHANNEL_PATH,
};
pub use manifest::{
    ApiPermissionRequest, HandshakeMessage, NavEntry, NavSection, PluginCapability, PluginEvent,
    PluginHello, PluginLaunchConfig, PluginManifest, PluginManifestBuilder, PluginReady,
    PluginServiceHello, UiManifest, UiRoute, EXTERNAL_PLUGIN_PROTOCOL_VERSION, PLUGIN_EVENTS_PATH,
    PLUGIN_HELLO_PATH, PLUGIN_SECRET_ENV,
};
