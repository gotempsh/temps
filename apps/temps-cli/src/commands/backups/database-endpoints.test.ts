// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { registerDatabaseBackupEndpoints } from './database-endpoints.js'
import { runWithApi } from '../../lib/mock-api.js'

const backup = {
  id: 5,
  project_id: 7,
  service_id: 10,
  service_name: 'shared-pg',
  database: 'shop',
  engine: 'postgres',
  format: 'pg_custom',
  status: 'pending',
  trigger: 'manual',
  created_at: '2026-12-07T03:00:00Z',
}

describe('backups database', () => {
  test('backup sends the one database to back up, in the given project', async () => {
    const run = await runWithApi(
      registerDatabaseBackupEndpoints,
      ['backups', 'database', 'backup', '-p', '7', '--service-id', '10', '--database', 'shop', '--json'],
      { 'POST /projects/7/databases/backups': backup },
    )
    expect(run.error).toBeUndefined()
    expect(run.bodies.find((b) => b.request === 'POST /projects/7/databases/backups')?.body).toEqual({
      service_id: 10,
      database: 'shop',
    })
  })

  test('restore goes into a new database unless --overwrite is given', async () => {
    const restore = { id: 6, project_id: 7, service_id: 10, backup_id: 5, source_database: 'shop', target_database: 'shop_copy', overwrite: false, status: 'pending', created_at: '2026-12-07T03:00:00Z' }
    const plain = await runWithApi(
      registerDatabaseBackupEndpoints,
      ['backups', 'database', 'restore', '-p', '7', '5', '--target-database', 'shop_copy', '--json'],
      { 'POST /projects/7/databases/backups/5/restore': restore },
    )
    expect(plain.error).toBeUndefined()
    const sent = plain.bodies.find((b) => b.request === 'POST /projects/7/databases/backups/5/restore')?.body as Record<string, unknown>
    expect(sent.target_database).toBe('shop_copy')
    expect(sent.overwrite).toBeUndefined()

    const replacing = await runWithApi(
      registerDatabaseBackupEndpoints,
      ['backups', 'database', 'restore', '-p', '7', '5', '--target-database', 'shop', '--overwrite', '--json'],
      { 'POST /projects/7/databases/backups/5/restore': { ...restore, target_database: 'shop', overwrite: true } },
    )
    expect(replacing.error).toBeUndefined()
    expect((replacing.bodies.find((b) => b.request === 'POST /projects/7/databases/backups/5/restore')?.body as Record<string, unknown>).overwrite).toBe(true)
  })

  test('backups lists one database by its filters', async () => {
    const run = await runWithApi(
      registerDatabaseBackupEndpoints,
      ['backups', 'database', 'backups', '-p', '7', '--service-id', '10', '--database', 'shop', '--json'],
      { 'GET /projects/7/databases/backups': { backups: [backup], total: 1, page: 1, page_size: 20 } },
    )
    expect(run.error).toBeUndefined()
    expect(run.requests).toContain('GET /projects/7/databases/backups?service_id=10&database=shop')
  })
})
