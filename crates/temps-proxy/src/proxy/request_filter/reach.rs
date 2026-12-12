// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The reachability observer's one-time challenges (#2003).
//!
//! While the control plane measures whether the internet reaches it, the
//! observer requests `/.well-known/temps-reach/<token>` on ports 80 and 443
//! of this server's address, under any host. This stage answers a pending
//! token with its nonce, once, before any hostname routing or redirect can
//! send the request elsewhere. Every other request costs one prefix check;
//! a request under the prefix while nothing is pending costs one atomic
//! load more (`temps_core::public_reach`).

use super::super::*;
use super::Flow;
use temps_core::public_reach::REACH_CHALLENGE_PREFIX;

impl LoadBalancer {
    pub(super) async fn reach_challenge_stage(
        &self,
        session: &mut PingoraSession,
        ctx: &mut ProxyContext,
    ) -> Result<Flow> {
        if !ctx.path.starts_with(REACH_CHALLENGE_PREFIX) {
            return Ok(Flow::Continue);
        }
        let Some(nonce) = self
            .reach_challenges
            .as_ref()
            .and_then(|store| store.answer(&ctx.path))
        else {
            return Ok(Flow::Continue);
        };
        let body = Bytes::from(nonce);
        let mut resp = ResponseHeader::build(200, None)?;
        resp.insert_header("Content-Type", "text/plain")?;
        resp.insert_header("Cache-Control", "no-store")?;
        resp.insert_header("X-Request-ID", &ctx.request_id)?;
        resp.insert_header("Content-Length", body.len().to_string())?;
        resp.insert_header("Connection", "close")?;
        session.write_response_header(Box::new(resp), false).await?;
        session.write_response_body(Some(body), true).await?;
        ctx.routing_status = "reach_challenge".to_string();
        info!("Answered a reachability observer challenge");
        Ok(Flow::Answered)
    }
}
