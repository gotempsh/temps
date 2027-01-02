# JavaScript and TypeScript observability

Defaults, limits and console screens: <https://temps.sh/docs/deploy-nextjs.md>,
<https://temps.sh/docs/deploy-nodejs.md>,
<https://temps.sh/docs/react-analytics-sdk.md>.

Use the repository's package manager and preserve its lockfile. Explain and get
approval before installing dependencies.

## First: does Temps deploy this app?

Temps gives every app it deploys the destinations and credentials at runtime,
inside the container. For such an app there is **nothing to create**: no DSN,
no analytics ingest key, no API key, and no environment variable to push.

| Pillar | What a Temps-deployed app already has |
|---|---|
| Analytics | The proxy answers `/api/_temps/*` on the app's own domain; the SDK's default `basePath` reaches it with no key |
| Error tracking | `SENTRY_DSN`, `SENTRY_TUNNEL`, and a public DSN variable for the browser, chosen by the project's **preset**, not by the framework in the code (`NEXT_PUBLIC_SENTRY_DSN` for the `nextjs` preset, `VITE_SENTRY_DSN` for `vite`, `react` and `vue`, `PUBLIC_SENTRY_DSN` for `sveltekit` and `astro`) |
| OpenTelemetry | `OTEL_EXPORTER_OTLP_ENDPOINT`, `OTEL_EXPORTER_OTLP_PROTOCOL`, `OTEL_EXPORTER_OTLP_HEADERS`, `OTEL_SERVICE_NAME`, `OTEL_SERVICE_VERSION` |

These are injected when the container starts, so they do **not** appear in
`environments vars list`, which lists only variables someone set by hand. Their
absence there does not mean tracing or error tracking is off.

Do not run `analytics keys create`, `dsn get-or-create`, `apikeys create`, or
`env:push` for these, and do not follow `projects get-ingest-setup` for a
Temps-deployed app: it describes the setup for apps **hosted somewhere else**
(the console's "Not hosted on Temps" path), which do need those credentials.
Gate SDK initialization on the variable being present, so the app still runs
locally where it is empty.

## Analytics

For React, Next.js, Remix, Vite, or CRA, read
[../references/observability/react-analytics.md](../references/observability/react-analytics.md)
and use the reviewed `@temps-sdk/react-analytics` integration. Important
constraints:

- Apps deployed on Temps use the default same-origin `/api/_temps` base path
  and no ingest key.
- `ignoreLocalhost` defaults to `true`; explicitly disable it only during local
  verification.
- In Next.js App Router, import `TempsAnalyticsProvider` directly into the root
  layout; the package already carries its client boundary.
- Session recording is opt-in and requires consent, masking, exclusions, and a
  sampling decision.

For vanilla browser applications, read
[../references/observability/analytics.md](../references/observability/analytics.md)
and use `@temps-sdk/analytics-browser`.

## Error tracking

Temps accepts the Sentry protocol. Read the sibling
[`add-error-tracking` skill](../../add-error-tracking/SKILL.md) and use the
official Sentry SDK for the detected framework with a Temps DSN.

- Read the server DSN from `SENTRY_DSN`. On Temps it is injected per
  environment; do not create or push one yourself.
- Use the public DSN variable for browser code. Temps sets it only when the
  project's preset matches the framework (a Next.js app deployed with the
  `dockerfile` preset gets no `NEXT_PUBLIC_SENTRY_DSN`). Then read the DSN
  value in the console, under the project's error tracking setup, and set
  it as a project variable under the framework's public name; it is public by
  design.
- For browser SDKs, use the injected same-origin Temps tunnel when available.
- Do not enable Sentry replay or performance uploads merely because the SDK
  offers them; use Temps analytics/replay and OpenTelemetry tracing instead.
- When the app also exports traces, tell Sentry to leave the tracer provider
  to the app: `enableOpenTelemetrySetup: false` on Sentry 11,
  `skipOpenTelemetrySetup: true` on 8 to 10 (check the installed version).
  Sentry's JavaScript SDKs from v8 on otherwise install their own
  OpenTelemetry provider and no span reaches Temps; see the
  [Sentry gotcha](../references/observability/tracing.md#nodejs-and-nextjs-serverapi-routes).

## Server OpenTelemetry

Read [../references/observability/tracing.md](../references/observability/tracing.md).
Configure the official OpenTelemetry Node SDK before application imports, with
the protobuf OTLP exporter: Temps accepts OTLP/HTTP protobuf only. The exporter
reads the injected `OTEL_*` variables itself; pass it no endpoint or headers.

Never expose `OTEL_EXPORTER_OTLP_HEADERS` through `NEXT_PUBLIC_`, `VITE_`,
`PUBLIC_`, or `REACT_APP_` variables. Browser OTLP must go through a trusted
backend or collector.

### Next.js

Next.js creates spans for every request, route and fetch once a tracer
provider is registered. Register it from `instrumentation.ts` in the project
root (or `src/`), on the Node.js runtime only, and keep the SDK in its own
file so the Edge bundle never imports it.

If the app uses Sentry, initialize it first and tell it to leave the tracer
provider to the app (see Error tracking above), or this recipe exports nothing.

Add the dependencies through the reviewed dependency workflow, with exact
versions and lifecycle scripts disabled. Replace every `<reviewed-version>`
before running it:

```bash
npm install --ignore-scripts --save-exact \
  @opentelemetry/sdk-node@<reviewed-version> \
  @opentelemetry/exporter-trace-otlp-proto@<reviewed-version> \
  @opentelemetry/sdk-trace-base@<reviewed-version>
```

```ts
// instrumentation.ts
export async function register() {
  if (process.env.NEXT_RUNTIME === 'nodejs') {
    await import('./instrumentation.node')
  }
}
```

```ts
// instrumentation.node.ts
import { NodeSDK } from '@opentelemetry/sdk-node'
import { OTLPTraceExporter } from '@opentelemetry/exporter-trace-otlp-proto'
import {
  ParentBasedSampler,
  SamplingDecision,
  type Sampler,
} from '@opentelemetry/sdk-trace-base'

const HEALTH_PATH = '/healthz' // must match .temps.yaml health.path

// Decides once, when a request's root span starts: Next.js passes
// `http.target` there. Children follow their parent through
// ParentBasedSampler, so a health probe leaves no spans at all.
const skipHealth: Sampler = {
  shouldSample(_context, _traceId, _spanName, _spanKind, attributes) {
    const target = attributes['http.target'] ?? attributes['url.path']
    const path = typeof target === 'string' ? target.split('?')[0] : undefined
    return {
      decision:
        path === HEALTH_PATH
          ? SamplingDecision.NOT_RECORD
          : SamplingDecision.RECORD_AND_SAMPLED,
    }
  },
  toString: () => 'SkipHealth',
}

// Empty outside Temps (local dev, tests): start nothing.
if (process.env.OTEL_EXPORTER_OTLP_ENDPOINT) {
  const sdk = new NodeSDK({
    traceExporter: new OTLPTraceExporter(),
    sampler: new ParentBasedSampler({ root: skipHealth }),
  })
  sdk.start()
  process.once('SIGTERM', () => {
    void sdk.shutdown()
  })
}
```

An explicit `sampler` replaces `OTEL_TRACES_SAMPLER`. To sample a share of
traffic, delegate the non-health branch to a `TraceIdRatioBasedSampler` (same
package) instead of always recording. Confirm the filter behaviourally: call the health route a
few times and find no trace for it, then call a normal route and find its
trace.

On Sentry 8 to 10, also pass `contextManager: new Sentry.SentryContextManager()`
to `NodeSDK`, with `Sentry.init()` run first, so Sentry keeps each request's
scope separate (see the
[Sentry gotcha](../references/observability/tracing.md#nodejs-and-nextjs-serverapi-routes)).

`NodeSDK` writes exporter failures to the container log when
`OTEL_LOG_LEVEL=debug` is set. Set it as a project variable only while
diagnosing, read the result with `runtime-logs`, and remove it afterwards:
debug output is verbose.

## Verification

- Run the repository's existing typecheck/build command.
- Inspect browser Network requests for `/api/_temps/event`.
- Capture one handled synthetic exception and find it in the project's errors.
- Exercise one server request and locate its trace with
  `traces query-summaries --project-id <id>`. Spans are batched, so allow a few
  seconds.
- Search built client assets for `dt_`, `tk_`, `TEMPS_API_TOKEN`, and OTLP
  authorization headers before reporting success.

When you can inspect the running container (for example on a server the
person administers), check injected variables by **name** only:
`printenv | cut -d= -f1 | grep '^OTEL_'`. Never print a
value, even a prefix: `OTEL_EXPORTER_OTLP_HEADERS` and `TEMPS_API_TOKEN` hold a
live deployment token. Do not rebuild an OTLP request by hand from
`OTEL_EXPORTER_OTLP_HEADERS` to test it: see
[the header list gotcha](../references/observability/tracing.md#the-headers-variable-is-a-list).
