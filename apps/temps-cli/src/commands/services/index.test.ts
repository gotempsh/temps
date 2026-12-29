// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { test, expect, describe } from 'bun:test'
import { Command } from 'commander'
import {
  schemaToPromptParams,
  parseSetPairs,
  buildExampleCommand,
  parseFromFlag,
  formatLogTs,
  truncateQuery,
  buildSlowQueriesErrorMessage,
  buildEnablePgStatStatementsErrorMessage,
  parsePositiveIntId,
  isValidComparator,
  isValidSeverity,
  applyS3Flags,
  buildEnvOverrides,
  serviceEnvironmentEntries,
  linkEnvAliases,
  registerServicesCommands,
  clusterDnsHint,
  keptVolumeLines,
} from './index.js'

describe('services remove', () => {
  test('names every volume that was left, and where', () => {
    expect(
      keptVolumeLines({
        kept_volumes: [
          { volume_name: 'postgres-orders-1_data', reason: 'Another service may use it.' },
          { volume_name: 'postgres-orders-2_data', node_id: 3, reason: 'Another service may use it.' },
        ],
      })
    ).toEqual([
      'Volume postgres-orders-1_data was left on the control plane. Another service may use it.',
      'Volume postgres-orders-2_data was left on node 3. Another service may use it.',
    ])
  })

  test('says nothing when nothing was left', () => {
    // A 204 has no body, which the client reads as an empty object.
    for (const removal of [undefined, null, {} as never]) {
      expect(keptVolumeLines(removal)).toEqual([])
    }
  })
})

describe('services link --env-alias', () => {
  test('each flag maps the name the app reads to the injected one', () => {
    expect(linkEnvAliases(undefined)).toBeUndefined()
    expect(linkEnvAliases([])).toBeUndefined()
    expect(linkEnvAliases(['DATABASE_URL=POSTGRES_URL', ' REDIS = REDIS_URL '])).toEqual({
      DATABASE_URL: 'POSTGRES_URL',
      REDIS: 'REDIS_URL',
    })
  })

  test('a malformed or repeated alias is refused before any request', () => {
    for (const bad of ['DATABASE_URL', '=POSTGRES_URL', 'DATABASE_URL=', '']) {
      expect(() => linkEnvAliases([bad])).toThrow('APP_NAME=INJECTED_NAME')
    }
    expect(() => linkEnvAliases(['A=B', 'A=C'])).toThrow('names A twice')
  })
})

describe('serviceEnvironmentEntries', () => {
  test('reads the name-to-value map the service environment endpoint returns', () => {
    expect(
      serviceEnvironmentEntries({ POSTGRES_PORT: '***', POSTGRES_HOST: '***', POSTGRES_PASSWORD: '***' }),
    ).toEqual([
      { name: 'POSTGRES_HOST', value: '***', sensitive: false },
      { name: 'POSTGRES_PASSWORD', value: '***', sensitive: true },
      { name: 'POSTGRES_PORT', value: '***', sensitive: false },
    ])
  })

  test('an absent response is no variables', () => {
    expect(serviceEnvironmentEntries(undefined)).toEqual([])
  })
})

describe('schemaToPromptParams', () => {
  test('returns nothing for a schema with no properties', () => {
    expect(schemaToPromptParams({})).toEqual([])
  })

  test('marks fields present in required/readonly and title-cases the label', () => {
    const params = schemaToPromptParams({
      properties: {
        database_name: { type: 'string', default: 'app' },
        port: { type: 'integer' },
      },
      required: ['database_name'],
      readonly: ['port'],
    })

    const db = params.find((p) => p.name === 'database_name')!
    expect(db.label).toBe('Database Name')
    expect(db.required).toBe(true)
    expect(db.readonly).toBe(false)
    expect(db.default_value).toBe('app')

    const port = params.find((p) => p.name === 'port')!
    expect(port.required).toBe(false)
    expect(port.readonly).toBe(true)
  })

  test('falls back to example when no default is given', () => {
    const [param] = schemaToPromptParams({
      properties: { username: { type: 'string', example: 'postgres' } },
    })
    expect(param!.default_value).toBe('postgres')
  })
})

describe('parseSetPairs', () => {
  test('coerces recognised literals to their typed form', () => {
    expect(parseSetPairs(['a=true', 'b=false', 'c=42'])).toEqual({ a: true, b: false, c: 42 })
  })

  test('keeps a leading-zero numeric string as a string', () => {
    // "0123" as a Number would silently drop the leading zero — treat it as
    // an opaque string (e.g. a port or version fragment) instead.
    expect(parseSetPairs(['version=0123'])).toEqual({ version: '0123' })
  })

  test('treats a bare "0" as the number zero, not the leading-zero string case', () => {
    expect(parseSetPairs(['replicas=0'])).toEqual({ replicas: 0 })
  })

  test('keeps a non-numeric value as a plain string', () => {
    expect(parseSetPairs(['database=myapp'])).toEqual({ database: 'myapp' })
  })

  test('keeps an empty value as an empty string rather than coercing it', () => {
    expect(parseSetPairs(['password='])).toEqual({ password: '' })
  })

  test('rejects a pair with no "="', () => {
    expect(() => parseSetPairs(['justakey'])).toThrow('Expected format: key=value')
  })

  test('rejects a pair with an empty key', () => {
    expect(() => parseSetPairs(['=value'])).toThrow('Key cannot be empty')
  })

  test('later pairs win when the same key repeats', () => {
    expect(parseSetPairs(['a=1', 'a=2'])).toEqual({ a: 2 })
  })
})

describe('buildExampleCommand', () => {
  test('includes only schema fields that have a real default', () => {
    // password/port are typically auto-generated server-side (default null)
    // — showing them as --set flags would suggest the user must supply them.
    const cmd = buildExampleCommand('postgres', {
      properties: {
        database: { type: 'string', default: 'myapp' },
        password: { type: 'string', default: null },
        port: { type: 'integer' },
      },
    })
    expect(cmd).toBe('bunx @temps-sdk/cli services create -t postgres -n my-postgres --set database=myapp')
  })

  test('omits --set entirely when there is no schema', () => {
    expect(buildExampleCommand('redis')).toBe('bunx @temps-sdk/cli services create -t redis -n my-redis')
  })
})

describe('parseFromFlag', () => {
  test('parses minutes/hours/days into a past Date', () => {
    const now = Date.now()
    const d = parseFromFlag('2h')!
    expect(now - d.getTime()).toBeGreaterThanOrEqual(2 * 3_600_000 - 1000)
    expect(now - d.getTime()).toBeLessThan(2 * 3_600_000 + 5000)
  })

  test('returns null for a value that is not a recognised relative duration', () => {
    // Callers fall back to treating this as an ISO 8601 timestamp instead.
    expect(parseFromFlag('2024-01-01T00:00:00Z')).toBeNull()
    expect(parseFromFlag('2w')).toBeNull()
  })
})

describe('formatLogTs', () => {
  test('formats a valid ISO timestamp without the T separator or millis', () => {
    expect(formatLogTs('2024-03-01T12:34:56.789Z')).toBe('2024-03-01 12:34:56')
  })

  test('passes an unparsable timestamp through unchanged rather than printing "Invalid Date"', () => {
    expect(formatLogTs('not-a-date')).toBe('not-a-date')
  })
})

describe('truncateQuery', () => {
  test('collapses internal whitespace/newlines from a formatted query', () => {
    expect(truncateQuery('select  1\n  from   x')).toBe('select 1 from x')
  })

  test('leaves short queries untouched', () => {
    expect(truncateQuery('select 1')).toBe('select 1')
  })

  test('truncates long queries with an ellipsis at the configured length', () => {
    const long = 'select ' + 'a'.repeat(100)
    const out = truncateQuery(long, 20)
    expect(out.length).toBe(20)
    expect(out.endsWith('…')).toBe(true)
  })
})

describe('buildSlowQueriesErrorMessage', () => {
  test('adds setup instructions when the extension is not loaded', () => {
    const out = buildSlowQueriesErrorMessage('relation pg_stat_statements does not exist')
    expect(out).toContain('shared_preload_libraries')
    expect(out).toContain('pg_stat_statements does not exist')
  })

  test('passes other errors through untouched', () => {
    expect(buildSlowQueriesErrorMessage('connection refused')).toBe('connection refused')
  })
})

describe('buildEnablePgStatStatementsErrorMessage', () => {
  test('explains that clustered services need a manual rolling restart', () => {
    const out = buildEnablePgStatStatementsErrorMessage('service is part of a cluster')
    expect(out).toContain('rolling restart')
  })

  test('is case-insensitive when detecting the cluster error', () => {
    expect(buildEnablePgStatStatementsErrorMessage('Cluster mode active')).toContain('rolling restart')
  })

  test('passes other errors through untouched', () => {
    expect(buildEnablePgStatStatementsErrorMessage('permission denied')).toBe('permission denied')
  })
})

describe('parsePositiveIntId', () => {
  test('parses a positive integer string', () => {
    expect(parsePositiveIntId('42')).toBe(42)
  })

  test('rejects zero', () => {
    expect(parsePositiveIntId('0')).toBeUndefined()
  })

  test('rejects a negative number', () => {
    expect(parsePositiveIntId('-1')).toBeUndefined()
  })

  test('rejects non-numeric input', () => {
    expect(parsePositiveIntId('not-a-number')).toBeUndefined()
  })

  test('parses the leading digits of a mixed string, matching parseInt semantics', () => {
    expect(parsePositiveIntId('42abc')).toBe(42)
  })
})

describe('isValidComparator', () => {
  test('accepts every comparator the backend supports', () => {
    for (const op of ['>', '<', '>=', '<=']) {
      expect(isValidComparator(op)).toBe(true)
    }
  })

  test('rejects an unsupported operator', () => {
    expect(isValidComparator('=')).toBe(false)
    expect(isValidComparator('!=')).toBe(false)
    expect(isValidComparator('')).toBe(false)
  })
})

describe('isValidSeverity', () => {
  test('accepts "warning" and "critical"', () => {
    expect(isValidSeverity('warning')).toBe(true)
    expect(isValidSeverity('critical')).toBe(true)
  })

  test('rejects any other value', () => {
    expect(isValidSeverity('catastrophic')).toBe(false)
    expect(isValidSeverity('')).toBe(false)
  })
})

describe('applyS3Flags', () => {
  test('is a no-op without flags, even for non-S3 types', () => {
    const params = { database: 'app' }
    expect(applyS3Flags('postgres', params, {})).toBe(params)
    expect(applyS3Flags('postgres', params, { bucket: [] })).toBe(params)
  })

  test('adds backend and buckets for S3-compatible services', () => {
    expect(
      applyS3Flags('s3', {}, { backend: 'Garage', bucket: ['uploads', ' assets '] })
    ).toEqual({ backend: 'garage', buckets: ['uploads', 'assets'] })
    expect(applyS3Flags('blob', {}, { backend: 'rustfs' })).toEqual({ backend: 'rustfs' })
  })

  test('the dedicated flags win over --set', () => {
    expect(
      applyS3Flags('s3', { backend: 'rustfs', buckets: ['x'] }, { backend: 'garage', bucket: ['y'] })
    ).toEqual({ backend: 'garage', buckets: ['y'] })
  })

  test('rejects unknown backends and non-S3 service types with context', () => {
    expect(() => applyS3Flags('s3', {}, { backend: 'minio' })).toThrow(/Unknown --backend "minio"/)
    expect(() => applyS3Flags('redis', {}, { bucket: ['a'] })).toThrow(/not "redis"/)
  })
})

describe('buildEnvOverrides', () => {
  test('returns undefined when no env flag is given, leaving stored overrides alone', () => {
    expect(buildEnvOverrides({})).toBeUndefined()
    expect(buildEnvOverrides({ env: [], unsetEnv: [] })).toBeUndefined()
  })

  test('sets values as strings and removes with null', () => {
    expect(
      buildEnvOverrides({
        env: ['RUSTFS_OBS_USE_STDOUT=false', 'RUSTFS_OBS_ENDPOINT=http://collector:4318/a=b', 'RUSTFS_OBS_METER_INTERVAL=030'],
        unsetEnv: ['RUSTFS_OBS_SAMPLE_RATIO'],
      }),
    ).toEqual({
      RUSTFS_OBS_USE_STDOUT: 'false',
      RUSTFS_OBS_ENDPOINT: 'http://collector:4318/a=b',
      RUSTFS_OBS_METER_INTERVAL: '030',
      RUSTFS_OBS_SAMPLE_RATIO: null,
    })
  })

  test('--clear-env sends null and cannot be mixed with other env flags', () => {
    expect(buildEnvOverrides({ clearEnv: true })).toBeNull()
    expect(() => buildEnvOverrides({ clearEnv: true, env: ['A=1'] })).toThrow('--clear-env')
  })

  test('rejects malformed pairs and contradictory flags', () => {
    expect(() => buildEnvOverrides({ env: ['NOVALUE'] })).toThrow('Invalid --env #1: expected KEY=VALUE')
    expect(() => buildEnvOverrides({ env: ['A=1', '=x'] })).toThrow('Invalid --env #2: the key before "=" is empty')
    expect(() => buildEnvOverrides({ env: ['A=1'], unsetEnv: ['A'] })).toThrow('both set')
  })

  test('never echoes a malformed argument, which may hold a secret', () => {
    for (const env of [['API_TOKEN:private-value'], ['=private-value']]) {
      let message = ''
      try {
        buildEnvOverrides({ env })
      } catch (e) {
        message = (e as Error).message
      }
      expect(message).toContain('Invalid --env #1')
      expect(message).not.toContain('private-value')
    }
  })

  test('treats prototype names as ordinary keys', () => {
    // `constructor` would be found through the prototype of a plain object,
    // and `__proto__` would replace the prototype instead of being a key.
    expect(() => buildEnvOverrides({ unsetEnv: ['constructor'] })).not.toThrow()
    const result = buildEnvOverrides({ env: ['__proto__=x'], unsetEnv: ['toString'] })
    expect(Object.keys(result ?? {})).toEqual(['__proto__', 'toString'])
    expect(JSON.parse(JSON.stringify(result))).toEqual(JSON.parse('{"__proto__":"x","toString":null}'))
  })
})

describe('schemaToPromptParams with environment overrides', () => {
  test('skips object-valued parameters such as env, including nullable unions', () => {
    const params = schemaToPromptParams({
      properties: {
        env: { type: ['object', 'null'], example: { RUSTFS_OBS_USE_STDOUT: 'false' } },
        port: { type: ['string', 'null'] },
      },
    })
    expect(params.map((p) => p.name)).toEqual(['port'])
    expect(params[0]?.param_type).toBe('string')
  })
})

describe('services update --env', () => {
  test('its help does not promise that recreating keeps the data everywhere', () => {
    const program = new Command()
    registerServicesCommands(program)
    const env = program.commands
      .find((c) => c.name() === 'services')
      ?.commands.find((c) => c.name() === 'update')
      ?.options.find((o) => o.long === '--env')
    expect(env?.description).not.toContain('data is kept')
    expect(env?.description).toContain('refuses when the new one would not see its data')
    expect(env?.description).toContain('does not recreate one on a worker node')
  })
})

describe('services metrics range', () => {
  // The server computes no histogram percentiles and refuses the parameter
  // (#2075), so the CLI must not offer a flag that can only fail.
  test('offers no --percentile flag', () => {
    const program = new Command()
    registerServicesCommands(program)
    const range = program.commands
      .find((c) => c.name() === 'services')
      ?.commands.find((c) => c.name() === 'metrics')
      ?.commands.find((c) => c.name() === 'range')
    expect(range).toBeDefined()
    const flags = range!.options.map((o) => o.long)
    expect(flags).toContain('--metric')
    expect(flags).not.toContain('--percentile')
  })
})

describe('services show: cluster DNS', () => {
  const base = {
    service_id: 12,
    service_name: 'orders-db',
    node_id: 3,
    node_name: 'worker-b',
    container_name: 'postgres-orders-db',
    cluster_dns_enabled: true,
    cluster_dns_ready: false,
    reason: null,
    action: null,
    checked_at: '2026-12-05T10:00:00Z',
  } as const

  test('a container created before cluster DNS prints the reason and how to fix it', () => {
    const reason = 'Service orders-db on node worker-b was created before cluster DNS was enabled there'
    const lines = clusterDnsHint({
      ...base,
      state: 'created_before_cluster_dns',
      reason,
      action: 'recreate_container',
    })
    expect(lines[0]).toBe(reason)
    expect(lines[1]).toContain('recreate the container')
    expect(lines[1]).toContain('keeps the old resolver')
    expect(lines[1]).toContain('existing data volume at the same path, with the same PGDATA')
    // Also the fix for an imported container, which deleting the service
    // only forgets: what deleting does is the server's reason to say.
    expect(lines[1]).not.toContain('deleting the service')
  })

  test('a control-plane container prints the reason and the stop and start that fixes it', () => {
    const lines = clusterDnsHint({
      ...base,
      node_id: null,
      node_name: 'the control plane',
      state: 'created_before_cluster_dns',
      reason: 'on the control plane',
      action: 'stop_and_start_service',
    })
    expect(lines[0]).toBe('on the control plane')
    expect(lines[1]).toContain('stop and start the service to recreate the container (data is kept)')
    expect(lines[1]).toContain('temps services stop --id 12, then temps services start --id 12')
    expect(lines).toHaveLength(2)
  })

  test('a stale container with no action prints only the reason', () => {
    expect(clusterDnsHint({ ...base, state: 'created_before_cluster_dns', reason: 'why' })).toEqual(['why'])
  })

  // The CLI cannot see whether the server checked where the data is (an older
  // one does not), so its own lines never promise that the data is kept. The
  // server sends no action when a new container would not see the data, or
  // when that was not checked: its reason is then the whole advice.
  test('never promises that the data is kept, nor sends to a new container one whose data is elsewhere', () => {
    const promise = /data is kept|keeps? (the|its) data/
    const stale = { ...base, state: 'created_before_cluster_dns' as const }
    const [, fix] = clusterDnsHint({ ...stale, reason: 'why', action: 'recreate_container' })
    expect(fix).not.toMatch(promise)
    expect(fix).toContain('Dump the database first')

    const reason =
      "Do not remove or recreate this container: its data is not on the service's volume but in the container's own filesystem"
    for (const action of [null, undefined]) {
      const lines = clusterDnsHint({ ...stale, reason, action })
      expect(lines).toEqual([reason])
      expect(lines.join(' ')).not.toMatch(promise)
    }
  })

  test('nothing is printed when there is nothing to fix', () => {
    expect(clusterDnsHint(undefined)).toEqual([])
    for (const state of ['ready', 'disabled', 'not_needed', 'unknown'] as const) {
      expect(clusterDnsHint({ ...base, state })).toEqual([])
    }
  })
})
