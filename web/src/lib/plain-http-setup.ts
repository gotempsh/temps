// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Framework-agnostic ("Plain HTTP") setup snippets, built from the
 * server-resolved ingest setup (`GET /projects/{id}/ingest-setup`) so every
 * URL is the instance's real public ingress address.
 *
 * Nothing here embeds a credential: snippets read it from the environment
 * variable the setup names (`$TEMPS_ANALYTICS_KEY`, `$SENTRY_DSN`,
 * `$TEMPS_API_KEY`).
 */
import type { IngestEndpoint, IngestSignalSetup } from '@/api/client'
import type { CodeLanguage } from '@/components/ui/code-block'

export type IngestSignalName = IngestSignalSetup['signal']

/** One tab of a library example: what to install and how to start it. */
export type LibraryExample = {
  id: string
  label: string
  language: CodeLanguage
  code: string
}

export function endpointUrl(setup: IngestSignalSetup, name: string): string {
  const found = setup.endpoints.find((e: IngestEndpoint) => e.name === name)
  return (found ?? setup.endpoints[0])?.url ?? ''
}

/**
 * Minimal `/_temps/event` payloads: a page view and a custom event. A
 * cookieless project's payloads carry no visitor or session id (ADR 109 D3).
 */
export function analyticsPayloads({
  cookieless = false,
}: { cookieless?: boolean } = {}) {
  const payloads = {
    page_view: {
      event_name: 'page_view',
      request_path: '/pricing',
      request_query: '',
      event_data: {},
      page_title: 'Pricing',
      domain: 'apps.example.com',
      visitor_id: 'v_0b1c2d3e',
      session_id: 's_4f5a6b7c',
    },
    custom: {
      event_name: 'signup_clicked',
      request_path: '/pricing',
      request_query: '',
      event_data: { plan: 'pro' },
      domain: 'apps.example.com',
      visitor_id: 'v_0b1c2d3e',
      session_id: 's_4f5a6b7c',
    },
  }
  if (!cookieless) return payloads
  const withoutIds = ({
    visitor_id: _visitor,
    session_id: _session,
    ...rest
  }: (typeof payloads)['page_view'] | (typeof payloads)['custom']) => rest
  return {
    page_view: withoutIds(payloads.page_view),
    custom: withoutIds(payloads.custom),
  }
}

function shellQuote(value: string): string {
  return `'${value.replace(/'/g, `'\\''`)}'`
}

function headerFlags(setup: IngestSignalSetup): string[] {
  return setup.auth.headers.map(
    (h) => `  -H "${h.name}: ${h.value.replace(/"/g, '\\"')}"`
  )
}

/**
 * A key with allowed origins rejects a request without a matching `Origin`
 * (browsers send it; curl and servers do not), so the examples say so.
 */
const ORIGIN_NOTE =
  "# If the key lists allowed origins, add a matching one: -H 'Origin: https://apps.example.com'"

export function analyticsCurl(
  setup: IngestSignalSetup,
  { cookieless = false }: { cookieless?: boolean } = {}
): string {
  const url = endpointUrl(setup, 'event')
  return [
    ORIGIN_NOTE,
    `curl -i -X POST ${shellQuote(url)} \\`,
    ...headerFlags(setup).map((h) => `${h} \\`),
    `  -H 'Content-Type: application/json' \\`,
    `  -d ${shellQuote(JSON.stringify(analyticsPayloads({ cookieless }).page_view))}`,
    '# Expect: HTTP 204',
  ].join('\n')
}

/**
 * The device ids the persistent snippets on this page hand out: the
 * analytics snippet's visitor and session ids, and the session replay
 * example's tab id. A cookieless snippet deletes them.
 */
export const STORED_BROWSER_IDS = {
  localStorage: ['temps_vid'],
  sessionStorage: ['temps_sid', 'temps_rid'],
} as const

/**
 * How the browser snippet tells visitors apart. A persistent project keeps a
 * visitor id in `localStorage` and a session id in `sessionStorage`; a
 * cookieless one (ADR 109 D3) stores nothing on the device and sends no ids,
 * since the server counts the visitor from the request. It also deletes the
 * ids a persistent snippet stored before the project switched, as the
 * tracker does.
 */
function browserIdsBlock(cookieless: boolean): string {
  if (cookieless) {
    const removals = Object.entries(STORED_BROWSER_IDS).flatMap(
      ([store, keys]) => keys.map((key) => `${store}.removeItem('${key}');`)
    )
    return `// Cookieless project: nothing is stored on the device. The server tells
// visitors apart from the request alone, so no ids are sent. Ids an earlier
// persistent snippet stored are deleted.
try {
  ${removals.join(' ')}
} catch {
  // Storage blocked by the browser: there is nothing to delete.
}
const ids = {};`
  }
  return `const ids = (() => {
  const get = (k, store) => store.getItem(k) || (store.setItem(k, crypto.randomUUID()), store.getItem(k));
  return { visitor_id: get('temps_vid', localStorage), session_id: get('temps_sid', sessionStorage) };
})();`
}

/** Browser snippet: `fetch` for page views and events, `sendBeacon` on unload. */
export function analyticsBrowserSnippet(
  setup: IngestSignalSetup,
  { cookieless = false }: { cookieless?: boolean } = {}
): string {
  const url = endpointUrl(setup, 'event')
  const param = setup.auth.query_param ?? 'temps_key'
  return `// The analytics key (pa_…) is public by design: it can only write
// analytics for this project. Inject it at build time from
// ${setup.auth.env_var} rather than committing it.
const TEMPS_URL = ${JSON.stringify(url)};
const TEMPS_KEY = '<value of ${setup.auth.env_var}>';

${browserIdsBlock(cookieless)}

function track(event_name, event_data = {}) {
  return fetch(TEMPS_URL, {
    method: 'POST',
    keepalive: true,
    headers: { 'Content-Type': 'application/json', 'X-Temps-Analytics-Key': TEMPS_KEY },
    body: JSON.stringify({
      event_name, event_data, ...ids,
      request_path: location.pathname,
      request_query: location.search.replace(/^\\?/, ''),
      page_title: document.title,
      referrer: document.referrer || undefined,
      domain: location.hostname,
      language: navigator.language,
      screen_width: screen.width, screen_height: screen.height,
      viewport_width: innerWidth, viewport_height: innerHeight,
    }),
  });
}

track('page_view');                              // on every page load / route change
// track('signup_clicked', { plan: 'pro' });     // custom event

// Page leave: sendBeacon cannot set headers, so the key goes in ?${param}=.
// A text/plain body avoids a CORS preflight.
addEventListener('pagehide', () => {
  const body = JSON.stringify({ event_name: 'page_leave', event_data: {}, ...ids,
    request_path: location.pathname, request_query: '', domain: location.hostname });
  navigator.sendBeacon(\`\${TEMPS_URL}?${param}=\${encodeURIComponent(TEMPS_KEY)}\`,
    new Blob([body], { type: 'text/plain' }));
});`
}

/**
 * Official Sentry SDKs, each reading the DSN from the environment. Temps is
 * Sentry wire-compatible, so the SDK needs nothing but the DSN.
 */
export function sentrySdkExamples(setup: IngestSignalSetup): LibraryExample[] {
  const dsn = setup.auth.env_var
  return [
    {
      id: 'node',
      label: 'Node.js',
      language: 'javascript',
      code: `// npm install @sentry/node
const Sentry = require('@sentry/node');

Sentry.init({ dsn: process.env.${dsn} });`,
    },
    {
      id: 'browser',
      label: 'Browser',
      language: 'javascript',
      code: `// npm install @sentry/browser
import * as Sentry from '@sentry/browser';

// The DSN is public: it can only send events to this project.
Sentry.init({ dsn: '<value of ${dsn}>' });`,
    },
    {
      id: 'python',
      label: 'Python',
      language: 'python',
      code: `# pip install sentry-sdk
import os
import sentry_sdk

sentry_sdk.init(dsn=os.environ["${dsn}"])`,
    },
    {
      id: 'go',
      label: 'Go',
      language: 'go',
      code: `// go get github.com/getsentry/sentry-go
if err := sentry.Init(sentry.ClientOptions{Dsn: os.Getenv("${dsn}")}); err != nil {
\tlog.Fatalf("sentry.Init: %s", err)
}
defer sentry.Flush(2 * time.Second)`,
    },
    {
      id: 'ruby',
      label: 'Ruby',
      language: 'ruby',
      code: `# bundle add sentry-ruby
Sentry.init do |config|
  config.dsn = ENV["${dsn}"]
end`,
    },
  ]
}

/** The `/api/_temps` base the Temps browser SDK takes as `basePath`. */
function analyticsBasePath(setup: IngestSignalSetup): string {
  return endpointUrl(setup, 'init').replace(/\/session-replay\/init$/, '')
}

/**
 * Session replay with a library: the Temps React SDK, or rrweb directly for
 * any other stack. Both mask inputs; recording starts only after consent.
 */
export function sessionReplayExamples(
  setup: IngestSignalSetup
): LibraryExample[] {
  const key = `<value of ${setup.auth.env_var}>`
  const header = setup.auth.headers[0]?.name ?? 'X-Temps-Analytics-Key'
  return [
    {
      id: 'react',
      label: 'React',
      language: 'tsx',
      code: `// npm install @temps-sdk/react-analytics
import { TempsAnalyticsProvider } from '@temps-sdk/react-analytics';

<TempsAnalyticsProvider
  basePath="${analyticsBasePath(setup)}"
  ingestKey="${key}"
  enableSessionRecording
  sessionRecordingConfig={{ maskAllInputs: true }}
>
  {children}
</TempsAnalyticsProvider>`,
    },
    {
      id: 'rrweb',
      label: 'Any framework (rrweb)',
      language: 'javascript',
      code: `// npm install rrweb
import { record } from 'rrweb';

// The analytics key is public by design: it can only write to this project.
const headers = { 'Content-Type': 'application/json', '${header}': '${key}' };
const sessionId = (sessionStorage.temps_rid ||= 's_' + crypto.randomUUID().replaceAll('-', ''));
const visitorId = (localStorage.temps_vid ||= 'v_' + crypto.randomUUID().replaceAll('-', ''));

// Events are base64(zlib(JSON)); the browser's 'deflate' stream is zlib.
async function pack(events) {
  const stream = new Blob([JSON.stringify(events)]).stream().pipeThrough(new CompressionStream('deflate'));
  const bytes = new Uint8Array(await new Response(stream).arrayBuffer());
  return btoa(Array.from(bytes, (b) => String.fromCharCode(b)).join(''));
}

// Events for a session the server never registered are refused, so
// recording starts only once init succeeds. Server errors, 429 and network
// failures are retried with backoff; other 4xx answers will not change.
async function initSession() {
  const attempts = 6;
  for (let attempt = 0; attempt < attempts; attempt++) {
    try {
      const res = await fetch(${JSON.stringify(endpointUrl(setup, 'init'))}, {
        method: 'POST', headers,
        body: JSON.stringify({ sessionId, visitorId, url: location.href, userAgent: navigator.userAgent,
          language: navigator.language, viewportWidth: innerWidth, viewportHeight: innerHeight }),
      });
      if (res.ok) return true;
      if (res.status < 500 && res.status !== 429) return false;
    } catch {
      // Network error: retry.
    }
    // No wait after the last attempt: there is nothing left to retry.
    if (attempt < attempts - 1) {
      await new Promise((resolve) => setTimeout(resolve, 1000 * 2 ** attempt));
    }
  }
  return false;
}

// Call after the visitor consents, where the law requires it.
export async function startReplay() {
  if (!(await initSession())) return;
  let buffer = [];
  let pending = null; // kept, with the same batchId, until the server accepts it
  let sending = false;
  // While uploads keep failing, events pile up. Past this many, stop
  // recording: dropping events would break the replay, which needs them all.
  const MAX_QUEUED_EVENTS = 5000;
  const stop = record({
    emit: (event) => {
      buffer.push(event);
      if (buffer.length >= MAX_QUEUED_EVENTS) stop?.();
    },
    maskAllInputs: true,
  });
  setInterval(async () => {
    if (sending) return;
    if (!pending && buffer.length) {
      pending = { batchId: crypto.randomUUID(), events: buffer };
      buffer = [];
    }
    if (!pending) return;
    sending = true;
    try {
      // No keepalive: browsers cap keepalive bodies at 64 KiB, and a DOM
      // snapshot can be larger.
      const res = await fetch(${JSON.stringify(endpointUrl(setup, 'events'))}, {
        method: 'POST', headers,
        body: JSON.stringify({ sessionId, batchId: pending.batchId, events: await pack(pending.events) }),
      });
      // Retry server errors and 429 with the same batchId (the server
      // de-duplicates it); other 4xx answers will not change on retry.
      if (res.ok || (res.status < 500 && res.status !== 429)) pending = null;
    } catch {
      // Network error: keep the batch and retry on the next tick.
    } finally {
      sending = false;
    }
  }, 5000);
}`,
    },
  ]
}

/**
 * Session replay init. Session IDs are global (a second project reusing one
 * gets a cross-project rejection), so each example gets fresh IDs.
 */
export function sessionReplayCurl(
  setup: IngestSignalSetup,
  sessionId = `s_${hex(8)}`,
  visitorId = `v_${hex(8)}`
): string {
  const url = endpointUrl(setup, 'init')
  const body = JSON.stringify({
    sessionId,
    visitorId,
    url: 'https://apps.example.com/',
  })
  return [
    ORIGIN_NOTE,
    `curl -i -X POST ${shellQuote(url)} \\`,
    ...headerFlags(setup).map((h) => `${h} \\`),
    `  -H 'Content-Type: application/json' \\`,
    `  -d ${shellQuote(body)}`,
    `# Then POST {"sessionId","events","batchId"} to ${endpointUrl(setup, 'events')},`,
    '# where events is base64(zlib(JSON array of rrweb events)).',
  ].join('\n')
}

function hex(bytes: number): string {
  const out = new Uint8Array(bytes)
  crypto.getRandomValues(out)
  return Array.from(out, (b) => b.toString(16).padStart(2, '0')).join('')
}

/** A Sentry envelope holding one error event (newline-delimited JSON). */
export function sentryEnvelope(nowMs: number, eventId = hex(16)): string {
  const timestamp = nowMs / 1000
  return [
    JSON.stringify({
      event_id: eventId,
      sent_at: new Date(nowMs).toISOString(),
    }),
    JSON.stringify({ type: 'event' }),
    JSON.stringify({
      event_id: eventId,
      timestamp,
      platform: 'other',
      level: 'error',
      message: { formatted: 'Test error from the Temps setup page' },
      exception: {
        values: [
          { type: 'Error', value: 'Test error from the Temps setup page' },
        ],
      },
    }),
  ].join('\n')
}

export function errorsCurl(
  setup: IngestSignalSetup,
  nowMs = Date.now()
): string {
  const url = endpointUrl(setup, 'envelope')
  const param = setup.auth.query_param ?? 'sentry_key'
  return [
    `# The DSN looks like https://<public_key>@host/<project_id>.`,
    `SENTRY_KEY=$(printf '%s' "$${setup.auth.env_var}" | sed -E 's#^https?://([^@:]+).*#\\1#')`,
    `printf '%s' ${shellQuote(sentryEnvelope(nowMs))} | \\`,
    `curl -i -X POST "${url}?${param}=$SENTRY_KEY" \\`,
    `  -H 'Content-Type: application/x-sentry-envelope' \\`,
    `  --data-binary @-`,
    '# Expect: HTTP 200 with {"id":"…"}',
  ].join('\n')
}

// ── OTLP/HTTP protobuf ───────────────────────────────────────────────
// Temps' OTLP routes accept protobuf only, so the curl examples carry a
// minimal ExportLogsServiceRequest / ExportTraceServiceRequest, encoded here
// with the current time so the test signal shows up in recent data.

function varint(value: number | bigint): number[] {
  let v = BigInt(value)
  const out: number[] = []
  while (v > 0x7fn) {
    out.push(Number((v & 0x7fn) | 0x80n))
    v >>= 7n
  }
  out.push(Number(v))
  return out
}

const enc = new TextEncoder()
const tag = (field: number, wire: number) => varint((field << 3) | wire)
const bytesField = (field: number, data: number[] | Uint8Array) => [
  ...tag(field, 2),
  ...varint(data.length),
  ...data,
]
const stringField = (field: number, value: string) =>
  bytesField(field, enc.encode(value))
const varintField = (field: number, value: number) => [
  ...tag(field, 0),
  ...varint(value),
]
function fixed64Field(field: number, value: bigint): number[] {
  const out = [...tag(field, 1)]
  for (let i = 0n; i < 8n; i++) out.push(Number((value >> (8n * i)) & 0xffn))
  return out
}
/** `KeyValue { key = 1, value = 2: AnyValue { string_value = 1 } }`. */
const keyValue = (key: string, value: string) => [
  ...stringField(1, key),
  ...bytesField(2, stringField(1, value)),
]
/** `ResourceLogs/ResourceSpans.resource = 1: Resource { attributes = 1 }`. */
const resource = (serviceName: string) =>
  bytesField(1, bytesField(1, keyValue('service.name', serviceName)))
const scope = bytesField(1, stringField(1, 'temps-setup-check'))
const hexBytes = (value: string) =>
  Uint8Array.from(value.match(/../g) ?? [], (b) => parseInt(b, 16))

export function otlpLogsRequest(
  serviceName: string,
  nowMs: number
): Uint8Array {
  const nanos = BigInt(nowMs) * 1_000_000n
  const record = [
    ...fixed64Field(1, nanos),
    ...varintField(2, 9), // SEVERITY_NUMBER_INFO
    ...stringField(3, 'INFO'),
    ...bytesField(5, stringField(1, 'Test log from the Temps setup page')),
    ...fixed64Field(11, nanos),
  ]
  const scopeLogs = [...scope, ...bytesField(2, record)]
  return Uint8Array.from(
    bytesField(1, [...resource(serviceName), ...bytesField(2, scopeLogs)])
  )
}

export function otlpTracesRequest(
  serviceName: string,
  nowMs: number,
  traceId = hex(16),
  spanId = hex(8)
): Uint8Array {
  const end = BigInt(nowMs) * 1_000_000n
  const span = [
    ...bytesField(1, hexBytes(traceId)),
    ...bytesField(2, hexBytes(spanId)),
    ...stringField(5, 'temps setup check'),
    ...varintField(6, 2), // SPAN_KIND_SERVER
    ...fixed64Field(7, end - 25_000_000n),
    ...fixed64Field(8, end),
    ...bytesField(15, varintField(3, 1)), // STATUS_CODE_OK
  ]
  const scopeSpans = [...scope, ...bytesField(2, span)]
  return Uint8Array.from(
    bytesField(1, [...resource(serviceName), ...bytesField(2, scopeSpans)])
  )
}

function toBase64(bytes: Uint8Array): string {
  let binary = ''
  bytes.forEach((b) => (binary += String.fromCharCode(b)))
  return btoa(binary)
}

export function otlpCurl(
  setup: IngestSignalSetup,
  serviceName: string,
  nowMs = Date.now()
): string {
  const isLogs = setup.signal === 'logs'
  const url = endpointUrl(setup, isLogs ? 'otlp_logs' : 'otlp_traces')
  const body = isLogs
    ? otlpLogsRequest(serviceName, nowMs)
    : otlpTracesRequest(serviceName, nowMs)
  return [
    `# One ${isLogs ? 'log record' : 'span'} as OTLP protobuf (OTLP/JSON is not accepted).`,
    `echo '${toBase64(body)}' | base64 --decode | \\`,
    `curl -i -X POST ${shellQuote(url)} \\`,
    ...headerFlags(setup).map((h) => `${h} \\`),
    `  -H 'Content-Type: application/x-protobuf' \\`,
    `  --data-binary @-`,
    '# Expect: HTTP 200',
  ].join('\n')
}

/** `OTEL_*` variables for any OpenTelemetry SDK or the OTel Collector. */
export function otlpEnvVars(
  setup: IngestSignalSetup,
  serviceName: string
): string {
  const signalVar =
    setup.signal === 'logs'
      ? 'OTEL_EXPORTER_OTLP_LOGS_ENDPOINT'
      : 'OTEL_EXPORTER_OTLP_TRACES_ENDPOINT'
  const url = endpointUrl(
    setup,
    setup.signal === 'logs' ? 'otlp_logs' : 'otlp_traces'
  )
  // Header-list values are URL-encoded: the space after Bearer is %20.
  // SDKs and most .env loaders (Node's --env-file, dotenv) do not expand
  // `$VAR`, so the key is a placeholder to paste over, never `$TEMPS_API_KEY`.
  const envRef = `$${setup.auth.env_var}`
  const placeholder = `<value of ${setup.auth.env_var}>`
  const headers = setup.auth.headers
    .map(
      (h) =>
        `${h.name}=${h.value.replace(envRef, placeholder).replace(' ', '%20')}`
    )
    .join(',')
  return [
    `# Paste the key over ${placeholder}: $VARS are not expanded here.`,
    `${signalVar}=${url}`,
    `OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf`,
    `OTEL_EXPORTER_OTLP_HEADERS=${headers}`,
    `OTEL_SERVICE_NAME=${serviceName}`,
  ].join('\n')
}

/**
 * The `.env` block the OpenTelemetry setup shows for apps Temps does not run.
 * Uses the signal-specific endpoint: SDKs append `/v1/traces` to
 * `OTEL_EXPORTER_OTLP_ENDPOINT`, so a path-based URL there would 404.
 */
export function externalOtelEnvBlock(
  setup: IngestSignalSetup,
  serviceName: string
): string {
  return `# Auto-injected on Temps deployments.
# Set these manually when running on Vercel, Fly, AWS, bare metal, etc.
${otlpEnvVars(setup, serviceName)}`
}

/** An OTel Collector `otlphttp` exporter pointed at Temps. */
export function otelCollectorConfig(setup: IngestSignalSetup): string {
  const logs = setup.signal === 'logs'
  const url = endpointUrl(setup, logs ? 'otlp_logs' : 'otlp_traces')
  const headerLines = setup.auth.headers
    .map(
      (h) =>
        `      ${h.name}: "${h.value.replace('$TEMPS_API_KEY', '${env:TEMPS_API_KEY}')}"`
    )
    .join('\n')
  return `receivers:
  otlp:
    protocols:
      grpc: {}
      http: {}
exporters:
  otlphttp/temps:
    ${logs ? 'logs_endpoint' : 'traces_endpoint'}: ${url}
    encoding: proto
    headers:
${headerLines}
service:
  pipelines:
    ${logs ? 'logs' : 'traces'}:
      receivers: [otlp]
      exporters: [otlphttp/temps]`
}

/** The verification `curl` for a signal. */
export function verificationCurl(
  setup: IngestSignalSetup,
  serviceName: string,
  nowMs = Date.now(),
  /** The project's analytics store nothing on the device (ADR 109 D3). */
  { cookieless = false }: { cookieless?: boolean } = {}
): string {
  switch (setup.signal) {
    case 'analytics':
      return analyticsCurl(setup, { cookieless })
    case 'session_replay':
      return sessionReplayCurl(setup)
    case 'errors':
      return errorsCurl(setup, nowMs)
    case 'logs':
    case 'traces':
      return otlpCurl(setup, serviceName, nowMs)
  }
}
