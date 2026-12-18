<!--
SPDX-FileCopyrightText: 2024-2026 Temps Contributors
SPDX-License-Identifier: MIT OR Apache-2.0
-->

# ADR-133: Chat channels: reach the Temps assistant from Slack, GitHub and other places

**Status:** Proposed
**Date:** 2026-12-18

**Related:** [ADR-023](./023-ai-debugging-conversations.md) (AI conversations),
[ADR-039](./039-mcp-server-rebuild.md) (MCP server),
[ADR-092](./092-plugin-ai-tools.md) (plugin AI tools),
[ADR-116](./116-agents-run-on-the-ai-gateway-only.md) (agents run on the AI gateway)

## Context

People run their work from Slack and from pull requests, and more and more of it
is done by AI agents. Temps can tell them things there, but they can't answer
back:

- Slack notifications are an incoming webhook (`temps-notifications`, provider
  type `slack`, `hooks.slack.com` only). They post; nothing reads a reply.
- The GitHub App posts and edits a sticky preview comment on pull requests
  (`temps-git/src/services/pr_commenter.rs`). Its webhook handles `pull_request`,
  `installation` and `ping`, and ignores comments.

Temps already has the part that would answer. The assistant in `temps-ai-chat`
runs on the AI gateway (ADR-116), keeps conversations attached to projects and
deployments (ADR-023), uses the curated API tools, and can call tools that
plugins mark with `x-temps-ai-tool` (ADR-092). It can prepare a change but not
make it: a change waits as a pending action until a person approves it, and
then runs as that person with their current permissions
(`temps-ai-chat/src/pending_actions.rs`). Before each tool call it reloads the
caller from the source the turn started with: a session that must still be live,
or an API key that must still be valid (`service/mod.rs`).

What is missing is a way in from anywhere other than the console.

### Options

1. **A Slack bot as an external plugin that calls the AI gateway.** The plugin
   would hold its own prompt, tool list, permission checks and approval flow. It
   would be a second assistant that drifts from the first, the reason the npm MCP
   server was removed (ADR-039). A bot that can change production is the worst
   place for a weaker copy of the permission rules.
2. **Only the MCP server.** External agents (Claude, Cursor, Slack's own AI) can
   already connect to Temps through MCP (ADR-039). That serves agents that bring
   their own model and credentials. It doesn't help a team asking in a shared
   channel, where nobody's MCP client is in the room.
3. **Channels in core, in front of the existing assistant.** A channel only
   carries messages in and out. The assistant, its tools, its approvals and its
   conversation history stay where they are.

## Decision

Option 3. One assistant, many channels. Slack is the first channel, GitHub the
second. MCP stays as the way for outside agents (option 2), and plugins keep
extending what the assistant can do (ADR-092).

### D1. A channel is an adapter, not an assistant

A new crate, `temps-channels`, defines a `Channel` trait with two halves:

- **Inbound:** verify the request (signature, or the Socket Mode connection) and
  turn it into a `ChannelMessage`: channel type, tenant (Slack team, GitHub
  installation), conversation key (Slack channel + thread, GitHub repository +
  issue or pull request number), external author ID, text and attachment
  references.
- **Outbound:** render the assistant's turn events (the same broadcast the
  console's conversation WebSocket receives: text, tool progress, permission
  requests, questions, the final answer) in the channel's own form.

Each channel declares what it can do (edit a message in place, show buttons,
reply in threads, react) and the renderer falls back when it can't. A channel
never adds tools or changes the system prompt. It may add one line of formatting
guidance ("reply in Slack mrkdwn, under 3,000 characters").

### D2. A channel thread is an assistant conversation

A new table `channel_conversations` maps `(channel, tenant, conversation key)` to
an `ai_conversations` row. The first message in a Slack thread or a pull request
creates the conversation. Later messages continue it. The same conversation opens
in the console, with a note saying where it started, so someone can carry on at a
desk with the full history and tool output.

A conversation started from a pull request is attached to the project the
repository deploys, as a project conversation is today.

### D3. People link their accounts once

A new table `channel_identities` holds `(channel, tenant, external user ID) →
users.id`, with `linked_at`, `revoked_at` and who linked it. It is separate from
`users.oidc_subject`: a person can have one Temps login and several chat
accounts.

The assistant answers no one it can't put a Temps user behind. The first message
from an unlinked person gets a private reply (a Slack ephemeral message; on
GitHub, a comment with no data) containing a single-use link to the console. The
link lasts 10 minutes and is bound to that external ID. The person signs in and
confirms, and the link is made. On GitHub, linking also requires a GitHub OAuth
round trip, so the external ID is proven, not just claimed.

Users see and remove their links under their account settings; administrators see
and revoke every link. Deactivating a Temps user revokes their links.

### D4. A new kind of caller: a linked channel identity

`AuthSource` gains `ChannelIdentity { user, identity_id }`. A turn started from a
channel runs as that user. When the assistant reloads the caller before a tool
call, it checks, as it does for sessions and API keys, that the link is not
revoked, the user is active, and the user's role is current. The assistant can
never do more from Slack than the person could do in the console.

An administrator can restrict a channel further:

- **Read only:** no write tools are offered.
- **Approve in the console:** write tools prepare pending actions as today, but
  the channel shows a link to approve them in the console, not a button.
- **Approve in the channel:** the default for Slack, D5.

### D5. Approvals go to the person who asked

A pending action shows in Slack as a message with **Approve** and **Reject**
buttons. A click counts only if the clicker's Slack ID is linked to the user who
started the turn. Their permissions are checked again at the moment of the click,
as `/ai/pending-actions/{id}/confirm` does today. Anyone else who clicks gets a
private "only the person who asked can approve this".

GitHub has no buttons, and a comment can be edited after the fact. In v1, GitHub
approvals are made in the console only, through the link the bot posts.

### D6. The audience can be wider than the asker

A reply in a shared channel is read by everyone in it, not only by the person who
asked. A question that the asker may see can return data that others in the
channel may not see.

- **Direct messages** answer within the asker's own permissions.
- **Shared Slack channels** must be bound by an administrator to a set of
  projects. There the assistant answers only about those projects, even when the
  asker can see more. An unbound channel replies "this channel isn't connected to
  any project yet" with a link for administrators.
- **GitHub** conversations are bound to the projects that deploy that repository.
  On a **public** repository the channel is read only, never quotes environment
  variable values, logs or request payloads, and says where in the console to
  find details.

The binding is enforced as a project filter on the identity's permissions, the
same mechanism ADR-125 uses for plugin reads, not by asking the model to be
careful.

### D7. Transport

**Slack** uses one Slack app per Temps instance; the console shows the app
manifest to paste into Slack. **Socket Mode** is the default: Temps opens the
connection to Slack, so it works with no public URL, which suits private
instances. The Events API over HTTP, with signing-secret verification, is offered
for instances with a public console URL. Tokens are stored encrypted like other
provider credentials and never shown again. The bot answers in direct messages,
when mentioned, and to `/temps <question>`.

**GitHub** reuses the existing GitHub App. It adds the `issue_comment` and
`pull_request_review_comment` events and the matching permissions, and acts on
comments that mention `@temps` or start with `/temps`. It reacts with 👀 straight
away and replies through the installation token, using the same API client as
`pr_commenter`. Comments from bots, and the App's own comments, are ignored so
two bots can't loop. Gitea and GitLab follow the same shape once their webhook
handlers receive comments.

### D8. Notifications become conversations, when a channel is connected

The `slack` notification provider stays as it is. Once the Slack channel is
connected, an administrator can send deployment notifications through it
instead. Each deployment then gets one message that is edited as it progresses
(building, live, failed). A failure can start an assistant conversation in that
message's thread, so "why did this fail?" is one reply away. On GitHub, the
sticky preview comment links to the same kind of conversation.

### D9. Limits, usage and audit

- Turns are billed and limited through the AI gateway like console turns, and
  attributed to the linked user.
- Each channel has a per-tenant rate limit and a per-user daily turn limit, both
  set by an administrator.
- Linking, unlinking, approvals and rejections are audit events that record the
  channel and the external ID.
- Each conversation records the channel it came from.

### D10. More channels later, and plugins

The trait is the extension point. Microsoft Teams, Discord, Telegram (which
already has a notification provider) and email (`temps-email-inbound`) are
candidates, in order of demand. Each needs the same three things: verified
inbound, a renderer, and a way to prove an external ID for D3.

Plugins extend the assistant, not the channels. Any tool a plugin marks with
`x-temps-ai-tool` is available in every channel, under the same approval rules.
A plugin that only carries messages (for example a channel for a chat product
Temps doesn't support) may be considered later. Linking (D3), callers (D4) and
approvals (D5) would stay in core either way.

## Rollout

1. `temps-channels`, `channel_conversations`, `channel_identities`, the new
   `AuthSource` and account linking. Slack in direct messages and mentions,
   read only.
2. Slack approvals (D5), channel-to-project binding (D6) and deployment
   notifications as threads (D8).
3. GitHub comments (D7) on pull requests and issues, read only on public
   repositories, approvals in the console.
4. Further channels from D10, by demand.

## Consequences

- One assistant answers everywhere. A tool or a fix added to it reaches every
  channel at once, and so do plugin tools.
- The permission model doesn't fork. A channel can narrow what the assistant does
  (D4, D6) but never widen it.
- Temps keeps a long-lived Socket Mode connection per Slack app. It is one more
  thing to reconnect after restarts and network changes, and its health has to
  show in the console.
- The GitHub App needs two more webhook events and the permission to write
  comments on issues. Existing installations must accept the new permissions
  before GitHub conversations work.
- Answers in shared places depend on the bindings an administrator sets (D6).
  Until a channel is bound, it answers nothing.

## Open questions

- Whether a Slack channel binding should also limit which **environments**
  (production only, say) the assistant can change from that channel.
- Whether GitHub approvals by comment are worth supporting for private
  repositories, with a required phrase and the commenter's repository role
  checked.
- How long a channel conversation stays attached to its thread before a new
  message starts a fresh conversation (a Slack thread can be revived months
  later).
