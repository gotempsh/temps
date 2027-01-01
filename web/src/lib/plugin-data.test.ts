// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { fakeVolume, fakeVolumes } from '@/test/fake-volumes'
import { jsonResponse, mockApi, restoreAllMockApis } from '@/test/fetch-mock'
import {
  PluginDataError,
  keepPluginData,
  pluginDataFailure,
  pluginDataState,
  readPluginData,
} from './plugin-data'

afterEach(restoreAllMockApis)

const ENV = 9
const BASE = `/internal/environments/${ENV}`

function server(options: Parameters<typeof fakeVolumes>[1] = {}) {
  const fake = fakeVolumes(ENV, options)
  const api = mockApi(fake.routes)
  const changes = () =>
    api.calls
      .filter(({ method }) => method !== 'GET')
      .map(({ method, path }) => `${method} ${path.replace(BASE, '')}`)
  return { ...fake, api, changes }
}

async function refusal(run: Promise<unknown>): Promise<PluginDataError> {
  try {
    await run
  } catch (error) {
    if (error instanceof PluginDataError) return error
    throw error
  }
  throw new Error('the call was not refused')
}

test('without a volume at its data directory a plugin loses its files', async () => {
  server()
  expect(await readPluginData(ENV)).toEqual({ state: 'lost' })
})

test('a volume somewhere else, or read-only, does not keep the files', async () => {
  const status = {
    environment_id: ENV,
    workload_mode: 'enforce' as const,
    replicas: 1,
    attached: 1,
    active: true,
  }
  expect(
    pluginDataState([fakeVolume(1, 'cache', '/var/cache')], status).state
  ).toBe('lost')
  expect(
    pluginDataState(
      [
        fakeVolume(1, 'data', undefined, {
          attachment: { mount_path: '/data', read_only: true },
        }),
      ],
      status
    ).state
  ).toBe('lost')
  expect(pluginDataState([fakeVolume(1, 'data')], status).state).toBe('lost')
})

test('an attached volume keeps the files from the deployment that first mounts it', async () => {
  const fresh = server({
    mode: 'enforce',
    volumes: [fakeVolume(4, 'data', '/data')],
  })
  expect((await readPluginData(ENV)).state).toBe('next')
  fresh.api.restore()

  server({
    mode: 'enforce',
    volumes: [fakeVolume(4, 'data', '/data', { node_id: 0 })],
  })
  expect((await readPluginData(ENV)).state).toBe('kept')
})

test('a volume that deployments would not mount says why and where to fix it', async () => {
  server({ mode: 'legacy', volumes: [fakeVolume(4, 'data', '/data')] })
  expect(await readPluginData(ENV)).toMatchObject({
    state: 'blocked',
    reason: "This environment's deployments do not mount volumes yet.",
    setupPath: '/projects/reports/environments?environment=9',
  })
})

test('keeping the files creates a volume, lets deployments mount it, and attaches it', async () => {
  const temps = server()
  const volume = await keepPluginData(ENV)

  expect(volume).toMatchObject({
    name: 'data',
    // Removing the volume record later never removes the plugin's files.
    retain_on_delete: true,
    attachment: { mount_path: '/data', read_only: false },
  })
  // Attached last: a deployment fails while a volume is attached that it
  // cannot mount, so the environment can mount volumes before one is.
  expect(temps.changes()).toEqual([
    'POST /volumes',
    'PUT /workload-mode',
    `PUT /volumes/${volume.id}/attachment`,
  ])
  expect(temps.mode()).toBe('enforce')
  expect((await readPluginData(ENV)).state).toBe('next')
})

test('an environment that already has the volume is left as it is', async () => {
  const temps = server({
    mode: 'enforce',
    volumes: [fakeVolume(4, 'data', '/data', { node_id: 0 })],
  })
  expect((await keepPluginData(ENV)).id).toBe(4)
  expect(temps.changes()).toEqual([])
})

test('a detached volume with the name is attached instead of a second one being made', async () => {
  const temps = server({ mode: 'enforce', volumes: [fakeVolume(4, 'data')] })
  expect((await keepPluginData(ENV)).id).toBe(4)
  expect(temps.changes()).toEqual(['PUT /volumes/4/attachment'])
})

test('a volume that is attached and not mounted only needs the environment to mount volumes', async () => {
  const temps = server({
    mode: 'legacy',
    volumes: [fakeVolume(4, 'data', '/data')],
  })
  expect((await keepPluginData(ENV)).id).toBe(4)
  expect(temps.changes()).toEqual(['PUT /workload-mode'])
  expect(temps.mode()).toBe('enforce')
})

test('an environment with more than one replica is refused before anything is changed', async () => {
  const temps = server({ replicas: 2 })
  const error = await refusal(keepPluginData(ENV))

  expect(error.title).toBe('The volume would not be mounted')
  expect(error.detail).toBe(
    'This environment runs 2 replicas, and a volume is mounted by one replica only. Set its replicas to 1, then try again. Nothing was changed.'
  )
  expect(temps.changes()).toEqual([])
})

test('a volume that would not be mounted after all is taken back, with the reason', async () => {
  // Known only once it is attached: its data lives on another node.
  const temps = server({
    volumes: [fakeVolume(4, 'data', undefined, { node_id: 3 })],
  })
  const error = await refusal(keepPluginData(ENV))

  expect(error.title).toBe('The volume would not be mounted')
  expect(error.detail).toContain('lives on node 3')
  expect(error.detail).toEndWith('on node 0. Nothing was changed.')
  // Undone in reverse: detached before the mode it needs is taken away.
  expect(temps.changes()).toEqual([
    'PUT /workload-mode',
    'PUT /volumes/4/attachment',
    'DELETE /volumes/4/attachment',
    'PUT /workload-mode',
  ])
  // The volume was there before: it is detached again, not deleted.
  expect(temps.volumes).toMatchObject([{ id: 4, attachment: null }])
  expect(temps.mode()).toBe('legacy')
})

test('a refused step undoes the ones before it and passes the refusal on', async () => {
  const temps = server({
    refuse: {
      [`PUT ${BASE}/volumes/1/attachment`]: () =>
        jsonResponse(
          { title: 'Mount path refused', detail: '/data is reserved.' },
          422
        ),
    },
  })
  let thrown: unknown
  try {
    await keepPluginData(ENV)
  } catch (error) {
    thrown = error
  }
  expect(thrown).toMatchObject({ detail: '/data is reserved.' })
  expect(pluginDataFailure(thrown)).toBe('/data is reserved.')
  expect(temps.volumes).toEqual([])
  expect(temps.mode()).toBe('legacy')
})

test('a refusal to create the volume changes nothing', async () => {
  const temps = server({
    refuse: {
      [`POST ${BASE}/volumes`]: () =>
        jsonResponse({ title: 'Insufficient permissions' }, 403),
    },
  })
  let thrown: unknown
  try {
    await keepPluginData(ENV)
  } catch (error) {
    thrown = error
  }
  expect(pluginDataFailure(thrown)).toBe('Insufficient permissions.')
  expect(temps.changes()).toEqual(['POST /volumes'])
  expect(temps.mode()).toBe('legacy')
})

test('what could not be put back is said, so no deployment fails by surprise', async () => {
  const temps = server({
    volumes: [fakeVolume(4, 'data', undefined, { node_id: 3 })],
    refuse: {
      [`DELETE ${BASE}/volumes/4/attachment`]: () =>
        jsonResponse({ title: 'Unavailable' }, 503),
    },
  })
  const error = await refusal(keepPluginData(ENV))

  expect(error.title).toBe(
    'The volume was not set up, and not everything was put back'
  )
  expect(error.detail).toContain('lives on node 3')
  expect(error.detail).toContain('check its volumes before deploying')
  // The rest is still put back.
  expect(temps.mode()).toBe('legacy')
})

test('a volume in the way is named instead of being moved', async () => {
  const readOnly = server({
    volumes: [
      fakeVolume(4, 'shared', undefined, {
        attachment: { mount_path: '/data', read_only: true },
      }),
    ],
  })
  const first = await refusal(keepPluginData(ENV))
  expect(first.title).toBe('The data directory is read-only')
  expect(first.detail).toContain('shared')
  expect(readOnly.changes()).toEqual([])
  readOnly.api.restore()

  const named = server({ volumes: [fakeVolume(4, 'data', '/srv')] })
  const second = await refusal(keepPluginData(ENV))
  expect(second.title).toBe('A volume with this name is in use')
  expect(second.detail).toContain('/srv')
  expect(named.changes()).toEqual([])
})

test('a failure without a reason still says what did not happen', () => {
  expect(pluginDataFailure(undefined)).toBe(
    "The volume for the plugin's files could not be set up."
  )
  // A reason without a full stop gets one, so a sentence can follow it.
  expect(pluginDataFailure({ title: 'Conflict' })).toBe('Conflict.')
  expect(pluginDataFailure({ detail: 'Is it attached?' })).toBe(
    'Is it attached?'
  )
})
