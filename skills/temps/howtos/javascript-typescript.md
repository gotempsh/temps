# JavaScript and TypeScript observability

Use the repository's package manager and preserve its lockfile. Explain and get
approval before installing dependencies.

## First: does Temps deploy this app?

Temps gives every app it deploys the destinations and credentials at runtime,
inside the container. For such an app there is **nothing to create**: no DSN,
no analytics ingest key, no API key, and no environment variable to push.

| Pillar | What a Temps-deployed app already has |
|---|---|
| Analytics | The proxy answers `/api/_temps/*` on the app's own domain; the SDK's default `basePath` reaches it with no key |
| Error tracking | `SENTRY_DSN`, `SENTRY_TUNNEL`, and the framework's public DSN variable (`NEXT_PUBLIC_SENTRY_DSN` for Next.js) |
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
- Use the documented public-prefixed DSN variable for browser frameworks.
- For browser SDKs, use the injected same-origin Temps tunnel when available.
- Do not enable Sentry replay or performance uploads merely because the SDK
  offers them; use Temps analytics/replay and OpenTelemetry tracing instead.
- When the app also exports traces, pass `skipOpenTelemetrySetup: true` to
  `Sentry.init()`. Sentry's JavaScript SDKs from v8 on otherwise install their
  own OpenTelemetry provider and no span reaches Temps; see the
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

If the app uses Sentry, initialize it with `skipOpenTelemetrySetup: true`
(see Error tracking above) or this recipe exports nothing.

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
  BatchSpanProcessor,
  type ReadableSpan,
  type SpanProcessor,
} from '@opentelemetry/sdk-trace-base'

const HEALTH_PATH = '/healthz' // must match .temps.yaml health.path

// Drops the health check's server span, which Next.js creates for every
// probe. Attributes are complete when a span ends, so filter there.
class SkipHealth implements SpanProcessor {
  constructor(private readonly next: SpanProcessor) {}
  onStart(...args: Parameters<SpanProcessor['onStart']>) {
    this.next.onStart(...args)
  }
  onEnd(span: ReadableSpan) {
    const target = span.attributes['http.target'] ?? span.attributes['url.path']
    const path = typeof target === 'string' ? target.split('?')[0] : undefined
    if (path !== HEALTH_PATH) this.next.onEnd(span)
  }
  forceFlush() {
    return this.next.forceFlush()
  }
  shutdown() {
    return this.next.shutdown()
  }
}

// Empty outside Temps (local dev, tests): start nothing.
if (process.env.OTEL_EXPORTER_OTLP_ENDPOINT) {
  const sdk = new NodeSDK({
    spanProcessors: [new SkipHealth(new BatchSpanProcessor(new OTLPTraceExporter()))],
  })
  sdk.start()
  process.once('SIGTERM', () => {
    void sdk.shutdown()
  })
}
```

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
