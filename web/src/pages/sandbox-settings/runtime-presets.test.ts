// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { readFileSync } from 'node:fs'
import path from 'node:path'
import { RUNTIME_PRESETS } from './runtime-presets'

// The generator the sandbox images are built from.
const generator = readFileSync(
  path.resolve(
    import.meta.dir,
    '../../../../crates/temps-sandbox-providers/src/docker/image.rs'
  ),
  'utf8'
)

function constant(name: string): string {
  const match = generator.match(new RegExp(`const ${name}: &str = "([^"]+)";`))
  if (!match) throw new Error(`image.rs no longer defines ${name}`)
  return match[1]
}

/** `major.minor` of an image tag such as `python:3.15-slim-trixie`. */
function tagVersion(image: string): string {
  const match = image.match(/:(\d+\.\d+)/)
  if (!match) throw new Error(`${image} has no major.minor version`)
  return match[1]
}

function description(value: string): string {
  const preset = RUNTIME_PRESETS.find((p) => p.value === value)
  if (!preset) throw new Error(`no ${value} preset`)
  return preset.description
}

describe('runtime preset descriptions', () => {
  test('name the toolchain versions the images ship', () => {
    const node = constant('NODE_LTS_MAJOR')
    const python = tagVersion(constant('PYTHON_IMAGE'))
    const go = tagVersion(constant('GO_IMAGE'))
    const bun = constant('BUN_VERSION').split('.').slice(0, 2).join('.')

    expect(description('node')).toContain(`Node.js ${node} `)
    expect(description('python')).toContain(`Python ${python},`)
    expect(description('go')).toBe(`Go ${go}`)
    expect(description('bun')).toBe(`Bun ${bun}`)
    expect(description('full')).toContain(`Node.js ${node},`)
    expect(description('full')).toContain(`Go ${go},`)
  })

  test('the rust preset follows the stable channel', () => {
    expect(constant('RUST_IMAGE')).toMatch(/^rust:1-/)
    expect(description('rust')).toContain('Rust stable')
  })

  test('every preset the generator builds is offered', () => {
    const values = RUNTIME_PRESETS.map((p) => p.value)
    for (const runtime of ['node', 'bun', 'python', 'rust', 'go', 'full']) {
      expect(values).toContain(runtime)
    }
  })
})
