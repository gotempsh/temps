// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

// The session-replay library must stay out of everything a page downloads
// before a recording starts. Bundles each browser SDK the way an app does, and
// checks what is reachable from the entry without a dynamic import.
// Run with bun, after @temps-sdk/analytics-core is built.

import assert from 'node:assert/strict';
import { basename } from 'node:path';
import { fileURLToPath } from 'node:url';

// Bun names every bundled module in a comment when it does not minify.
const LIBRARY = /node_modules\/(rrweb|@rrweb)\//;

for (const name of ['analytics-browser', 'react-analytics', 'vue-analytics', 'svelte-analytics']) {
  const result = await Bun.build({
    entrypoints: [fileURLToPath(new URL(`../../${name}/src/index.ts`, import.meta.url))],
    target: 'browser',
    splitting: true,
    external: ['react', 'react-dom', 'vue', 'svelte'],
  });
  if (!result.success) throw new AggregateError(result.logs, `bundling ${name} failed`);

  const chunks = new Map();
  for (const output of result.outputs) chunks.set(basename(output.path), await output.text());
  const entry = basename(result.outputs.find((output) => output.kind === 'entry-point').path);

  const reachable = new Set([entry]);
  for (const chunk of reachable) {
    for (const [, target] of chunks.get(chunk).matchAll(/(?:from|import)\s*"\.\/([^"]+)"/g)) {
      reachable.add(target);
    }
  }
  for (const chunk of reachable) {
    assert.doesNotMatch(chunks.get(chunk), LIBRARY, `${name}: ${chunk} loads the replay library up front`);
  }
  // Guards the check itself: the library is bundled, in a chunk of its own.
  const lazy = [...chunks].filter(([chunk, code]) => !reachable.has(chunk) && LIBRARY.test(code));
  assert.ok(lazy.length > 0, `${name}: the replay library is in no chunk at all`);
}
console.log('The replay library is only in a lazy chunk of every browser SDK');
