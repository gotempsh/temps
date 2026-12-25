// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, spyOn, test } from 'bun:test'
import { registerEnvironmentsCommands } from './index.js'
import {
  buildImageSourceRequest,
  describeNextScan,
  describePause,
  describeRequested,
  describeScan,
  withPaused,
} from './image-source.js'
import type { ImageSourceResponse } from '../../api/types.gen.js'
import { runWithApi } from '../../lib/mock-api.js'
import * as prompts from '../../ui/prompts.js'

const DIGEST = `sha256:${'ab12'.repeat(16)}`
const SOURCE = '/projects/4/environments/7/image-source'

function source(overrides: Partial<ImageSourceResponse> = {}): ImageSourceResponse {
  return {
    id: 1,
    version: '1.0',
    project_id: 4,
    environment_id: 7,
    image: 'ghcr.io/org/app',
    registry_host: 'ghcr.io',
    repository: 'org/app',
    policy: 'tag',
    tag: 'latest',
    semver_range: null,
    tag_pattern: null,
    interval_seconds: 300,
    paused: false,
    next_scan_at: '2026-12-23T10:05:00Z',
    last_scan_at: null,
    last_scan_status: null,
    last_scan_error: null,
    consecutive_failures: 0,
    last_seen_tag: null,
    last_seen_digest: null,
    last_attempted_tag: null,
    last_attempted_digest: null,
    last_attempted_at: null,
    configured_by: 1,
    created_at: '2026-12-23T10:00:00Z',
    updated_at: '2026-12-23T10:00:00Z',
    ...overrides,
  }
}

const ENVIRONMENTS = {
  'GET /projects/4/environments': [{ id: 7, slug: 'production', name: 'Production', deployment_config: {} }],
}

function status(found: ImageSourceResponse | null) {
  return { configured: found !== null, available: true, unavailable_reason: null, source: found }
}

const base = ['environments', 'image-source']

describe('buildImageSourceRequest', () => {
  test('--tag alone follows one tag', () => {
    expect(buildImageSourceRequest({ image: ' ghcr.io/org/app ', tag: 'stable' })).toEqual({
      image: 'ghcr.io/org/app',
      policy: 'tag',
      tag: 'stable',
      semver_range: null,
      tag_pattern: null,
      interval_seconds: undefined,
    })
  })

  test('--semver-range alone picks the highest version in it', () => {
    expect(
      buildImageSourceRequest({ image: 'ghcr.io/org/app', semverRange: '>=1.0.0, <2.0.0', tagPattern: 'v(.*)', interval: '900', paused: true }),
    ).toEqual({
      image: 'ghcr.io/org/app',
      policy: 'semver',
      tag: null,
      semver_range: '>=1.0.0, <2.0.0',
      tag_pattern: 'v(.*)',
      interval_seconds: 900,
      paused: true,
    })
  })

  test('numerical and alphabetical are named with --policy', () => {
    expect(buildImageSourceRequest({ image: 'ghcr.io/org/app', policy: 'numerical', tagPattern: 'build-(\\d+)' })).toMatchObject({
      policy: 'numerical',
      tag: null,
      semver_range: null,
      tag_pattern: 'build-(\\d+)',
    })
    expect(buildImageSourceRequest({ image: 'ghcr.io/org/app', policy: 'alphabetical' })).toMatchObject({
      policy: 'alphabetical',
      tag_pattern: null,
    })
  })

  test('a registry port is not mistaken for a tag', () => {
    expect(buildImageSourceRequest({ image: 'registry.example:5000/team/app', tag: 'v1' }).image).toBe(
      'registry.example:5000/team/app',
    )
  })

  test.each([
    [{ image: 'ghcr.io/org/app:v1', tag: 'v1' }, 'without a tag or digest'],
    [{ image: `ghcr.io/org/app@${DIGEST}`, tag: 'v1' }, 'without a tag or digest'],
    [{ image: '  ', tag: 'v1' }, '--image is required'],
    [{ image: 'ghcr.io/org/app' }, 'Say which tag to deploy'],
    [{ image: 'ghcr.io/org/app', tag: 'v1', semverRange: '*' }, 'Say which tag to deploy'],
    [{ image: 'ghcr.io/org/app', policy: 'newest' }, 'Unknown --policy "newest"'],
    [{ image: 'ghcr.io/org/app', policy: 'tag' }, '--policy tag needs --tag'],
    [{ image: 'ghcr.io/org/app', policy: 'tag', tag: 'v1', tagPattern: 'v.*' }, '--tag-pattern does not apply to --policy tag'],
    [{ image: 'ghcr.io/org/app', policy: 'semver' }, '--policy semver needs --semver-range'],
    [{ image: 'ghcr.io/org/app', policy: 'semver', tag: 'v1', semverRange: '*' }, '--tag does not apply to --policy semver'],
    [{ image: 'ghcr.io/org/app', policy: 'numerical', semverRange: '*' }, '--semver-range does not apply to --policy numerical'],
    [{ image: 'ghcr.io/org/app', tag: 'v1', interval: '30' }, '--interval must be a whole number from 60 to 86400'],
    [{ image: 'ghcr.io/org/app', tag: 'v1', interval: '5m' }, '--interval'],
  ])('%p is refused: %s', (options, message) => {
    expect(() => buildImageSourceRequest(options)).toThrow(message)
  })
})

test('withPaused changes nothing but the pause, for the version that was read', () => {
  const saved = source({ version: '1.3', policy: 'semver', tag: null, semver_range: '>=1.0.0', tag_pattern: 'v(.*)', interval_seconds: 900 })
  expect(withPaused(saved, true)).toEqual({
    version: '1.3',
    image: 'ghcr.io/org/app',
    policy: 'semver',
    tag: null,
    semver_range: '>=1.0.0',
    tag_pattern: 'v(.*)',
    interval_seconds: 900,
    paused: true,
  })
})

test('the next scan is described as a time ahead, never as "ago"', () => {
  const now = Date.parse('2026-12-23T10:00:00Z')
  expect(describeNextScan('2026-12-23T09:59:00Z', now)).toBe('due now')
  expect(describeNextScan('2026-12-23T10:00:00Z', now)).toBe('due now')
  expect(describeNextScan('2026-12-23T10:00:42Z', now)).toBe('in 42s')
  expect(describeNextScan('2026-12-23T10:05:00Z', now)).toBe('in 5m')
  expect(describeNextScan('2026-12-23T16:00:00Z', now)).toBe('in 6h')
})

describe('temps environments image-source', () => {
  test('invalid flags fail before any request', async () => {
    const run = await runWithApi(registerEnvironmentsCommands, [...base, 'set', 'production', '-p', '4', '--image', 'ghcr.io/org/app:v1', '--tag', 'v1'], {})
    expect(run.error?.message ?? run.stderr).toContain('without a tag or digest')
    expect(run.requests).toEqual([])
  })

  test('set sends the configuration and reports what is followed', async () => {
    const run = await runWithApi(
      registerEnvironmentsCommands,
      [...base, 'set', 'production', '-p', '4', '--image', 'ghcr.io/org/app', '--tag', 'latest', '--interval', '120'],
      { ...ENVIRONMENTS, [`GET ${SOURCE}`]: status(null), [`PUT ${SOURCE}`]: source({ interval_seconds: 120 }) },
    )
    expect(run.error).toBeUndefined()
    expect(run.bodies).toEqual([
      {
        request: `PUT ${SOURCE}`,
        // A first save names "nothing is followed", so it does not replace a
        // source somebody else created since the read.
        body: { version: 'none', image: 'ghcr.io/org/app', policy: 'tag', tag: 'latest', semver_range: null, tag_pattern: null, interval_seconds: 120 },
      },
    ])
    expect(run.stdout).toContain('follows ghcr.io/org/app')
    expect(run.stdout).toContain('tag latest')
  })

  test('set replaces the source it read, and no other', async () => {
    const run = await runWithApi(
      registerEnvironmentsCommands,
      [...base, 'set', 'production', '-p', '4', '--image', 'ghcr.io/org/api', '--tag', 'stable'],
      {
        ...ENVIRONMENTS,
        [`GET ${SOURCE}`]: status(source({ version: '1.6' })),
        [`PUT ${SOURCE}`]: source({ version: '1.7', image: 'ghcr.io/org/api', tag: 'stable' }),
      },
    )
    expect(run.error).toBeUndefined()
    expect(run.bodies).toEqual([
      {
        request: `PUT ${SOURCE}`,
        body: { version: '1.6', image: 'ghcr.io/org/api', policy: 'tag', tag: 'stable', semver_range: null, tag_pattern: null },
      },
    ])
  })

  test('a refused save names the reason and exits non-zero', async () => {
    const run = await runWithApi(
      registerEnvironmentsCommands,
      [...base, 'set', 'production', '-p', '4', '--image', 'ghcr.io/org/app', '--tag', 'latest'],
      {
        ...ENVIRONMENTS,
        [`GET ${SOURCE}`]: status(null),
        [`PUT ${SOURCE}`]: Response.json(
          { title: 'Insufficient Permissions', status: 403, detail: 'This operation requires the deployments:create permission' },
          { status: 403 },
        ),
      },
    )
    expect(run.error?.message).toContain('Could not save the image source')
    expect(run.error?.message).toContain('deployments:create')
  })

  test('show prints the last scan and what was deployed', async () => {
    const run = await runWithApi(registerEnvironmentsCommands, [...base, 'show', 'production', '-p', '4'], {
      ...ENVIRONMENTS,
      [`GET ${SOURCE}`]: status(
        source({
          last_scan_status: 'failed',
          last_scan_error: 'The registry refused the credentials',
          consecutive_failures: 3,
          last_attempted_tag: 'latest',
          last_attempted_digest: DIGEST,
        }),
      ),
    })
    expect(run.error).toBeUndefined()
    expect(run.stdout).toContain('ghcr.io/org/app')
    expect(run.stdout).toContain('failed: The registry refused the credentials')
    expect(run.stdout).toContain('3 in a row')
    expect(run.stdout).toContain(DIGEST)
  })

  test('show --json prints the status as the server sent it', async () => {
    const run = await runWithApi(registerEnvironmentsCommands, [...base, 'show', 'production', '-p', '4', '--json'], {
      ...ENVIRONMENTS,
      [`GET ${SOURCE}`]: status(null),
    })
    expect(JSON.parse(run.stdout)).toEqual(status(null))
  })

  test('show on an environment that follows nothing says how to follow one', async () => {
    const run = await runWithApi(registerEnvironmentsCommands, [...base, 'show', 'production', '-p', '4'], {
      ...ENVIRONMENTS,
      'GET /projects/4': { id: 4, slug: 'web', name: 'Web' },
      [`GET ${SOURCE}`]: status(null),
    })
    expect(run.error).toBeUndefined()
    expect(run.stdout).toContain('follows no image')
    expect(run.stdout).toContain('image-source set production')
  })

  test('sync --redeploy asks for a redeploy', async () => {
    const run = await runWithApi(registerEnvironmentsCommands, [...base, 'sync', 'production', '-p', '4', '--redeploy'], {
      ...ENVIRONMENTS,
      [`GET ${SOURCE}`]: status(source({ version: '1.2' })),
      [`POST ${SOURCE}/sync`]: source({ version: '1.2' }),
    })
    expect(run.error).toBeUndefined()
    expect(run.bodies).toEqual([{ request: `POST ${SOURCE}/sync`, body: { version: '1.2', redeploy: true } }])
    expect(run.stdout).toContain('deploys what the registry serves unless the environment already runs it and no other deployment is on its way')
    expect(run.stdout).toContain('ghcr.io/org/app')
  })

  test('sync on an environment that follows nothing asks for no scan', async () => {
    const run = await runWithApi(registerEnvironmentsCommands, [...base, 'sync', 'production', '-p', '4'], {
      ...ENVIRONMENTS,
      [`GET ${SOURCE}`]: status(null),
    })
    expect(run.error?.message).toContain('follows no image')
    expect(run.requests.some(request => request.startsWith('POST '))).toBe(false)
  })

  test('pause saves the same configuration, paused', async () => {
    const saved = source({ policy: 'semver', tag: null, semver_range: '>=1.0.0', interval_seconds: 900 })
    const run = await runWithApi(registerEnvironmentsCommands, [...base, 'pause', 'production', '-p', '4'], {
      ...ENVIRONMENTS,
      [`GET ${SOURCE}`]: status(saved),
      [`PUT ${SOURCE}`]: { ...saved, paused: true },
    })
    expect(run.error).toBeUndefined()
    expect(run.bodies).toEqual([
      {
        request: `PUT ${SOURCE}`,
        body: { version: '1.0', image: 'ghcr.io/org/app', policy: 'semver', tag: null, semver_range: '>=1.0.0', tag_pattern: null, interval_seconds: 900, paused: true },
      },
    ])
    expect(run.stdout).toContain('no longer scans ghcr.io/org/app')
  })

  // Somebody points the environment at another image between this command's
  // read and its write. Sending the configuration that was read would put
  // the old image back; the server refuses it, and the command says what the
  // environment follows now instead of a bare "conflict".
  const CHANGED = () =>
    Response.json(
      { title: 'Image Source Changed', status: 409, detail: 'The image source is not the one this request was made for' },
      { status: 409 },
    )

  test.each([
    ['pause', ['pause', 'production', '-p', '4'], `PUT ${SOURCE}`, 'Could not pause the image source'],
    ['resume', ['resume', 'production', '-p', '4'], `PUT ${SOURCE}`, 'Could not resume the image source'],
    ['set', ['set', 'production', '-p', '4', '--image', 'ghcr.io/org/app', '--tag', 'latest'], `PUT ${SOURCE}`, 'Could not save the image source'],
    ['sync', ['sync', 'production', '-p', '4', '--redeploy'], `POST ${SOURCE}/sync`, 'Could not request a scan'],
    ['remove', ['remove', 'production', '-p', '4', '--yes'], `DELETE ${SOURCE}`, 'Could not remove the image source'],
  ])('%s of a source that changed meanwhile writes nothing and says what is followed now', async (_name, argv, write, what) => {
    let reads = 0
    const run = await runWithApi(registerEnvironmentsCommands, [...base, ...argv], {
      ...ENVIRONMENTS,
      'GET /projects/4': { id: 4, slug: 'web', name: 'Web' },
      [`GET ${SOURCE}`]: () => {
        reads += 1
        return status(reads === 1 ? source({ version: '1.0' }) : source({ version: '1.1', image: 'ghcr.io/org/api', tag: 'stable', paused: true }))
      },
      [write]: CHANGED,
    })
    expect(run.error?.message).toContain(what)
    expect(run.error?.message).toContain('changed or removed while this command ran, so nothing was written')
    expect(run.error?.message).toContain('now follows ghcr.io/org/api (tag stable, paused)')
    expect(run.error?.message).toContain('Run the command again if it still applies')
    expect(reads).toBe(2)
    // One write, naming the version that was read; it is not repeated.
    expect(run.requests.filter(request => request.startsWith(write)).length).toBe(1)
    const sent = run.bodies.find(body => body.request === write)?.body as { version?: string } | undefined
    if (sent) expect(sent.version).toBe('1.0')
    else expect(run.requests).toContain(`${write}?version=1.0`)
  })

  test('a source removed meanwhile is reported as removed', async () => {
    let reads = 0
    const run = await runWithApi(registerEnvironmentsCommands, [...base, 'pause', 'production', '-p', '4'], {
      ...ENVIRONMENTS,
      [`GET ${SOURCE}`]: () => {
        reads += 1
        return status(reads === 1 ? source() : null)
      },
      [`PUT ${SOURCE}`]: CHANGED,
    })
    expect(run.error?.message).toContain('no longer follows an image')
  })

  test('another conflict is reported as the server put it', async () => {
    const run = await runWithApi(registerEnvironmentsCommands, [...base, 'sync', 'production', '-p', '4'], {
      ...ENVIRONMENTS,
      [`GET ${SOURCE}`]: status(source({ paused: true })),
      [`POST ${SOURCE}/sync`]: Response.json(
        { title: 'Image Source Is Paused', status: 409, detail: 'The image source of environment 7 in project 4 is paused' },
        { status: 409 },
      ),
    })
    expect(run.error?.message).toContain('Could not request a scan')
    expect(run.error?.message).toContain('is paused')
    expect(run.requests.filter(request => request === `GET ${SOURCE}`).length).toBe(1)
  })

  test('pause on an environment that follows nothing changes nothing', async () => {
    const run = await runWithApi(registerEnvironmentsCommands, [...base, 'pause', 'production', '-p', '4'], {
      ...ENVIRONMENTS,
      [`GET ${SOURCE}`]: status(null),
    })
    expect(run.error?.message).toContain('follows no image')
    expect(run.requests.some(request => request.startsWith('PUT '))).toBe(false)
  })

  test('remove --yes deletes the source and names the image', async () => {
    const run = await runWithApi(registerEnvironmentsCommands, [...base, 'remove', 'production', '-p', '4', '--yes'], {
      ...ENVIRONMENTS,
      [`GET ${SOURCE}`]: status(source()),
      [`DELETE ${SOURCE}`]: new Response(null, { status: 204 }),
    })
    expect(run.error).toBeUndefined()
    expect(run.requests).toContain(`DELETE ${SOURCE}?version=1.0`)
    expect(run.stdout).toContain('no longer follows ghcr.io/org/app')
  })

  // An API key limited to one environment reaches that environment's image
  // source and may not list the project's environments, so a name cannot be
  // looked up with it. The ID it was issued for needs no lookup.
  const SCOPED = () =>
    Response.json(
      { title: 'API Key Scope Violation', status: 403, detail: 'This API key is limited to environment 7 of project 4' },
      { status: 403 },
    )

  test.each([
    ['show', ['show', '7', '-p', '4', '--json'], [`GET ${SOURCE}`]],
    ['set', ['set', '7', '-p', '4', '--image', 'ghcr.io/org/app', '--tag', 'latest'], [`GET ${SOURCE}`, `PUT ${SOURCE}`]],
    ['sync', ['sync', '7', '-p', '4'], [`GET ${SOURCE}`, `POST ${SOURCE}/sync`]],
    ['pause', ['pause', '7', '-p', '4'], [`GET ${SOURCE}`, `PUT ${SOURCE}`]],
    ['resume', ['resume', '7', '-p', '4'], [`GET ${SOURCE}`, `PUT ${SOURCE}`]],
    ['remove', ['remove', '7', '-p', '4', '--yes'], [`GET ${SOURCE}`, `DELETE ${SOURCE}?version=1.0`]],
  ])('%s works by environment ID with a key that may not list the environments', async (name, argv, expected) => {
    const run = await runWithApi(registerEnvironmentsCommands, [...base, ...argv], {
      'GET /projects/4/environments': SCOPED,
      [`GET ${SOURCE}`]: status(source({ paused: name === 'resume' })),
      [`PUT ${SOURCE}`]: source(),
      [`POST ${SOURCE}/sync`]: source(),
      [`DELETE ${SOURCE}`]: new Response(null, { status: 204 }),
    })
    expect(run.error).toBeUndefined()
    expect(run.exitCode).toBe(0)
    // Nothing but the list it was refused and the environment's own routes:
    // no project lookup, no second attempt at the list.
    expect(run.requests).toEqual(['GET /projects/4/environments', ...expected])
  })

  test('a name such a key cannot look up is answered with what to pass instead', async () => {
    const run = await runWithApi(registerEnvironmentsCommands, [...base, 'show', 'production', '-p', '4'], {
      'GET /projects/4/environments': SCOPED,
    })
    expect(run.error?.message).toContain('Could not look up environment "production" by name')
    expect(run.error?.message).toContain('This API key is limited to environment 7 of project 4')
    expect(run.error?.message).toContain("Pass the environment's numeric ID instead of its name")
    expect(run.requests).toEqual(['GET /projects/4/environments'])
  })

  test('a project such a key cannot look up by name is answered with what to pass instead', async () => {
    const run = await runWithApi(registerEnvironmentsCommands, [...base, 'show', '7', '-p', 'web'], {
      'GET /projects/by-slug/web': SCOPED,
    })
    expect(run.error?.message).toContain('Could not look up project "web" by name')
    expect(run.error?.message).toContain("Pass the project's numeric ID with --project instead")
    expect(run.requests).toEqual(['GET /projects/by-slug/web'])
  })

  test('a list that fails for another reason is reported as it is, whatever was passed', async () => {
    const run = await runWithApi(registerEnvironmentsCommands, [...base, 'show', '7', '-p', '4'], {
      'GET /projects/4/environments': Response.json(
        { title: 'Internal Server Error', status: 500, detail: 'Database error' },
        { status: 500 },
      ),
    })
    expect(run.error?.message).toContain('Database error')
    expect(run.requests).toEqual(['GET /projects/4/environments'])
  })

  test('an ID names the environment when the list can be read, and a slug or a name wins over it', async () => {
    const list = {
      'GET /projects/4/environments': [
        { id: 7, slug: 'production', name: 'Production', deployment_config: {} },
        // An environment somebody named after a number: the name is what was meant.
        { id: 9, slug: '7', name: '7', deployment_config: {} },
        { id: 12, slug: 'staging', name: 'Staging', deployment_config: {} },
      ],
    }
    const byId = await runWithApi(registerEnvironmentsCommands, [...base, 'show', '12', '-p', '4', '--json'], {
      ...list,
      'GET /projects/4/environments/12/image-source': status(null),
    })
    expect(byId.error).toBeUndefined()
    expect(byId.requests).toContain('GET /projects/4/environments/12/image-source')

    const bySlug = await runWithApi(registerEnvironmentsCommands, [...base, 'show', '7', '-p', '4', '--json'], {
      ...list,
      'GET /projects/4/environments/9/image-source': status(null),
    })
    expect(bySlug.error).toBeUndefined()
    expect(bySlug.requests).toContain('GET /projects/4/environments/9/image-source')

    const missing = await runWithApi(registerEnvironmentsCommands, [...base, 'show', '99', '-p', '4'], list)
    expect(missing.error?.message).toContain('Environment "99" not found in project "4". Available: production, 7, staging')
  })

  test('remove --json keeps its question off stdout', async () => {
    const asked: Array<boolean | undefined> = []
    const confirm = spyOn(prompts, 'promptConfirm').mockImplementation(async (options) => {
      asked.push(options.toStderr)
      return true
    })
    try {
      const run = await runWithApi(registerEnvironmentsCommands, [...base, 'remove', 'production', '-p', '4', '--json'], {
        ...ENVIRONMENTS,
        [`GET ${SOURCE}`]: status(source()),
        [`DELETE ${SOURCE}`]: new Response(null, { status: 204 }),
      })
      expect(run.error).toBeUndefined()
      expect(JSON.parse(run.stdout)).toEqual({ removed: true, image: 'ghcr.io/org/app' })
    } finally {
      confirm.mockRestore()
    }
    expect(asked).toEqual([true])
  })

  test('remove without --yes and without a terminal deletes nothing', async () => {
    const run = await runWithApi(
      registerEnvironmentsCommands,
      [...base, 'remove', 'production', '-p', '4'],
      { ...ENVIRONMENTS, [`GET ${SOURCE}`]: status(source()) },
      { stdin: '' },
    )
    expect(run.requests.some(request => request.startsWith('DELETE '))).toBe(false)
  })
})

test('a pause after a rollback says so, and an ordinary one does not', () => {
  expect(describePause(source({ paused: true, pause_reason: 'rollback' }))).toContain('after a rollback')
  expect(describePause(source({ paused: true }))).toBe('paused')
})

test('an image that waits says what for', () => {
  expect(
    describeScan(source({ last_scan_status: 'held', last_seen_tag: 'v2', last_scan_error: 'Deployment 9 is paused' })),
  ).toBe('found v2, not deployed yet: Deployment 9 is paused')
})

test('how a deployment went is shown only for the image that was asked for last', () => {
  const last_deployment = { deployment_id: 41, state: 'failed', tag: 'v1', digest: DIGEST }
  const requested = { last_attempted_tag: 'v1', last_attempted_digest: DIGEST, last_deployment }
  expect(describeRequested(source(requested))).toBe(`v1 ${DIGEST}, #41 failed`)
  expect(describeRequested(source({ ...requested, last_attempted_digest: 'sha256:other' }))).toBe('v1 sha256:other')
  expect(describeRequested(source({ last_deployment }))).toBe('nothing yet')
})
