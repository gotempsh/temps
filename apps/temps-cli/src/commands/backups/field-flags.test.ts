// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, spyOn, test } from 'bun:test'
import { registerBackupsCommands } from './index.js'
import { runWithApi } from '../../lib/mock-api.js'
import * as prompts from '../../ui/prompts.js'

describe('backup flags for every request field', () => {
  test('schedules create targets services and bounds the run', async () => {
    const run = await runWithApi(
      registerBackupsCommands,
      ['backups', 'schedules', 'create', '-n', 'nightly', '-t', 'full', '-s', '0 0 3 * * *', '-r', '7', '--s3-source-id', '1', '--service-ids', '4', '--service-ids', '5', '--include-control-plane', '--max-runtime-secs', '3600', '-y'],
      { 'POST /backups/schedules': { id: 1, name: 'nightly' } },
    )
    expect(run.error).toBeUndefined()
    expect(run.bodies.at(-1)?.body).toMatchObject({ service_ids: [4, 5], include_control_plane: true, max_runtime_secs: 3600 })
  })

  test('schedules create runs unattended with --yes and neither --type nor --description', async () => {
    // Any prompt fails the test: with -y and the flags it needs, the command
    // must not fall back to interactive mode because --type was left out.
    const unexpected = (kind: string) => async (options: { message: string }) => {
      throw new Error(`unexpected ${kind} prompt: ${options.message}`)
    }
    const spies = [
      spyOn(prompts, 'promptText').mockImplementation(unexpected('text')),
      spyOn(prompts, 'promptSelect').mockImplementation(unexpected('select')),
      spyOn(prompts, 'promptConfirm').mockImplementation(unexpected('confirm')),
    ]
    try {
      const run = await runWithApi(
        registerBackupsCommands,
        ['backups', 'schedules', 'create', '-n', 'nightly', '-s', '0 0 3 * * *', '-r', '7', '--s3-source-id', '1', '-y'],
        { 'POST /backups/schedules': { id: 1, name: 'nightly' } },
      )
      expect(run.error).toBeUndefined()
      expect(run.requests.filter((request) => request.startsWith('POST '))).toEqual(['POST /backups/schedules'])
      expect(run.bodies.at(-1)?.body).toMatchObject({ name: 'nightly', backup_type: 'full', description: null })
      for (const spy of spies) expect(spy).not.toHaveBeenCalled()
    } finally {
      for (const spy of spies) spy.mockRestore()
    }
  })

  test('sources list-backups can scan the bucket', async () => {
    const run = await runWithApi(registerBackupsCommands, ['backups', 'sources', 'backups', '--id', '2', '--include-s3-scan', '--json'], {
      'GET /backups/s3-sources/2/backups': { backups: [] },
    })
    expect(run.requests).toEqual(['GET /backups/s3-sources/2/backups?include_s3_scan=true'])
  })
})
