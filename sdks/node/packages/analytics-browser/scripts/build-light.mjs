// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

// Builds the opt-in light CDN script and the session-replay library it loads
// only when a recording starts:
//   dist/temps.light.min.js      the script without the library
//   dist/temps.recorder.min.js   the library, as window.__TEMPS_REPLAY__
// dist/temps.min.js stays one complete file: sites already use its URL, some
// under a policy or a copy that allows no second file.
// Run with bun after build:js, from any directory.

import { createHash } from 'node:crypto';
import { existsSync } from 'node:fs';
import { fileURLToPath } from 'node:url';

const packageDir = fileURLToPath(new URL('..', import.meta.url));
const core = fileURLToPath(new URL('.', import.meta.resolve('@temps-sdk/analytics-core')));
const library = `${core}replayLibrary.js`;
if (!existsSync(library)) throw new Error(`${library} is missing: build @temps-sdk/analytics-core first`);

async function bundle(name, options) {
  const result = await Bun.build({ target: 'browser', format: 'iife', minify: true, ...options });
  if (!result.success) throw new AggregateError(result.logs, `building ${name} failed`);
  const code = await result.outputs[0].text();
  await Bun.write(`${packageDir}dist/${name}`, code);
  console.log(`  ${name}  ${(code.length / 1000).toFixed(1)} KB`);
  return code;
}

const recorder = await bundle('temps.recorder.min.js', {
  entrypoints: ['temps-recorder'],
  plugins: [{
    name: 'recorder-entry',
    setup(build) {
      build.onResolve({ filter: /^temps-recorder$/ }, () => ({ path: 'temps-recorder', namespace: 'recorder' }));
      build.onLoad({ filter: /.*/, namespace: 'recorder' }, () => ({
        contents: `import { record, pack } from ${JSON.stringify(library)};\nwindow.__TEMPS_REPLAY__ = { record, pack };`,
        loader: 'js',
      }));
    },
  }],
});

let replaced = 0;
await bundle('temps.light.min.js', {
  entrypoints: [`${packageDir}src/auto.ts`],
  define: {
    __TEMPS_RECORDER_INTEGRITY__: JSON.stringify(
      `sha384-${createHash('sha384').update(recorder).digest('base64')}`
    ),
  },
  plugins: [{
    name: 'script-tag-loader',
    setup(build) {
      build.onResolve({ filter: /^\.\/loadReplayLibrary(\.js)?$/ }, () => {
        replaced++;
        return { path: `${packageDir}src/light/loadReplayLibrary.ts` };
      });
    },
  }],
});
if (replaced === 0) throw new Error('analytics-core no longer imports ./loadReplayLibrary');
