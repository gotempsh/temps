// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, beforeEach, describe, expect, test } from 'bun:test'
import { mkdtempSync } from 'node:fs'
import { mkdir, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { clearContextDefaultProject, getContext } from '../../config/contexts.js'
import { carriedDefaultProject, freshState, savedDefaultElsewhere, startResult } from './index.js'
import { clickhouseOf, localPaths, startsClickHouse, type LocalState } from './runtime.js'

const LOCAL_URL = 'http://127.0.0.1:8700/api'
const saved = { HOME: process.env.HOME, TEMPS_CONTEXT: process.env.TEMPS_CONTEXT }
let home = ''

async function writeContexts(contexts: { name: string; isActive?: boolean; defaultProject?: string }[]): Promise<void> {
  await mkdir(join(home, '.temps'), { recursive: true })
  const records = contexts.map((c) => ({
    ...c,
    url: c.name === 'local' ? LOCAL_URL : `https://${c.name}.example.com`,
    apiKey: `tk_${c.name}`,
    email: `${c.name}@example.com`,
  }))
  await writeFile(join(home, '.temps', '.contexts.json'), JSON.stringify(records))
}

beforeEach(() => {
  home = mkdtempSync(join(tmpdir(), 'temps-start-home-'))
  process.env.HOME = home
  delete process.env.TEMPS_CONTEXT
})

afterEach(async () => {
  for (const [key, value] of Object.entries(saved)) {
    if (value === undefined) delete process.env[key]
    else process.env[key] = value
  }
  await rm(home, { recursive: true, force: true })
})

describe('savedDefaultElsewhere', () => {
  test('reports another saved default by name', async () => {
    await writeContexts([{ name: 'prod', isActive: true }, { name: 'local' }])
    expect(await savedDefaultElsewhere(LOCAL_URL)).toBe('prod')
  })

  test('TEMPS_CONTEXT=local does not hide the saved default it would replace', async () => {
    await writeContexts([{ name: 'prod', isActive: true }, { name: 'local' }])
    process.env.TEMPS_CONTEXT = 'local'
    expect(await savedDefaultElsewhere(LOCAL_URL)).toBe('prod')
  })

  test('local already being the saved default is not "elsewhere", whatever TEMPS_CONTEXT says', async () => {
    await writeContexts([{ name: 'prod' }, { name: 'local', isActive: true }])
    expect(await savedDefaultElsewhere(LOCAL_URL)).toBeNull()
    process.env.TEMPS_CONTEXT = 'prod'
    expect(await savedDefaultElsewhere(LOCAL_URL)).toBeNull()
  })

  test('an unflagged list defaults to its first context', async () => {
    await writeContexts([{ name: 'prod' }, { name: 'local' }])
    expect(await savedDefaultElsewhere(LOCAL_URL)).toBe('prod')
  })
})

describe('the default project across restarts and resets', () => {
  const existing = { name: 'local', url: LOCAL_URL, apiKey: 'tk_local', email: 'admin@localhost', defaultProject: 'shop' }

  test('is carried over only when this server still accepts the saved key', () => {
    expect(carriedDefaultProject(existing, true)).toBe('shop')
    // A new key had to be minted: a reset or another install, where "shop" does not exist.
    expect(carriedDefaultProject(existing, false)).toBeUndefined()
    expect(carriedDefaultProject(null, false)).toBeUndefined()
  })

  test('a reset clears it on the local context and leaves other contexts alone', async () => {
    await writeContexts([
      { name: 'prod', isActive: true, defaultProject: 'site' },
      { name: 'local', defaultProject: 'shop' },
    ])
    expect(await clearContextDefaultProject('local')).toBe(true)
    expect((await getContext('local'))?.defaultProject).toBeUndefined()
    expect((await getContext('local'))?.apiKey).toBe('tk_local')
    const prod = await getContext('prod')
    expect([prod?.defaultProject, prod?.isActive]).toEqual(['site', true])
    // Nothing left to clear, and a context that does not exist, are no-ops.
    expect(await clearContextDefaultProject('local')).toBe(false)
    expect(await clearContextDefaultProject('missing')).toBe(false)
  })
})

test('start --json names the credentials file and carries no password', () => {
  const paths = localPaths('/home/someone/.temps/local')
  const state: LocalState = {
    version: 'v0.1.0-beta.67',
    dbPort: 55432,
    dbPassword: 'db-secret',
    proxyPort: 8080,
    consolePort: 8700,
    adminEmail: 'ada@example.com',
    adminPassword: 'Tl-secret-9a',
    setupComplete: true,
  }
  const result = startResult({
    state,
    paths,
    cli: { active: true, minted: true },
    binary: { path: '/home/someone/.temps/local/bin/temps', downloaded: true },
    skills: null,
    scope: 'none',
    elapsed: 1000,
  })
  expect(result.credentials_file).toBe(paths.state)
  expect(result.admin_email).toBe('ada@example.com')
  expect(JSON.stringify(result)).not.toMatch(/secret/)
  // A state without ClickHouse settings keeps everything in TimescaleDB.
  expect(result.telemetry_store).toBe('timescaledb')
  const withClickHouse = startResult({
    state: { ...state, clickhousePort: 58123, clickhousePassword: 'ch-secret-1' },
    paths,
    cli: { active: true, minted: true },
    binary: { path: '/home/someone/.temps/local/bin/temps', downloaded: true },
    skills: null,
    scope: 'none',
    elapsed: 1000,
  })
  expect(withClickHouse.telemetry_store).toBe('clickhouse')
  expect(JSON.stringify(withClickHouse)).not.toMatch(/secret/)
})

describe('a fresh install', () => {
  test('gets ClickHouse, on a port of its own and with its own password', async () => {
    const state = await freshState({ runtimeVersion: 'v0.1.0-beta.67' }, 'darwin-arm64', 'admin@localhost')
    const clickhouse = clickhouseOf(state)
    expect(clickhouse).not.toBeNull()
    expect(clickhouse!.port).toBeGreaterThanOrEqual(58123)
    expect(clickhouse!.port).toBeLessThan(58143)
    expect(new Set([state.proxyPort, state.consolePort, state.dbPort, clickhouse!.port]).size).toBe(4)
    expect(clickhouse!.password).toMatch(/^[0-9a-f]{48}$/)
    expect(clickhouse!.password).not.toBe(state.dbPassword)
  })

  test('with --no-clickhouse keeps everything in TimescaleDB', async () => {
    const state = await freshState({ runtimeVersion: 'v0.1.0-beta.67', clickhouse: false }, 'darwin-arm64', 'admin@localhost')
    expect(clickhouseOf(state)).toBeNull()
    expect(state.clickhousePort).toBeUndefined()
    expect(state.clickhousePassword).toBeUndefined()
    expect(startsClickHouse(state, false)).toBe(false)
  })
})
