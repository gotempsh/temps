// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { test, expect, describe } from 'bun:test'
import {
  accumulateCleanupBatch,
  formatBytes,
  formatRetainedUntil,
  maskSecret,
  parseCleanupScheduleId,
  previewFailureWarnings,
  resolveRestartConsent,
  validateCreateScheduleAutomation,
  type RetentionCleanupReport,
} from './index.js'
import { registerBackupsCommands } from './index.js'
import { registerBackupsEndpoints } from './endpoints.js'
import { runWithApi } from '../../lib/mock-api.js'

describe('formatBytes', () => {
  test('scales through units with one decimal place', () => {
    expect(formatBytes(512)).toBe('512.0 B')
    expect(formatBytes(2048)).toBe('2.0 KB')
    expect(formatBytes(1024 * 1024 * 3)).toBe('3.0 MB')
  })

  test('renders a missing size as a dash', () => {
    expect(formatBytes(null)).toBe('-')
    expect(formatBytes(undefined)).toBe('-')
  })

  test('keeps a real zero distinct from unknown', () => {
    expect(formatBytes(0)).toBe('0 B')
  })
})

describe('maskSecret', () => {
  test('fully masks values at or under 4 characters', () => {
    // Short enough that showing any of it would leak the whole secret.
    expect(maskSecret('a')).toBe('***')
    expect(maskSecret('abcd')).toBe('***')
  })

  test('keeps a leading and trailing hint for longer values', () => {
    expect(maskSecret('AKIAABCDEFGHIJKL')).toBe('AKIA***KL')
  })
})

describe('validateCreateScheduleAutomation', () => {
  const base = { type: 'full', retention: '30', s3SourceId: '1' }

  test('accepts a well-formed automation input', () => {
    const result = validateCreateScheduleAutomation(base)
    expect(result).toEqual({ ok: true, backupType: 'full', retentionDays: 30, s3SourceId: 1 })
  })

  test('defaults the backup type to full when --type is left out', () => {
    const result = validateCreateScheduleAutomation({ retention: '30', s3SourceId: '1' })
    expect(result).toEqual({ ok: true, backupType: 'full', retentionDays: 30, s3SourceId: 1 })
  })

  test('rejects every backup type but full, incremental included', () => {
    // Every scheduled run is a full backup and the server refuses any other
    // type; catching it here names the flag to change.
    for (const type of ['incremental', 'snapshot', 'scheduled', 'Full']) {
      expect(validateCreateScheduleAutomation({ ...base, type })).toEqual({
        ok: false,
        error: `Invalid backup type: ${type}. Schedules take full backups only: omit --type or pass --type full`,
      })
    }
  })

  test('rejects a non-positive retention period', () => {
    expect(validateCreateScheduleAutomation({ ...base, retention: '0' })).toEqual({
      ok: false,
      error: 'Invalid retention period',
    })
    expect(validateCreateScheduleAutomation({ ...base, retention: 'nope' })).toEqual({
      ok: false,
      error: 'Invalid retention period',
    })
  })

  test('rejects a non-numeric S3 source id', () => {
    expect(validateCreateScheduleAutomation({ ...base, s3SourceId: 'abc' })).toEqual({
      ok: false,
      error: 'Invalid S3 Source ID',
    })
  })
})

describe('parseCleanupScheduleId', () => {
  test('returns undefined when no schedule filter was given', () => {
    expect(parseCleanupScheduleId(undefined)).toBeUndefined()
  })

  test('parses a positive integer', () => {
    expect(parseCleanupScheduleId('7')).toBe(7)
  })

  test('rejects zero, negative, and non-integer values', () => {
    expect(() => parseCleanupScheduleId('0')).toThrow('--schedule-id must be a positive integer')
    expect(() => parseCleanupScheduleId('-3')).toThrow('--schedule-id must be a positive integer')
    expect(() => parseCleanupScheduleId('abc')).toThrow('--schedule-id must be a positive integer')
  })
})

describe('accumulateCleanupBatch', () => {
  function emptyReport(): RetentionCleanupReport {
    return {
      dry_run: false,
      schedule_id: null,
      expired: 0,
      deleted: 0,
      failed: 0,
      failures: [],
      candidate_backup_ids: [],
      candidate_backup_ids_truncated: false,
    }
  }

  test('sums counters and appends failures across batches', () => {
    const report = emptyReport()
    accumulateCleanupBatch(report, {
      ...emptyReport(),
      expired: 3,
      deleted: 2,
      failed: 1,
      failures: [{ backup_id: 'b1', reason: 'timeout' }],
      candidate_backup_ids: ['b1', 'b2', 'b3'],
    })
    expect(report.expired).toBe(3)
    expect(report.deleted).toBe(2)
    expect(report.failed).toBe(1)
    expect(report.failures).toEqual([{ backup_id: 'b1', reason: 'timeout' }])
    expect(report.candidate_backup_ids).toEqual(['b1', 'b2', 'b3'])
    expect(report.candidate_backup_ids_truncated).toBe(false)
  })

  test('caps the sampled id list at 100 and flags truncation', () => {
    // The report is an operator-facing --json artifact; without the cap it
    // could balloon to the full deleted-id count on a large cleanup.
    const report = emptyReport()
    report.candidate_backup_ids = new Array(98).fill('existing')
    accumulateCleanupBatch(report, {
      ...emptyReport(),
      candidate_backup_ids: ['a', 'b', 'c', 'd'],
    })
    expect(report.candidate_backup_ids.length).toBe(100)
    expect(report.candidate_backup_ids.slice(98)).toEqual(['a', 'b'])
    expect(report.candidate_backup_ids_truncated).toBe(true)
  })

  test('never clears a truncation flag once set by an earlier batch', () => {
    const report = emptyReport()
    report.candidate_backup_ids_truncated = true
    accumulateCleanupBatch(report, { ...emptyReport(), candidate_backup_ids_truncated: false })
    expect(report.candidate_backup_ids_truncated).toBe(true)
  })
})

describe('formatRetainedUntil', () => {
  test('renders the retention deadline of a schedule-owned backup', () => {
    // Local-timezone rendering, so compare against the same conversion the
    // CLI does rather than a hardcoded date string.
    const expiresAt = '2026-02-14T14:30:00Z'
    expect(formatRetainedUntil(expiresAt)).toBe(new Date(expiresAt).toLocaleDateString())
  })

  test('says a backup with no deadline is kept until deleted', () => {
    // Manual backups and S3-scan entries have no schedule driving retention.
    expect(formatRetainedUntil(null)).toBe('until deleted')
    expect(formatRetainedUntil(undefined)).toBe('until deleted')
  })

  test('falls back to "until deleted" for an unparsable timestamp', () => {
    expect(formatRetainedUntil('not-a-date')).toBe('until deleted')
  })
})

describe('resolveRestartConsent (#1415)', () => {
  const restarts = { restarts_database: true, reason: 'WAL archiving is off' }
  const deps = (over: Partial<Parameters<typeof resolveRestartConsent>[0]> = {}) => {
    // Everything the operator would see or be asked, in order.
    const events: string[] = []
    return {
      events,
      deps: {
        confirmFlag: false,
        isTTY: true,
        loadPreflight: async () => {
          events.push('preflight')
          return restarts
        },
        prompt: async () => {
          events.push('prompt')
          return true
        },
        warn: (message: string) => {
          events.push(`warn: ${message}`)
        },
        ...over,
      },
    }
  }

  test('--confirm-restart proceeds without a preflight or a prompt', async () => {
    const { deps: d, events } = deps({ confirmFlag: true })
    expect(await resolveRestartConsent(d)).toEqual({ kind: 'proceed', confirmRestart: true })
    expect(events).toEqual([])
  })

  test('a backup that does not restart proceeds without confirmation', async () => {
    const { deps: d, events } = deps({ loadPreflight: async () => ({ restarts_database: false }) })
    expect(await resolveRestartConsent(d)).toEqual({ kind: 'proceed', confirmRestart: false })
    expect(events).toEqual([])
  })

  test('a non-interactive run explains, then stops with exit 1 and never prompts', async () => {
    const { deps: d, events } = deps({ isTTY: false })
    expect(await resolveRestartConsent(d)).toMatchObject({ kind: 'abort', exitCode: 1 })
    expect(events).toEqual(['preflight', 'warn: WAL archiving is off'])
  })

  test('the reason is shown before the question, and a yes sends confirm_restart', async () => {
    const { deps: d, events } = deps()
    expect(await resolveRestartConsent(d)).toEqual({ kind: 'proceed', confirmRestart: true })
    expect(events).toEqual(['preflight', 'warn: WAL archiving is off', 'prompt'])
  })

  test('an interactive no starts nothing and exits 0', async () => {
    const { deps: d } = deps({ prompt: async () => false })
    expect(await resolveRestartConsent(d)).toMatchObject({ kind: 'abort', exitCode: 0 })
  })

  test('an unreadable preflight sends the request unconfirmed (the server still refuses a restart)', async () => {
    const { deps: d, events } = deps({ loadPreflight: async () => undefined })
    expect(await resolveRestartConsent(d)).toEqual({ kind: 'proceed', confirmRestart: false })
    expect(events).toEqual([])
  })

  test('a missing reason still warns', async () => {
    const { deps: d, events } = deps({
      isTTY: false,
      loadPreflight: async () => ({ restarts_database: true, reason: null }),
    })
    await resolveRestartConsent(d)
    expect(events).toContain('warn: This backup restarts the database.')
  })
})

// --- Credential file/stdin sources (shared value-source helper) ---

const CREDENTIAL_SENTINEL = 's3cr3t-test-value'

async function credentialFile(contents: string): Promise<string> {
  const { mkdtemp, writeFile, chmod } = await import('node:fs/promises')
  const { tmpdir } = await import('node:os')
  const { join } = await import('node:path')
  const path = join(await mkdtemp(join(tmpdir(), 'temps-credential-')), 'credential.txt')
  await writeFile(path, contents)
  await chmod(path, 0o600)
  return path
}

function credentialBody(run: { bodies: Array<{ request: string; body: unknown }> }, request: string): Record<string, unknown> {
  const sent = run.bodies.find((b) => b.request === request)
  expect(sent).toBeDefined()
  return sent!.body as Record<string, unknown>
}

describe('backups sources create credential sources', () => {
  test('--secret-key-stdin sends the piped secret access key exactly', async () => {
    const run = await runWithApi(registerBackupsCommands,
      ['backups', 'sources', 'create', '-n', 's3', '--bucket', 'b', '--region', 'us-east-1', '--access-key', 'AKIAEXAMPLE', '--secret-key-stdin', '-y'],
      { 'POST /backups/s3-sources': (_url: URL, body: unknown) => ({ id: 1, name: 's3', bucket_name: 'b', region: 'us-east-1', created_at: '2026-01-01T00:00:00Z', updated_at: '2026-01-01T00:00:00Z' }) },
      { stdin: CREDENTIAL_SENTINEL })
    expect(run.error).toBeUndefined()
    expect(credentialBody(run, 'POST /backups/s3-sources').secret_key).toBe(CREDENTIAL_SENTINEL)
  })
})

describe('backups sources create from a managed store', () => {
  const created = { id: 2, name: 'store', bucket_name: 'b', region: 'us-east-1', created_at: '2026-01-01T00:00:00Z', updated_at: '2026-01-01T00:00:00Z' }

  test('--backing-service-id leaves the endpoint, keys and region to the server, without prompting', async () => {
    const run = await runWithApi(registerBackupsCommands,
      ['backups', 'sources', 'create', '-n', 'store', '--bucket', 'b', '--backing-service-id', '5', '--prefix', 'pg', '-y'],
      { 'POST /backups/s3-sources': created },
      { stdin: '' })
    expect(run.error).toBeUndefined()
    const body = credentialBody(run, 'POST /backups/s3-sources')
    expect(body.backing_service_id).toBe(5)
    for (const key of ['access_key_id', 'secret_key', 'region', 'endpoint']) expect(body[key]).toBeUndefined()
  })

  test('given keys still win over the backing service', async () => {
    const run = await runWithApi(registerBackupsCommands,
      ['backups', 'sources', 'create', '-n', 'store', '--bucket', 'b', '--backing-service-id', '5', '--access-key', 'AKIAEXAMPLE', '--secret-key-stdin', '-y'],
      { 'POST /backups/s3-sources': created },
      { stdin: CREDENTIAL_SENTINEL })
    expect(run.error).toBeUndefined()
    const body = credentialBody(run, 'POST /backups/s3-sources')
    expect(body.access_key_id).toBe('AKIAEXAMPLE')
    expect(body.secret_key).toBe(CREDENTIAL_SENTINEL)
  })
})

describe('backups test-s3-source-connection', () => {
  test('--service-id checks from the database service container', async () => {
    const run = await runWithApi(registerBackupsEndpoints,
      ['backups', 'test-s3-source-connection', '3', '--service-id', '7', '--json'],
      { 'POST /backups/s3-sources/3/test': { success: true, checked_from: 'service_container' } })
    expect(run.error).toBeUndefined()
    expect(run.requests).toEqual(['POST /backups/s3-sources/3/test?service_id=7'])
  })
})

describe('previewFailureWarnings', () => {
  const preview = (failures: RetentionCleanupReport['failures']): RetentionCleanupReport => ({
    dry_run: true,
    schedule_id: null,
    expired: 0,
    deleted: 0,
    failed: failures.length,
    failures,
    candidate_backup_ids: [],
    candidate_backup_ids_truncated: false,
  })

  test('names every schedule the preview skipped, with the reason', () => {
    expect(
      previewFailureWarnings(
        preview([
          {
            backup_id: 'schedule:3',
            reason:
              "Backup schedule 'archive' (id 3) was skipped and its backups were kept: Validation error: retention_period 2147483647 days is outside the supported date range. Set a retention period between 1 and 3650 days",
          },
        ]),
      ),
    ).toEqual([
      "schedule:3: Backup schedule 'archive' (id 3) was skipped and its backups were kept: Validation error: retention_period 2147483647 days is outside the supported date range. Set a retention period between 1 and 3650 days",
    ])
  })

  test('is empty when every schedule was evaluated', () => {
    expect(previewFailureWarnings(preview([]))).toEqual([])
  })
})

describe('backups cleanup keeps the schedules a preview skipped', () => {
  const skippedSchedule = {
    backup_id: 'schedule:3',
    reason: "Backup schedule 'archive' (id 3) was skipped and its backups were kept",
  }
  const cleanupRoute = (candidates: string[], deletion: Partial<RetentionCleanupReport>) =>
    (url: URL): RetentionCleanupReport => {
      if (url.searchParams.get('dry_run') === 'true') {
        return {
          dry_run: true,
          schedule_id: null,
          expired: candidates.length,
          deleted: 0,
          failed: 1,
          failures: [skippedSchedule],
          candidate_backup_ids: candidates,
          candidate_backup_ids_truncated: false,
        }
      }
      return {
        dry_run: false,
        schedule_id: null,
        expired: candidates.length,
        deleted: 0,
        failed: 0,
        failures: [],
        candidate_backup_ids: candidates,
        candidate_backup_ids_truncated: false,
        ...deletion,
      }
    }

  test('--json reports them after deleting', async () => {
    const run = await runWithApi(registerBackupsCommands, ['backups', 'cleanup', '--json', '--yes'], {
      'POST /backups/cleanup': cleanupRoute(['b-1'], { deleted: 1 }),
    })
    expect(run.error).toBeUndefined()
    const report = JSON.parse(run.stdout) as RetentionCleanupReport
    expect(report.dry_run).toBe(false)
    expect(report.deleted).toBe(1)
    expect(report.failed).toBe(1)
    expect(report.failures).toEqual([skippedSchedule])
  })

  test('--json reports them when nothing has expired', async () => {
    const run = await runWithApi(registerBackupsCommands, ['backups', 'cleanup', '--json', '--yes'], {
      'POST /backups/cleanup': cleanupRoute([], {}),
    })
    expect(run.error).toBeUndefined()
    expect(run.requests).toHaveLength(1)
    const report = JSON.parse(run.stdout) as RetentionCleanupReport
    expect(report.dry_run).toBe(false)
    expect(report.failures).toEqual([skippedSchedule])
  })

  test('text output names each one once', async () => {
    const run = await runWithApi(registerBackupsCommands, ['backups', 'cleanup', '--yes'], {
      'POST /backups/cleanup': cleanupRoute(['b-1'], {
        failed: 1,
        failures: [{ backup_id: 'b-1', reason: 'object storage refused the delete' }],
      }),
    })
    expect(run.error).toBeUndefined()
    const output = run.stdout + run.stderr
    expect(output.split('schedule:3').length - 1).toBe(1)
    expect(output).toContain('b-1: object storage refused the delete')
  })
})

describe('backups list-schedule-run-jobs', () => {
  test('asks for the page and page size given', async () => {
    const queries: string[] = []
    const run = await runWithApi(
      registerBackupsEndpoints,
      ['backups', 'list-schedule-run-jobs', '7', '--page', '2', '--page-size', '200', '--json'],
      {
        'GET /backups/schedule-runs/7/jobs': (url: URL) => {
          queries.push(`${url.searchParams.get('page')} of ${url.searchParams.get('page_size')}`)
          return { jobs: [], total: 0, page: 2, page_size: 200 }
        },
      },
    )
    expect(run.error).toBeUndefined()
    expect(queries).toEqual(['2 of 200'])
  })
})
