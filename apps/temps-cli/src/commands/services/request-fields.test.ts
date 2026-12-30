// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { Command } from 'commander'
import { registerServicesEndpoints } from './endpoints.js'
import { failureHint, linkDatabaseFields, registerServicesCommands, servicePlacement } from './index.js'
import { restoreLocation } from './restore.js'
import { runWithApi } from '../../lib/mock-api.js'

describe('services create placement', () => {
  test('a cluster spreads its members over nodes', async () => {
    const run = await runWithApi(
      registerServicesCommands,
      ['services', 'create', '-t', 'postgres', '-n', 'db', '--topology', 'cluster', '--member', 'monitor', '--member', 'primary@3', '--member', 'replica@4', '--yes'],
      { 'GET /external-services/types': ['postgres'], 'POST /external-services': { id: 1 } },
    )
    expect(run.error).toBeUndefined()
    expect(run.bodies[0]?.body).toMatchObject({
      name: 'db',
      service_type: 'postgres',
      topology: 'cluster',
      members: [{ role: 'monitor' }, { role: 'primary', node_id: 3 }, { role: 'replica', node_id: 4 }],
    })
  })

  test('placement is checked before any request', () => {
    expect(servicePlacement({ node: '2' })).toEqual({ node_id: 2 })
    expect(() => servicePlacement({ topology: 'ha' })).toThrow(/--topology must be standalone or cluster/)
    expect(() => servicePlacement({ member: ['primary'] })).toThrow(/--member needs --topology cluster/)
    expect(() => servicePlacement({ topology: 'cluster', member: ['leader@1'] })).toThrow(/the role must be one of monitor, primary, replica/)
    expect(() => servicePlacement({ topology: 'cluster', member: ['primary@x'] })).toThrow(/--member primary@x/)
  })
})

describe('services import', () => {
  test('a refused container says why and who can help', async () => {
    const reason =
      "There is no container 'legacy-db' that you can import. Check its ID or name; if it belongs to a project " +
      'you cannot open, or was created by Temps, ask an instance administrator'
    const run = await runWithApi(
      registerServicesCommands,
      ['services', 'import', '-t', 'postgres', '-n', 'db', '--container-id', 'legacy-db', '--yes'],
      {
        'GET /external-services/types': ['postgres'],
        'POST /external-services/import': Response.json(
          { title: 'Container Not Found', status: 400, detail: reason },
          { status: 400 },
        ),
      },
    )
    expect(run.requests).toContain('POST /external-services/import')
    expect(run.error?.message).toContain(reason)
    expect(run.stdout).not.toContain('imported successfully')
  })
})

describe('services pg-upgrade', () => {
  const reason =
    'Major version upgrades are not supported for PostgreSQL clusters, so service 9 was left as it is. ' +
    'To change the major version, create a new service that runs it'
  const refused = () =>
    Response.json({ title: 'Cluster Major Upgrade Not Supported', status: 409, detail: reason }, { status: 409 })

  test('start and retry print why a cluster was refused and what to do instead', async () => {
    const start = await runWithApi(
      registerServicesEndpoints,
      ['services', 'pg-upgrade', 'start', '9', '--from-version', '17', '--to-version', '18', '--from-image', 'pg:17', '--to-image', 'pg:18'],
      { 'POST /external-services/9/upgrades': refused() },
    )
    expect(start.requests).toEqual(['POST /external-services/9/upgrades'])
    expect(start.error?.message).toContain(reason)

    const retry = await runWithApi(registerServicesEndpoints, ['services', 'pg-upgrade', 'retry', '9', '4'], {
      'POST /external-services/9/upgrades/4/retry': refused(),
    })
    expect(retry.requests).toEqual(['POST /external-services/9/upgrades/4/retry'])
    expect(retry.error?.message).toContain(reason)
  })

  test('the help says that clusters are not supported', () => {
    let command = new Command()
    registerServicesEndpoints(command)
    for (const word of ['services', 'pg-upgrade', 'start']) command = command.commands.find((c) => c.name() === word)!
    expect(command.description()).toContain('clusters are not supported')
  })
})

describe('a failed cluster', () => {
  const failed = {
    id: 9, name: 'orders-db', service_type: 'postgres', status: 'failed', topology: 'cluster',
    error_message: "Failed to create cluster member 'postgres-orders-db-1' on node 1: agent unreachable",
    created_at: '2026-12-04T13:30:00Z', updated_at: '2026-12-04T13:34:42Z',
  }

  test('services list and show say failed, with the error and how to retry', async () => {
    const list = await runWithApi(registerServicesCommands, ['services', 'list'], {
      'GET /external-services': [failed, { ...failed, id: 10, status: 'creating', error_message: null }],
    })
    expect(list.error).toBeUndefined()
    expect(list.stdout).toContain('failed')
    expect(list.stdout).toContain('creating')
    expect(list.stdout).not.toContain('pending')

    expect(failureHint(failed)).toEqual([
      `Error: ${failed.error_message}`,
      'Run: temps services retry --id 9 to create it again',
    ])
    expect(failureHint({ ...failed, topology: 'standalone' })).toEqual([`Error: ${failed.error_message}`])
    expect(failureHint({ ...failed, status: 'creating' })).toEqual([])
    // Text from a remote failure cannot drive the terminal.
    const [line] = failureHint({ ...failed, error_message: 'agent said \u001b[2Jbye' })
    expect(line).not.toContain('\u001b')
    expect(line).toContain('agent said')
  })

  test('services retry reuses the recorded members unless others are given', async () => {
    const reuse = await runWithApi(registerServicesCommands, ['services', 'retry', '--id', '9'], {
      'POST /external-services/9/retry': failed,
    })
    expect(reuse.error).toBeUndefined()
    expect(reuse.requests).toEqual(['POST /external-services/9/retry'])
    expect(reuse.bodies[0]?.body).toEqual({})

    const moved = await runWithApi(
      registerServicesCommands,
      ['services', 'retry', '--id', '9', '--member', 'monitor', '--member', 'primary@3', '--member', 'replica@4'],
      { 'POST /external-services/9/retry': failed },
    )
    expect(moved.error).toBeUndefined()
    expect(moved.bodies[0]?.body).toEqual({
      members: [{ role: 'monitor' }, { role: 'primary', node_id: 3 }, { role: 'replica', node_id: 4 }],
    })
  })

  test('services retry checks its flags before any request', async () => {
    for (const argv of [['--id', 'x'], ['--id', '9', '--member', 'leader']]) {
      const run = await runWithApi(registerServicesCommands, ['services', 'retry', ...argv], {})
      expect(run.requests).toEqual([])
      expect(run.error ?? run.exitCode).toBeTruthy()
    }
  })
})

describe('services link database selection', () => {
  test('a custom database needs its name, and only then', async () => {
    expect(linkDatabaseFields({})).toEqual({})
    expect(linkDatabaseFields({ databaseMode: 'project_environment' })).toEqual({ database_provisioning_mode: 'project_environment' })
    expect(linkDatabaseFields({ databaseMode: 'custom', databaseName: 'shop' })).toEqual({
      database_provisioning_mode: 'custom',
      custom_database_name: 'shop',
    })
    expect(() => linkDatabaseFields({ databaseMode: 'custom' })).toThrow(/custom needs --database-name/)
    expect(() => linkDatabaseFields({ databaseName: 'shop' })).toThrow(/--database-name goes with --database-mode custom/)
    expect(() => linkDatabaseFields({ databaseMode: 'shared' })).toThrow(/--database-mode must be one of/)
  })

  test('link sends the selection', async () => {
    const run = await runWithApi(
      registerServicesCommands,
      ['services', 'link', '--id', '4', '-p', 'web', '--database-mode', 'custom', '--database-name', 'shop'],
      { 'GET /projects/by-slug/web': { id: 7, slug: 'web', name: 'web' }, 'POST /external-services/4/projects': { ok: true } },
    )
    expect(run.error).toBeUndefined()
    expect(run.bodies[0]?.body).toEqual({ project_id: 7, database_provisioning_mode: 'custom', custom_database_name: 'shop' })
  })
})

describe('services restore from an S3 location', () => {
  test('a location needs its engine and S3 source, and replaces --backup-id', () => {
    expect(restoreLocation({ backupId: '3' })).toBeUndefined()
    expect(restoreLocation({ backupLocation: 'backups/db/1.dump', backupEngine: 'postgres', s3Source: '2' })).toEqual({
      backup_location: 'backups/db/1.dump',
      backup_engine: 'postgres',
      s3_source_id: 2,
    })
    expect(() => restoreLocation({ backupLocation: 'k', s3Source: '2' })).toThrow(/needs --backup-engine/)
    expect(() => restoreLocation({ backupLocation: 'k', backupEngine: 'postgres' })).toThrow(/needs --s3-source/)
    expect(() => restoreLocation({ backupId: '3', backupLocation: 'k', backupEngine: 'postgres', s3Source: '2' })).toThrow(/not both/)
    expect(() => restoreLocation({ s3Source: '2' })).toThrow(/go with --backup-location/)
  })

  test('restore sends the location instead of a backup id', async () => {
    const run = await runWithApi(
      registerServicesCommands,
      ['services', 'restore', '--id', '4', '--backup-location', 'backups/db/1.dump', '--backup-engine', 'postgres', '--s3-source', '2', '--yes', '--no-wait', '--json'],
      {
        'GET /external-services/4/restore-capabilities': { restore_in_place: true, restore_to_new_service: true, pitr: false, suggested_new_service_name: 'db-restored' },
        'GET /external-services/4': { id: 4, name: 'db', service_type: 'postgres' },
        'POST /external-services/4/restore': { id: 9, status: 'pending', phase: 'queued' },
      },
    )
    expect(run.error).toBeUndefined()
    expect(run.bodies[0]?.body).toEqual({
      backup_location: 'backups/db/1.dump',
      backup_engine: 'postgres',
      s3_source_id: 2,
      confirm_cross_service: false,
      mode: 'in_place',
    })
  })
})
