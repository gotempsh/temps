// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { defineConfig } from '@hey-api/openapi-ts'

// Generates the typed client into src/. Input is the canonical spec committed
// at apps/temps-cli/openapi.json, the only copy in the repository (regenerate
// after API changes via `bun run generate`). Mirrors the CLI's generator config
// so the output shape is identical.
export default defineConfig({
  input: '../../apps/temps-cli/openapi.json',
  output: {
    path: 'src',
    format: 'prettier',
  },
  // Left out because the default client cannot call them correctly:
  // - POST /logs/ingest takes newline-delimited JSON, which the client would
  //   quote as one JSON string. It also shares its operation ID with
  //   POST /otel/v1/logs, and would take the name `ingestLogs` from it.
  // - POST /ai/v1/messages answers `stream: true` with server-sent events,
  //   which the client would buffer and type as a whole message.
  parser: {
    filters: {
      operations: {
        exclude: ['POST /logs/ingest', 'POST /ai/v1/messages'],
      },
      orphans: true,
    },
  },
  plugins: [
    '@hey-api/client-fetch',
    '@hey-api/sdk',
    '@hey-api/typescript',
  ],
})
