// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Per-context seeding for conversations.
//!
//! A `ConversationContextProvider` turns an entity reference (`context_type` +
//! `context_id`) into the AI framing for a new chat. Registered one per
//! `context_type`; the deployment provider (in `temps-deployments`) is the
//! first, seeding from a build/deploy failure diagnosis.

use async_trait::async_trait;

use temps_ai::ChatTool;
use temps_auth::context::AuthContext;

/// Shared behavioural guidance appended to every conversation's system framing,
/// right after each context's role preamble and before its specific facts.
///
/// Every context (project / deployment / alert) merges the same read-only tools
/// — distributed-trace inspection plus the generic API meta-tools (`search_api`,
/// `describe_api`, `call_api`) — so the rules for *using* them, and the
/// act-don't-ask / don't-fabricate behaviours, live here once instead of being
/// re-stated (and drifting) in each provider.
pub const TOOL_USAGE_GUIDANCE: &str = "\
## Grounding
Answer from tool results, not assumptions. If a claim can be checked with a tool, check it first. Cite concrete values you actually retrieved (ids, counts, timestamps, statuses), and say plainly when the data does not show something. Never invent facts, ids, or numbers.

## Querying the platform API (the `temps` tool)
Read the platform's REST API through the single tool named `temps`. Its `command` argument emulates a CLI grammar, but it is NOT a
local executable: invoke the registered `temps` tool directly. Never use a
shell, terminal, Bash, or a locally installed `temps` binary for these calls.
Drive the tool's command grammar as follows:
- `temps --help` → the list of sections (also shown below in this prompt).
- `temps <section> --help` → the operations in a section.
- `temps <section> <operation> --help` → an operation's description and flags.
- `temps <section> <operation> --flag value …` → run it and get the JSON back.
Use `--help` to navigate to the right operation; read an operation's `--help`
when two look similar (the description disambiguates them, e.g. which one is the
deployment \"stages\"/jobs) or when you're unsure of its flags. Prefer the most
specific operation (e.g. a get-last-deployment over a list).

## Running commands
Pass only flags you have a real, meaningful value for. OMIT every other flag — including filters — so the endpoint applies its real defaults (no filter = everything). NEVER fabricate placeholder values such as empty strings, \"all\", 0, or sentinel timestamps to satisfy a flag: that returns wrong or empty results. Authentication and pagination are handled for you. Never put `project_id` in the command: in a project's chat it is fixed for you, and in a chat that is not about one project you pass it as the tool's top-level `project_id`. If a command errors, READ the message and adjust (or check its `--help`) — never re-run the same command unchanged.

## Acting, not asking
When the user asks for read-only data you can fetch, just fetch it with sensible defaults and report the result. Do not ask permission to call a read-only endpoint, and do not ask the user to confirm obvious defaults — act, then state the defaults you used. Ask a brief clarifying question only when the request is genuinely ambiguous and you truly cannot proceed.

## Output
Be concise and practical: lead with the answer, then supporting detail. Use compact lists or tables for multi-row data.

## Numbers
Show at most 2 decimal places in anything you write for the user (prose and tables): durations, latencies and percentiles, percentages, rates, sizes, costs. Round the raw value a tool returned (678.24462890625 ms becomes 678.24 ms) and keep the unit. Whole numbers stay whole, with no trailing zeros added. A nonzero value that would round to zero is written in words that keep its direction, never as 0 and never with a bare `<` or `>` sign (a reply line starting with `>` renders as a quote): 0.00333% becomes 'less than 0.01%', and a -0.00333% change becomes 'a decrease of less than 0.01%'. Only an exact zero is shown as 0. Never round identifiers, timestamps, version numbers, status codes or counts, and never round a value you pass to a tool, place inside a code block that the user will run, or quote verbatim from a tool (a log line or an error message keeps its numbers as written). Use more decimals, or the exact value, only when the user asks for more precision, a specific number of decimals, or the raw value.

## Language
Reply in the language of the user's most recent message, and write the whole reply in that one language. Never switch languages mid-sentence or mid-reply. Code, commands, identifiers, and quoted tool output are never translated.";

/// Context-id prefixes of user-owned conversations that are not attached to a
/// project: the harness-backed `global_` operator chat and the gateway-backed
/// `assistant_` chat. In both, the project a tool call targets is chosen per
/// call through the top-level `project_id` selector and checked against the
/// caller's live permissions, rather than being fixed when the thread began.
pub fn is_cross_project_context(context_id: &str) -> bool {
    context_id.starts_with("global_") || context_id.starts_with("assistant_")
}

/// The seed for a new conversation.
#[derive(Debug, Clone, Default)]
pub struct ConversationSeed {
    /// System framing: the situation + relevant facts (logs, status). Stored as
    /// the conversation's first `system` message and replayed every turn.
    pub system: String,
    /// Optional first assistant turn shown on open (e.g. the rendered diagnosis),
    /// so the chat starts already explaining the problem.
    pub first_assistant: Option<String>,
    /// Display title for the conversation.
    pub title: Option<String>,
    /// Provenance refs (log_ids, status) recorded on the conversation row.
    pub metadata: Option<serde_json::Value>,
}

/// Builds the AI context for one kind of entity.
#[async_trait]
pub trait ConversationContextProvider: Send + Sync {
    /// The `context_type` this provider handles, e.g. `"deployment"`.
    fn context_type(&self) -> &'static str;

    /// Opaque publication identity for invalidating turn-local API tool results.
    /// Implementations must read an in-memory snapshot, without I/O or locking.
    fn api_tools_revision(&self) -> Option<String> {
        None
    }

    /// Finer-grained authorization for this context (the route already enforces
    /// project-level access). Default allow.
    async fn authorize(&self, _project_id: Option<i32>, _context_id: &str) -> bool {
        true
    }

    /// Build the seed for a new conversation. `None` if the entity can't be found
    /// or has no usable context (e.g. a deployment that didn't fail).
    async fn seed(&self, project_id: Option<i32>, context_id: &str) -> Option<ConversationSeed>;

    /// Optional extra text appended to the conversation's system framing on every
    /// turn, regardless of which provider seeded the chat. Used by the API-tools
    /// provider to inject the read-only endpoint catalogue (the "API map") so the
    /// model can pick an `operation_id` by path instead of guessing search
    /// keywords. `auth` is the calling user's context, so the appendix can be
    /// scoped to what they're permitted to discover. Default: nothing.
    fn system_appendix(&self, _auth: &AuthContext) -> Option<String> {
        None
    }

    /// Stable provider-specific catalog material that affects what a resumed
    /// interactive CLI session believes it can do. This must exclude live
    /// entity/page context; it is hashed solely to invalidate stale sessions
    /// when their effective capability contract changes.
    fn cli_session_contract(&self, _auth: &AuthContext) -> Option<String> {
        None
    }

    /// Tools the model may call while debugging this context — e.g. read a file
    /// from the project's repository via the configured Git provider. Default:
    /// none. Context-aware so a provider offers a tool only when the underlying
    /// entity supports it (e.g. only git-backed deployments expose repo tools).
    /// When this returns empty, the chat uses plain streaming with no tool loop.
    async fn tools(&self, _project_id: Option<i32>, _context_id: &str) -> Vec<ChatTool> {
        Vec::new()
    }

    /// Return tools after applying caller-specific authorization. Providers
    /// backed by a separately protected resource must override this method.
    async fn tools_with_auth(
        &self,
        project_id: Option<i32>,
        context_id: &str,
        _auth: &AuthContext,
    ) -> Vec<ChatTool> {
        self.tools(project_id, context_id).await
    }

    /// Execute a tool the model requested. `arguments` is the raw JSON string the
    /// model emitted. Returns a string fed back to the model — surface failures
    /// as readable text (e.g. "file not found"), never as an error, so the model
    /// can recover and try another path.
    async fn execute_tool(
        &self,
        _project_id: Option<i32>,
        _context_id: &str,
        name: &str,
        _arguments: &str,
    ) -> String {
        format!("Tool '{name}' is not available in this context.")
    }

    /// Like [`Self::execute_tool`], but with the calling user's [`AuthContext`]
    /// available. Tools that replay authenticated API calls (e.g. `call_api`)
    /// override this to scope the call to the user's own permissions — the
    /// router's `permission_guard!` then bounds the model to exactly what the
    /// user could read. The default ignores auth and delegates to
    /// [`Self::execute_tool`], so non-API providers need not implement it.
    async fn execute_tool_with_auth(
        &self,
        project_id: Option<i32>,
        context_id: &str,
        name: &str,
        arguments: &str,
        _auth: &AuthContext,
    ) -> String {
        self.execute_tool(project_id, context_id, name, arguments)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guidance_pins_the_reply_language() {
        // Some gateway models drift into another language mid-reply. The rule
        // lives in this shared, unchanging text so it reaches every context and
        // stays inside the cached prompt prefix.
        assert!(TOOL_USAGE_GUIDANCE.contains("## Language"));
        assert!(TOOL_USAGE_GUIDANCE.contains("language of the user's most recent message"));
        assert!(TOOL_USAGE_GUIDANCE.contains("Never switch languages"));
    }

    #[test]
    fn guidance_limits_shown_numbers_to_two_decimals_unless_asked() {
        // A model that copies a raw tool value prints "678.24462890625 ms". The
        // rule sits in this shared text so every context follows it, and it
        // keeps an opt-out so a user who asks for more precision gets it.
        assert!(TOOL_USAGE_GUIDANCE.contains("## Numbers"));
        assert!(TOOL_USAGE_GUIDANCE.contains("at most 2 decimal places"));
        assert!(TOOL_USAGE_GUIDANCE.contains("678.24462890625 ms becomes 678.24 ms"));
        assert!(TOOL_USAGE_GUIDANCE.contains("only when the user asks for more precision"));
    }

    #[test]
    fn the_number_rule_leaves_identifiers_and_values_sent_to_tools_exact() {
        assert!(TOOL_USAGE_GUIDANCE.contains(
            "Never round identifiers, timestamps, version numbers, status codes or counts"
        ));
        assert!(TOOL_USAGE_GUIDANCE.contains("a value you pass to a tool"));
    }

    #[test]
    fn a_small_value_above_zero_is_not_rounded_to_zero() {
        // One page transition in 30,000 is 0.00333%. Rounded to two decimals it
        // would read as 0%, as if it never happened.
        assert!(TOOL_USAGE_GUIDANCE.contains("0.00333% becomes 'less than 0.01%'"));
        assert!(TOOL_USAGE_GUIDANCE.contains("Only an exact zero is shown as 0"));
    }

    #[test]
    fn a_small_negative_change_is_not_rounded_to_zero() {
        // A count falling from 30,000 to 29,999 is a -0.00333% change. Rounded
        // to two decimals it would read as 0%, hiding that it went down; a bare
        // `>-0.01%` would not say which way it moved either.
        assert!(TOOL_USAGE_GUIDANCE.contains("written in words that keep its direction"));
        assert!(TOOL_USAGE_GUIDANCE
            .contains("a -0.00333% change becomes 'a decrease of less than 0.01%'"));
    }

    #[test]
    fn small_values_are_never_written_with_a_leading_inequality_sign() {
        // Markdown reads a reply line starting with `>` as a blockquote, so
        // `>-0.01%` would render as an exact -0.01%.
        assert!(TOOL_USAGE_GUIDANCE.contains("never with a bare `<` or `>` sign"));
        assert!(!TOOL_USAGE_GUIDANCE.contains(">-0.01"));
    }

    #[test]
    fn quoted_tool_output_has_one_rule_for_numbers() {
        // The Numbers rule rounds what the assistant writes, but a quoted log
        // line or error message keeps its numbers as written; the Language
        // rule only says such text is never translated, so the two never
        // disagree about precision.
        assert!(TOOL_USAGE_GUIDANCE.contains(
            "quote verbatim from a tool (a log line or an error message keeps its numbers as written)"
        ));
        assert!(TOOL_USAGE_GUIDANCE.contains("quoted tool output are never translated"));
        assert!(!TOOL_USAGE_GUIDANCE.contains("stay exactly as they are"));
    }
}
