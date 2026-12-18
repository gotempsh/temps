// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

// Read TEMPS_API_KEY without depending on @types/node. The openapi-ts
// CLI runs in node/bun, so `globalThis.process` is always available here;
// the cast just keeps the editor's TS service happy.
const env =
  (globalThis as { process?: { env: Record<string, string | undefined> } })
    .process?.env ?? {}

export default {
  client: '@hey-api/client-fetch',
  // input: 'https://app.localup.dev/api-docs/openapi.json',
  input: {
    path:
      env.TEMPS_OPENAPI_URL ??
      'http://localhost:8080/api/api-docs/openapi.json',
    fetch: {
      headers:
        env.TEMPS_API_KEY || env.TEMPS_API_COOKIE
          ? {
              ...(env.TEMPS_API_KEY
                ? { Authorization: `Bearer ${env.TEMPS_API_KEY}` }
                : {}),
              ...(env.TEMPS_API_COOKIE ? { Cookie: env.TEMPS_API_COOKIE } : {}),
            }
          : undefined,
    },
  },
  output: 'src/api/client',
  parser: {
    filters: {
      // Excluding the SSE operations below shouldn't cascade into dropping
      // unrelated schemas that become "orphaned" only because openapi-ts
      // recomputes the whole referenced-schema graph after the exclusion.
      orphans: true,
      operations: {
        // Server-Sent Events endpoints: the @tanstack/react-query plugin
        // generates a `const { data } = await ...` mutation wrapper for
        // every operation uniformly, but `client.sse.post()` returns a
        // ServerSentEventsResult (stream), which has no `.data` field —
        // that mismatch fails `tsc`. Neither endpoint has a frontend
        // consumer yet; exclude until real SSE consumption is built and
        // this can be revisited.
        exclude: [
          // Each installed plugin owns /x/<name>. Only the host management
          // routes are part of the console's portable SDK.
          '/^[A-Z]+ /x/(?!plugins(?:/|$))/',
          // The OpenAI-compatible operation has mixed JSON/SSE media. Use the
          // explicit /responses/json and /responses/stream generated bindings.
          'POST /ai/v1/responses',
          // Anthropic's Messages API answers JSON or SSE by `stream`; it is
          // for Anthropic SDKs and Claude Code, not the console.
          'POST /ai/v1/messages',
          'POST /projects/{project_id}/ai/structured-output/stream',
          'POST /settings/sandbox-rebuild',
        ],
      },
    },
  },
  plugins: ['@tanstack/react-query'],
}
