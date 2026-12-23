// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { test, expect, describe } from 'bun:test'
import {
  applyEnvVariables,
  envImportRequests,
  isValidEnvVarName,
  type EnvImportApi,
} from './env-var-import.js'
import { parseEnvFile as parseSharedEnvFile } from './env-file.js'
import { parseEnvFile as parseEnvSyncFile } from '../commands/env-sync/index.js'

const refused = {
  error: {
    type: 'about:blank',
    title: 'Invalid environment variable',
    status: 400,
    detail: 'key "API_URL" is reserved',
  },
}

const PRODUCTION = { id: 1, name: 'production', is_preview: false }
const STAGING = { id: 2, name: 'staging', is_preview: false }
const PREVIEW = { id: 21, name: 'preview-feature-x', is_preview: true }

function variable(id: number, key: string, environments = [PRODUCTION], include_in_preview = false) {
  return { id, key, environments, include_in_preview }
}

function api(
  overrides: Partial<EnvImportApi> = {},
): EnvImportApi & { calls: string[]; createdFor: Record<string, number[]>; secret: string[] } {
  const calls: string[] = []
  const createdFor: Record<string, number[]> = {}
  const secret: string[] = []
  return {
    calls,
    createdFor,
    secret,
    create: async (key, _value, environmentIds, isSecret) => {
      calls.push(`create ${key}`)
      createdFor[key] = [...environmentIds]
      if (isSecret) secret.push(key)
      return {}
    },
    update: async (id, key, _value, _environmentIds, includeInPreview) => {
      calls.push(`update ${id} ${key}${includeInPreview ? ' preview' : ''}`)
      return {}
    },
    ...overrides,
  }
}

describe('applyEnvVariables', () => {
  test('a create the server refuses is counted as failed, not created', async () => {
    const failures: string[] = []
    const counts = await applyEnvVariables(
      { API_URL: 'prod', NODE_ENV: 'production' },
      [],
      false,
      [PRODUCTION],
      api({ create: async key => (key === 'API_URL' ? refused : {}) }),
      message => failures.push(message),
    )
    expect(counts).toEqual({ created: 1, updated: 0, skipped: 0, failed: 1 })
    expect(failures).toEqual(['Failed to create API_URL: key "API_URL" is reserved'])
  })

  test('an update the server refuses is counted as failed, not updated', async () => {
    const failures: string[] = []
    const counts = await applyEnvVariables(
      { API_URL: 'x' },
      [variable(7, 'API_URL')],
      true,
      [PRODUCTION],
      api({ update: async () => refused }),
      message => failures.push(message),
    )
    expect(counts).toEqual({ created: 0, updated: 0, skipped: 0, failed: 1 })
    expect(failures[0]).toStartWith('Failed to update API_URL:')
  })

  test('a thrown error is counted as failed', async () => {
    const failures: string[] = []
    const counts = await applyEnvVariables(
      { API_URL: 'x' },
      [],
      false,
      [PRODUCTION],
      api({
        create: async () => {
          throw new Error('connection refused')
        },
      }),
      message => failures.push(message),
    )
    expect(counts.failed).toBe(1)
    expect(failures).toEqual(['Failed to create API_URL: connection refused'])
  })

  test('existing variables are skipped without overwrite and updated with it', async () => {
    const existing = [variable(3, 'KEEP')]
    const skipping = api()
    expect(await applyEnvVariables({ KEEP: '1', NEW: '2' }, existing, false, [PRODUCTION], skipping, () => {})).toEqual({
      created: 1,
      updated: 0,
      skipped: 1,
      failed: 0,
    })
    expect(skipping.calls).toEqual(['create NEW'])

    const overwriting = api()
    expect(await applyEnvVariables({ KEEP: '1' }, existing, true, [PRODUCTION], overwriting, () => {})).toEqual({
      created: 0,
      updated: 1,
      skipped: 0,
      failed: 0,
    })
    expect(overwriting.calls).toEqual(['update 3 KEEP'])
  })

  test('a line of a multi-line value is never sent or printed', async () => {
    // What a line-based parser makes of CONFIG='{ ... }' spread over lines.
    const leaked = '"db": "postgres://user:example-password@db/db?sslmode'
    const failures: string[] = []
    const client = api()
    const counts = await applyEnvVariables(
      { CONFIG: "'{", [leaked]: 'require"', NODE_ENV: 'production' },
      [],
      false,
      [PRODUCTION],
      client,
      message => failures.push(message),
    )
    expect(client.calls).toEqual(['create CONFIG', 'create NODE_ENV'])
    expect(counts).toEqual({ created: 2, updated: 0, skipped: 0, failed: 1 })
    expect(failures).toHaveLength(1)
    expect(failures[0]).toContain('Skipped 1 line(s)')
    expect(failures.join('\n')).not.toContain('example-password')
  })

  test('valid names match what the server accepts', () => {
    for (const key of ['NODE_ENV', '_x', 'discovery.type', 'APP-MODE']) {
      expect(isValidEnvVarName(key)).toBe(true)
    }
    for (const key of ['', '1ABC', 'A B', 'A=B', '"db"', 'CAFÉ', 'K'.repeat(256)]) {
      expect(isValidEnvVarName(key)).toBe(false)
    }
  })

  test('no line of a multi-line secret reaches the server or the output', async () => {
    // A Base64 key line ending in `=` padding looks like `NAME=` once a
    // file is read line by line, and its "name" passes the name check.
    const secret = 'c2VjcmV0LXNpZ25pbmcta2V5LXRoYXQtbXVzdC1ub3QtbGVhaw'
    const file = ['SIGNING="signing_key: |-', `  ${secret}==`, '"', 'NODE_ENV=production'].join('\n')
    const forbidden = { error: { title: 'Forbidden', status: 403, detail: 'Permission denied' } }
    for (const parse of [parseSharedEnvFile, parseEnvSyncFile]) {
      const failures: string[] = []
      const client = api({
        create: async key => {
          client.calls.push(`create ${key}`)
          return forbidden
        },
      })
      const counts = await applyEnvVariables(parse(file), [], false, [PRODUCTION], client, message =>
        failures.push(message),
      )
      expect(client.calls).toEqual(['create SIGNING', 'create NODE_ENV'])
      expect(counts.failed).toBe(2)
      expect([...client.calls, ...failures].join('\n')).not.toContain(secret)
    }
  })

  test('a push to staging never overwrites or unlinks the production variable of the same name', async () => {
    const client = api()
    const counts = await applyEnvVariables(
      { DB_URL: 'staging' },
      [variable(12, 'DB_URL', [PRODUCTION])],
      true,
      [STAGING],
      client,
      () => {},
    )
    expect(client.calls).toEqual(['create DB_URL'])
    expect(counts).toEqual({ created: 1, updated: 0, skipped: 0, failed: 0 })
  })

  test('a variable sharing only some of the selected environments is left unchanged', async () => {
    const failures: string[] = []
    const client = api()
    for (const [environments, target] of [
      [[PRODUCTION, STAGING], [STAGING]],
      [[STAGING], [PRODUCTION, STAGING]],
    ] as const) {
      const counts = await applyEnvVariables(
        { DB_URL: 'synthetic-value' },
        [variable(12, 'DB_URL', [...environments])],
        true,
        [...target],
        client,
        message => failures.push(message),
      )
      expect(counts).toEqual({ created: 0, updated: 0, skipped: 0, failed: 1 })
    }
    expect(client.calls).toEqual([])
    expect(failures[0]).toContain('Not changed DB_URL: it already exists in production, staging')
    expect(failures.join('\n')).not.toContain('synthetic-value')
  })

  test('an update keeps the variable its own preview setting', async () => {
    const client = api()
    await applyEnvVariables(
      { SHARED: '1', PRIVATE: '2' },
      [variable(3, 'SHARED', [PRODUCTION], true), variable(4, 'PRIVATE', [PRODUCTION], false)],
      true,
      [PRODUCTION],
      client,
      () => {},
    )
    expect(client.calls).toEqual(['update 3 SHARED preview', 'update 4 PRIVATE'])
  })

  test('the requests never opt a value into preview environments', async () => {
    const sent: unknown[] = []
    const requests = envImportRequests(7, {
      create: async request => {
        sent.push(request)
        return {}
      },
      update: async request => {
        sent.push(request)
        return {}
      },
    })
    await requests.create('DB_PASSWORD', 'synthetic', [PRODUCTION.id], false)
    await requests.create('API_TOKEN', 'synthetic', [PRODUCTION.id], true)
    await requests.update(12, 'DB_PASSWORD', 'synthetic', [PRODUCTION.id], false)
    await requests.update(13, 'PUBLIC_URL', 'https://example.com', [PRODUCTION.id], true)
    expect(sent).toEqual([
      {
        path: { project_id: 7 },
        body: {
          key: 'DB_PASSWORD',
          value: 'synthetic',
          environment_ids: [1],
          include_in_preview: false,
          is_secret: false,
        },
      },
      {
        path: { project_id: 7 },
        body: {
          key: 'API_TOKEN',
          value: 'synthetic',
          environment_ids: [1],
          include_in_preview: false,
          is_secret: true,
        },
      },
      {
        path: { project_id: 7, var_id: 12 },
        body: { key: 'DB_PASSWORD', value: 'synthetic', environment_ids: [1], include_in_preview: false },
      },
      {
        path: { project_id: 7, var_id: 13 },
        body: { key: 'PUBLIC_URL', value: 'https://example.com', environment_ids: [1], include_in_preview: true },
      },
    ])
  })

  test('an empty environment selection writes nothing', async () => {
    const client = api()
    await expect(
      applyEnvVariables({ DB_URL: 'synthetic' }, [variable(12, 'DB_URL', [STAGING])], true, [], client, () => {}),
    ).rejects.toThrow('Select at least one environment')
    expect(client.calls).toEqual([])
  })

  test('a project-wide variable already supplies the selected environments', async () => {
    const projectWide = variable(12, 'DB_URL', [])
    // Without --overwrite it is kept, as before.
    const keeping = api()
    expect(
      await applyEnvVariables({ DB_URL: 'local' }, [projectWide], false, [PRODUCTION], keeping, () => {}),
    ).toEqual({ created: 0, updated: 0, skipped: 1, failed: 0 })
    expect(keeping.calls).toEqual([])

    // With --overwrite only the selected environments get the new value:
    // a scoped variable is created, the project-wide one is never changed.
    const overriding = api()
    expect(
      await applyEnvVariables({ DB_URL: 'local' }, [projectWide], true, [PRODUCTION], overriding, () => {}),
    ).toEqual({ created: 1, updated: 0, skipped: 0, failed: 0 })
    expect(overriding.calls).toEqual(['create DB_URL'])

    // A variable for exactly these environments is still the one updated.
    const updating = api()
    await applyEnvVariables(
      { DB_URL: 'local' },
      [projectWide, variable(13, 'DB_URL', [PRODUCTION])],
      true,
      [PRODUCTION],
      updating,
      () => {},
    )
    expect(updating.calls).toEqual(['update 13 DB_URL'])
  })
  test('a preview environment a project-wide variable does not reach still gets the value', async () => {
    // The server gives a project-wide variable to a preview environment only
    // when it is included in previews.
    const excluded = variable(12, 'CONFIG', [], false)
    const previewOnly = api()
    expect(
      await applyEnvVariables({ CONFIG: 'synthetic' }, [excluded], false, [PREVIEW], previewOnly, () => {}),
    ).toEqual({ created: 1, updated: 0, skipped: 0, failed: 0 })
    expect(previewOnly.createdFor).toEqual({ CONFIG: [PREVIEW.id] })

    // Production keeps the project-wide value; only the preview is linked.
    const mixed = api()
    expect(
      await applyEnvVariables({ CONFIG: 'synthetic' }, [excluded], false, [PRODUCTION, PREVIEW], mixed, () => {}),
    ).toEqual({ created: 1, updated: 0, skipped: 0, failed: 0 })
    expect(mixed.createdFor).toEqual({ CONFIG: [PREVIEW.id] })

    // With --overwrite every selected environment gets the imported value.
    const overriding = api()
    await applyEnvVariables({ CONFIG: 'synthetic' }, [excluded], true, [PRODUCTION, PREVIEW], overriding, () => {})
    expect(overriding.createdFor).toEqual({ CONFIG: [PRODUCTION.id, PREVIEW.id] })
  })

  test('a project-wide variable included in previews already supplies a selected preview', async () => {
    const client = api()
    expect(
      await applyEnvVariables(
        { CONFIG: 'synthetic' },
        [variable(12, 'CONFIG', [], true)],
        false,
        [PRODUCTION, PREVIEW],
        client,
        () => {},
      ),
    ).toEqual({ created: 0, updated: 0, skipped: 1, failed: 0 })
    expect(client.calls).toEqual([])
  })

  test('repeating a production and preview import changes nothing the second time', async () => {
    // The first run adds a preview-only variable next to a project-wide one
    // that previews do not get; the retry finds both covered.
    const existing = [variable(12, 'CONFIG', [], false)]
    const first = api()
    expect(
      await applyEnvVariables({ CONFIG: 'synthetic' }, existing, false, [PRODUCTION, PREVIEW], first, () => {}),
    ).toEqual({ created: 1, updated: 0, skipped: 0, failed: 0 })
    const created = variable(13, 'CONFIG', [PREVIEW], false)

    const failures: string[] = []
    const retry = api()
    expect(
      await applyEnvVariables(
        { CONFIG: 'synthetic' },
        [...existing, created],
        false,
        [PRODUCTION, PREVIEW],
        retry,
        message => failures.push(message),
      ),
    ).toEqual({ created: 0, updated: 0, skipped: 1, failed: 0 })
    expect(retry.calls).toEqual([])
    expect(failures).toEqual([])
  })

  test('a value a preview inherits from another environment is never shadowed without --overwrite', async () => {
    // Previews get a production variable that is included in previews, even
    // though it is not linked to them.
    const existing = [variable(12, 'CONFIG', [], false), variable(13, 'CONFIG', [PRODUCTION], true)]
    const client = api()
    expect(
      await applyEnvVariables({ CONFIG: 'synthetic' }, existing, false, [PREVIEW], client, () => {}),
    ).toEqual({ created: 0, updated: 0, skipped: 1, failed: 0 })
    expect(client.calls).toEqual([])

    // One not included in previews leaves the preview without it.
    const excluded = api()
    await applyEnvVariables(
      { CONFIG: 'synthetic' },
      [variable(13, 'CONFIG', [PRODUCTION], false)],
      false,
      [PREVIEW],
      excluded,
      () => {},
    )
    expect(excluded.createdFor).toEqual({ CONFIG: [PREVIEW.id] })
  })

  test('without --overwrite only the selected environments missing the value get it', async () => {
    const failures: string[] = []
    const client = api()
    expect(
      await applyEnvVariables(
        { DB_URL: 'synthetic' },
        [variable(12, 'DB_URL', [PRODUCTION])],
        false,
        [PRODUCTION, STAGING],
        client,
        message => failures.push(message),
      ),
    ).toEqual({ created: 1, updated: 0, skipped: 0, failed: 0 })
    expect(client.createdFor).toEqual({ DB_URL: [STAGING.id] })
    expect(client.calls).toEqual(['create DB_URL'])
    expect(failures).toEqual([])
  })

  test('an environment named twice is written once', async () => {
    for (const overwrite of [false, true]) {
      const client = api()
      await applyEnvVariables({ DB_URL: 'synthetic' }, [], overwrite, [PRODUCTION, PRODUCTION], client, () => {})
      expect(client.createdFor).toEqual({ DB_URL: [PRODUCTION.id] })
    }
  })

  test('a value created next to a write-only secret stays write-only', async () => {
    const secret = { ...variable(12, 'API_TOKEN', []), is_secret: true }
    // Rotating a project-wide secret for production creates an override.
    const rotating = api()
    await applyEnvVariables({ API_TOKEN: 'rotated' }, [secret], true, [PRODUCTION], rotating, () => {})
    expect(rotating.createdFor).toEqual({ API_TOKEN: [PRODUCTION.id] })
    expect(rotating.secret).toEqual(['API_TOKEN'])

    // So does a push to a preview that inherits a production secret.
    const inherited = { ...variable(13, 'API_TOKEN', [PRODUCTION], true), is_secret: true }
    const preview = api()
    await applyEnvVariables({ API_TOKEN: 'rotated' }, [inherited], true, [PREVIEW], preview, () => {})
    expect(preview.secret).toEqual(['API_TOKEN'])

    // And filling an environment that lacks it, without --overwrite.
    const filling = api()
    await applyEnvVariables({ API_TOKEN: 'staging' }, [inherited], false, [STAGING], filling, () => {})
    expect(filling.secret).toEqual(['API_TOKEN'])

    // A name with no secret is created readable, as before.
    const plain = api()
    await applyEnvVariables({ NODE_ENV: 'production' }, [secret], false, [PRODUCTION], plain, () => {})
    expect(plain.calls).toEqual(['create NODE_ENV'])
    expect(plain.secret).toEqual([])
  })

  test('a variable saved under a name these rules now refuse can still be updated', async () => {
    const legacy = variable(3, '1LEGACY', [PRODUCTION])
    const updating = api()
    expect(await applyEnvVariables({ '1LEGACY': 'new' }, [legacy], true, [PRODUCTION], updating, () => {})).toEqual({
      created: 0,
      updated: 1,
      skipped: 0,
      failed: 0,
    })
    expect(updating.calls).toEqual(['update 3 1LEGACY'])

    const keeping = api()
    expect(await applyEnvVariables({ '1LEGACY': 'new' }, [legacy], false, [PRODUCTION], keeping, () => {})).toEqual({
      created: 0,
      updated: 0,
      skipped: 1,
      failed: 0,
    })

    // A new variable under such a name is still never sent.
    const failures: string[] = []
    const creating = api()
    const counts = await applyEnvVariables({ '2NEW': 'x' }, [legacy], true, [PRODUCTION], creating, message =>
      failures.push(message),
    )
    expect(creating.calls).toEqual([])
    expect(counts.failed).toBe(1)
    expect(failures.join('\n')).not.toContain('2NEW')
  })
})
