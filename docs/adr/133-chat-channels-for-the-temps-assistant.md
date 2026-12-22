<!--
SPDX-FileCopyrightText: 2024-2026 Temps Contributors
SPDX-License-Identifier: MIT OR Apache-2.0
-->

# ADR-133: Chat channels for the Temps assistant, starting with Slack

**Status:** Proposed
**Date:** 2026-12-18

**Related:** [ADR-023](./023-ai-debugging-conversations.md) (AI conversations),
[ADR-039](./039-mcp-server-rebuild.md) (MCP server),
[ADR-092](./092-plugin-ai-tools.md) (plugin AI tools),
[ADR-116](./116-agents-run-on-the-ai-gateway-only.md) (agents run on the AI gateway),
[ADR-120](./120-plugin-tiers-permissions-builds-and-controls.md) D3 (write areas),
[ADR-125](./125-plugins-read-any-api-data-by-permission-and-project.md) D4 (delegated, narrowed `AuthContext`)

## Context

People run their work from chat, and more and more of it is done by AI agents.
Temps can post to Slack, but nobody can answer it there: the `slack`
notification provider in `temps-notifications` is an incoming webhook
(`hooks.slack.com` only) and reads nothing back.

Temps already has the part that would answer. The assistant in `temps-ai-chat`
runs on the AI gateway (ADR-116), keeps conversations attached to projects and
deployments (ADR-023), uses the curated API tools, and calls tools that plugins
mark with `x-temps-ai-tool` (ADR-092). It can prepare a change but not make it:
a change waits as a pending action until a person approves it, and then runs as
that person with their current permissions (`pending_actions.rs`). Before each
tool call it reloads the caller from the source the turn started with: a session
that must still be live, or an API key that must still be valid
(`service/mod.rs`).

What is missing is a way to reach that assistant from anywhere other than the
console. Slack is the first place people ask for. It will not be the last
(GitHub pull requests, Microsoft Teams, Discord, Telegram and email have all come
up), so adding the next one must be cheap and must not reopen the security
questions this ADR settles.

### Options

1. **A Slack bot as an external plugin that calls the AI gateway.** It would be
   a second assistant with its own prompt, tools, permission checks and approval
   flow, drifting from the first. That is why the npm MCP server was removed
   (ADR-039), and a bot that can change production is the worst place for a
   weaker copy of the permission rules.
2. **Only the MCP server.** Outside agents can already connect to Temps through
   MCP (ADR-039). That serves an agent that brings its own model and
   credentials. It doesn't serve a team asking in a shared channel.
3. **Channels in core, in front of the existing assistant.** A channel only
   carries messages in and out. The assistant, its tools, its approvals and its
   history stay where they are. Everything that decides *who* is asking and
   *what they may do* lives in shared code, not in each channel.

## Decision

Option 3: one assistant, many channels. This ADR builds Slack and the shared
layer every later channel reuses. Plugins keep extending what the assistant can
do (ADR-092), and MCP stays the way in for outside agents.

### D1. A channel is a small adapter; everything else is shared

A new crate, `temps-channels`, owns the shared layer: conversation mapping (D2),
account linking (D3), the channel caller (D4), policies (D5), approvals (D6),
limits and audit (D9). A channel implementation provides only what is specific
to its product:

```rust
#[async_trait]
pub trait Channel: Send + Sync {
    /// Stable identifier stored in every table below: "slack", later "github", "teams"…
    fn kind(&self) -> ChannelKind;
    /// What the renderer may use: edit in place, buttons, threads, reactions,
    /// private replies, message length.
    fn capabilities(&self) -> ChannelCapabilities;
    /// Settings shown in the console when an administrator connects it,
    /// as a JSON schema; secrets are marked and stored encrypted.
    fn settings_schema(&self) -> serde_json::Value;

    /// Start receiving (a Socket Mode connection, or nothing for webhook channels).
    async fn connect(&self, connection: &ChannelConnection, inbox: Inbox) -> Result<(), ChannelError>;
    /// Verify one inbound delivery (signature, connection) and normalize it.
    async fn receive(&self, connection: &ChannelConnection, raw: RawInbound) -> Result<Option<InboundMessage>, ChannelError>;
    /// Prove which external account is completing a link (D3).
    async fn prove_identity(&self, connection: &ChannelConnection, proof: IdentityProof) -> Result<ExternalId, ChannelError>;
    /// Show one turn's events, already filtered by the shared layer.
    async fn render(&self, connection: &ChannelConnection, target: &ReplyTarget, event: OutboundEvent) -> Result<RenderedRef, ChannelError>;
}
```

`InboundMessage` carries the connection, the place (`PlaceKey`: a Slack DM, or a
Slack channel plus thread), the external author, the text, and button or command
payloads. `OutboundEvent` is a channel-neutral form of the turn's broadcast
(the one the console's conversation WebSocket receives): text, tool progress,
approval requests, questions and the final answer. The shared layer decides what
may be shown before a channel ever sees it.

A channel never adds tools, never changes the system prompt beyond one line of
formatting guidance, and never makes a permission decision. A new channel is
therefore an adapter of a few hundred lines plus its settings screen. Every
implementation must pass a shared conformance suite in `temps-channels`: an
unlinked author gets no data, a revoked link stops the next turn, an approval
from the wrong person is refused, a policy that removes a project hides it,
nothing from a console turn is replayed to a channel turn (D2), and the same
delivery received twice runs one turn.

Adapters are registered in core in v1. A channel provided by a plugin is
deliberately left for later (D10).

### D2. A place maps to one conversation, for good

A new table `channel_conversations` maps `(connection, place key)` to one
`ai_conversations` row. The first message in a Slack thread, or in a direct
message, creates the conversation; every later message continues it. The mapping
does not expire:

- The thread already holds the history people see, so a second conversation
  behind the same thread would only confuse them.
- Long histories are compacted by the assistant as they are today.
- Nothing about access is cached in the conversation: the link (D3), the caller
  (D4) and the policy (D5) are checked again for every message, so an old thread
  never keeps old access.
- If the conversation was archived in the console, the next message starts a new
  conversation linked to the archived one.

The same conversation opens in the console, with a note saying where it started,
so someone can carry on at a desk with the full tool output.

What is added at the desk stays there. A console turn runs with the person's own
access, not the place's policy, and the assistant replays earlier messages and
summaries without a tool call that a guard could refuse. So every stored message
and tool result records whether a console or a channel turn produced it, and a
channel turn replays only what channel turns in that place produced. History is
compacted separately for the two, so a summary shown to a channel turn never
covers a console turn. When a conversation has console turns the channel can't
see, the assistant says so in the thread, without their content.

### D3. People link their accounts once

A new table `channel_identities` holds `(connection, external user ID) →
users.id`, with `linked_at`, `revoked_at` and who linked it. It is separate from
`users.oidc_subject`: one Temps login can have several chat accounts.

The assistant answers no one it can't put a Temps user behind. The first message
from an unlinked person gets a private reply (in Slack, an ephemeral message)
with a single-use link to the console. The link lasts 10 minutes and is bound to
that external ID and connection. The person signs in and confirms, and the link
is made. For channels where an external ID can be spoofed in a message, the
adapter's `prove_identity` must prove it (for GitHub that will be an OAuth round
trip); Slack's signed events already prove the sender.

Users see and remove their links in their account settings, and administrators
see and revoke every link. Deactivating a Temps user revokes their links.

### D4. A new caller: a linked identity, narrowed by policy

`AuthSource` gains `ChannelIdentity { user, identity_id, policy_id }`. A turn
started from a channel runs as that user, through an `AuthContext` narrowed by
the policy of the place it came from (D5), the same way ADR-125 D4 narrows a
plugin's delegated context:

- `has_permission` answers yes only for a permission the user holds **and** the
  policy allows;
- the project guards that handlers already call refuse a project outside the
  policy;
- a new environment guard, called where handlers load an environment or a
  deployment, refuses an environment outside the policy. ADR-125 stops at
  projects; this guard is new work, and plugins can use it later.

Before each tool call the assistant reloads the caller, as it does for sessions
and API keys: the link must not be revoked, the user must be active with their
current role, and the policy is read again. A policy change applies to the next
tool call, even mid-conversation.

### D5. Policies: what the assistant may see and do in each place

Every place a channel reaches has a policy. A connection has a default policy
(for direct messages), and an administrator binds shared channels to policies of
their own. A shared channel with no policy gets one reply: "this channel isn't
connected to Temps yet", with a link for administrators.

A policy holds:

- **Projects:** the projects it reaches, or all.
- **Environments:** all, or a list of environment names (for example only
  `preview` and `staging`); applied to reads and changes alike.
- **Data it may read:** platform permissions, the same names roles, API keys and
  plugins use (ADR-125 D1), offered in the console as groups: *deployments and
  status*, *build and runtime logs*, *errors*, *uptime and monitors*,
  *analytics*, *vulnerability scans*. Groups a policy doesn't list are not
  readable from that place.
- **What it may change:** nothing (the default), or areas as in ADR-120 D3
  (`projects`, `environments`, `deployments`), each narrowed to named actions:
  redeploy, roll back, cancel, promote, scale, restart. An action not listed is
  not offered.
- **Approvals:** in the channel (D6), in the console only, or not needed for
  reads. A change always needs an approval; a policy can't turn that off.
- **Audience:** `private` (direct messages, where only the asker reads the
  answer) or `shared`. In a shared place the effective access is the policy's,
  narrowed by the asker's, never the asker's alone: everyone in the channel reads
  the answer.

Some data is never shown in any channel, whatever the policy or the user's role:
secret and environment-variable values (names may be listed), API keys and
tokens, connection strings, user and team management, billing, and instance
settings. Deleting a project, a service, a database or a backup is never offered
from a channel. These are refused by the narrowed `AuthContext`, not by
instructions to the model.

The assistant is also told what the policy allows, so it doesn't offer what it
can't do. The model sees only the tools the policy permits. That is a courtesy;
the enforcement is the `AuthContext`.

Policies, like plugin grants (ADR-125 D2), carry a revision: a change made from a
stale screen is refused with 409.

### D6. Approvals go to the person who asked

A pending action shows as a message with **Approve** and **Reject** buttons that
say exactly what will happen ("Roll back `api` in `production` to deployment
#482"). A click counts only if the clicker's external ID is linked to the user who
started the turn, and only if that user still may, under the place's policy, at
the moment of the click, as `/ai/pending-actions/{id}/confirm` checks today.
Anyone else who clicks gets a private "only the person who asked can approve
this". Approvals expire after 15 minutes. A channel without buttons shows a link
to approve in the console.

### D7. Slack

One Slack app per Temps instance; the console generates the app manifest to
paste into Slack, with the scopes the features below need and no more.

- **Socket Mode by default.** Temps opens the connection to Slack, so it works
  with no public URL. The Events API over HTTP, verified with the signing secret,
  is offered for instances with a public console URL.
- Tokens (bot token, app-level token, signing secret) are stored encrypted like
  other provider credentials and never shown again.
- The bot answers in direct messages, when mentioned in a channel it was invited
  to, and to `/temps <question>`. It replies in a thread and edits its reply as
  the turn progresses.
- A turn takes longer than Slack's three-second deadline, so each delivery is
  acknowledged before the turn starts: over Socket Mode with a message carrying
  its `envelope_id`, over HTTP (events and slash commands) with a 200 response.
  The delivery is stored first, whole and under its event ID, so a retried one
  runs one turn, and one acknowledged just before a restart is picked up again
  instead of being lost. The stored copy is removed once its turn has started.
  A reaction then shows people that the question was seen; it acknowledges
  nothing to Slack.
- Messages from bots, including itself, are ignored.
- The connection's health (connected, last event, last error) shows in the
  console, and Temps reconnects with backoff after restarts and network changes.

### D8. Deployment notifications become threads

The `slack` notification provider stays. Once Slack is connected as a channel, an
administrator can send deployment notifications through it instead: one message
per deployment, edited as it progresses (building, live, failed). A failure
starts a conversation in that message's thread, under the policy of the channel
it was posted in, so "why did this fail?" is one reply away.

### D9. Limits, usage and audit

- Turns are billed and limited through the AI gateway like console turns, and
  attributed to the linked user.
- Each connection has a rate limit and each user a daily turn limit, set by an
  administrator.
- Linking, unlinking, policy changes, approvals and rejections are audit events
  that record the connection, the place and the external ID.
- Each conversation records the channel and place it came from.

### D10. Later channels, and plugins

The next channels reuse D2 to D9 unchanged and implement D1's trait:

- **GitHub** (pull request and issue comments, through the existing GitHub App)
  is the likely second. It needs identity proof by OAuth, and public
  repositories need a read-only, no-logs policy.
- **Microsoft Teams**, **Discord**, **Telegram** (which already has a
  notification provider) and **email** (`temps-email-inbound`) follow by demand.

Plugins extend the assistant, not the channels: a tool a plugin marks with
`x-temps-ai-tool` works in every channel, under each place's policy. A channel
implemented by a plugin, for a chat product Temps doesn't support, may come
later. If it does, the plugin would only carry messages through D1's trait;
linking, callers, policies and approvals would stay in core.

## Rollout

1. `temps-channels` with the trait, the conformance suite, `channel_conversations`,
   `channel_identities`, policies, the `ChannelIdentity` caller and the
   environment guard. Slack in direct messages, read only.
2. Slack in shared channels with bound policies, and approvals in Slack.
3. Deployment notifications as threads.
4. The next channel (D10), which is the test of D1: it should need no change to
   the shared layer.

## Consequences

- One assistant answers everywhere. A tool or a fix added to it reaches every
  channel at once, and so do plugin tools.
- The permission model doesn't fork. A channel can narrow what the assistant may
  see and do, never widen it, and the narrowing is enforced where every handler
  already checks permissions.
- The environment guard is new and has to be called from the handlers that load
  environments and deployments; until it is, a policy can't limit environments.
- Temps keeps a long-lived Socket Mode connection per Slack app, which has to be
  reconnected and monitored.
- A shared channel answers nothing until an administrator binds it to a policy.
  That is deliberate, and it is one more step at setup.

## Open questions

- Whether a policy should limit spending per place (AI usage) in addition to the
  per-user and per-connection limits.
- Whether direct-message policies should be per user (a narrower default for
  some roles) or one per connection.
