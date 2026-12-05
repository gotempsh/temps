// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * The sandbox runtime presets the picker offers. The versions in the
 * descriptions are the ones the images ship: they come from the image
 * generator (`crates/temps-sandbox-providers/src/docker/image.rs`), and
 * `runtime-presets.test.ts` fails when the two disagree.
 */
export const RUNTIME_PRESETS = [
  {
    value: 'node',
    label: 'Node.js',
    description: 'Node.js 26 LTS, npm, npx',
    stacks: 'Next.js, Vite, Express, any JS/TS',
  },
  {
    value: 'bun',
    label: 'Bun',
    description: 'Bun 1.4',
    stacks: 'Bun-based projects',
  },
  {
    value: 'python',
    label: 'Python',
    description: 'Python 3.15, pip, uv',
    stacks: 'Django, FastAPI, Flask',
  },
  {
    value: 'rust',
    label: 'Rust',
    description: 'Rust stable, cargo',
    stacks: 'Rust projects',
  },
  { value: 'go', label: 'Go', description: 'Go 1.27', stacks: 'Go projects' },
  {
    value: 'full',
    label: 'Full',
    description: 'Node.js 26, Python 3.14, Go 1.27, uv',
    stacks: 'Multi-language projects',
  },
  {
    value: 'custom',
    label: 'Custom image',
    description: 'Your own Docker image',
    stacks: 'Any stack you pre-build',
  },
]
