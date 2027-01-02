# Observability onboarding

Defaults, limits and console screens:
<https://temps.sh/docs/add-observability.md>,
<https://temps.sh/docs/opentelemetry.md>,
<https://temps.sh/docs/error-tracking.md>.

Use this workflow after the capability detector reports one or more missing
pillars, or when the user explicitly asks to add Temps observability.

## 1. Establish scope

Summarize what is already configured and offer only what is missing:

- Product analytics: page views, product events, Web Vitals, optional replay.
- Error tracking: uncaught and handled exceptions with releases/source maps.
- OpenTelemetry: server traces, metrics, and structured correlated logs.

Ask whether to add all recommended capabilities, selected capabilities, or
continue without changes. Explain that instrumentation changes dependencies and
source files but Temps supplies destinations to applications deployed through
Temps.

Decide first whether Temps deploys the app. If it does, the destinations and
credentials are injected into its container at runtime (`SENTRY_DSN`, the
`OTEL_EXPORTER_OTLP_*` variables, and same-origin `/api/_temps` for
analytics), and the work is only to add and initialize the SDKs. Do not create
DSNs, analytics ingest keys or API keys, and do not push them as environment
variables. Injected variables are not listed by `environments vars list`, so
their absence there proves nothing. `projects get-ingest-setup` and the
console's "Not hosted on Temps" setup are for apps hosted elsewhere. One
exception: a project that is itself a Temps console or API (its
`serves_own_temps_api` setting is on) receives `/api/_temps/*` and
`/api/otel/*` itself, so browser analytics reaches Temps only if the app
handles those paths.

## 2. Apply shared hygiene

Read [../references/observability/hygiene.md](../references/observability/hygiene.md).
Keep server credentials out of browser bundles, redact sensitive attributes,
bound attribute cardinality, exclude health traffic, batch exports, and flush
telemetry during graceful shutdown.

## 3. Load one framework guide

| Evidence | Guide |
|---|---|
| Next.js, React, Vite, Remix, Node | [javascript-typescript.md](javascript-typescript.md) |
| `pyproject.toml`, `requirements.txt`, Django, Flask, FastAPI | [python.md](python.md) |
| `Cargo.toml` | [rust.md](rust.md) |
| Go, Vue, Svelte, Angular, Ruby, Java, PHP, .NET, Flutter | [framework-routing.md](framework-routing.md) |

Do not combine snippets from multiple framework guides unless the repository is
actually a polyglot service.

## 4. Verify real delivery

1. Run the project's existing build/typecheck/tests.
2. Start or deploy the application using its normal workflow.
3. Send a synthetic analytics event named `temps_skill_verification` when
   analytics was added.
4. Capture a handled exception whose message begins
   `temps-skill-verification` when error tracking was added.
5. Exercise a normal request and locate its trace when tracing was added.
   Spans are batched; allow a few seconds before querying.
6. Query the Temps UI or read-only CLI command for the target project.
7. Remove temporary verification triggers from application code while keeping
   the resulting test evidence in the report.

Each pillar that was added needs its own evidence; a working analytics event
says nothing about errors or traces. Report any pillar you could not verify as
unverified, not as configured.

If delivery fails, diagnose SDK initialization, endpoint/protocol, target
project, credential type, rate limits, quota, and proxy routing in that order.
For traces that never arrive, check first that no other library (Sentry's
JavaScript SDKs from v8 on) installed the tracer provider; see
[tracing.md](../references/observability/tracing.md#nodejs-and-nextjs-serverapi-routes).
Never test delivery by rebuilding an OTLP request from the injected headers by
hand; see
[the header list gotcha](../references/observability/tracing.md#the-headers-variable-is-a-list).
