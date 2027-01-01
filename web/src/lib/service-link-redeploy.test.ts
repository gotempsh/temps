// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import type { DeploymentResponse, EnvironmentResponse } from '@/api/client'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { installBrowserWindow } from '@/test/dom'
import { approvalRequiredToast } from './approvals'
import {
  acceptsSourceArchive,
  canRedeployAnyInPlace,
  redeployAvailability,
  environmentsToRedeploy,
  notifyRedeploy,
  redeployCurrentDeployments,
  redeploySummary,
  serviceLinkRedeployMessage,
  toastRedeployAfterLinkChange,
  type RedeployApi,
} from './service-link-redeploy'

installBrowserWindow()

const env = (
  id: number,
  name: string,
  current: number | null,
  isPreview = false
): EnvironmentResponse =>
  ({
    id,
    name,
    current_deployment_id: current,
    is_preview: isPreview,
  }) as EnvironmentResponse

const deployment = (
  id: number,
  environmentId: number,
  extra: Partial<DeploymentResponse>
): DeploymentResponse =>
  ({ id, environment_id: environmentId, ...extra }) as DeploymentResponse

describe('environmentsToRedeploy', () => {
  test('keeps non-preview environments with a running deployment', () => {
    const targets = environmentsToRedeploy([
      env(1, 'production', 10),
      env(2, 'staging', null),
      env(3, 'feature-x', 30, true),
    ])
    expect(targets.map((e) => e.name)).toEqual(['production'])
    expect(environmentsToRedeploy(undefined)).toEqual([])
  })
})

describe('serviceLinkRedeployMessage', () => {
  test('explains when linked variables reach the app', () => {
    expect(
      serviceLinkRedeployMessage({ kind: 'linked', serviceName: 'pg-main' }, [
        { name: 'production' },
      ])
    ).toEqual({
      title: 'pg-main was linked',
      description:
        'Its connection variables reach your app on its next deployment. Redeploy production to apply the change now.',
    })
  })

  test('names the app when a page covers several', () => {
    const change = { serviceName: 'cache', appName: 'api' }
    expect(
      serviceLinkRedeployMessage({ ...change, kind: 'linked' }, []).title
    ).toBe('cache was linked to api')
    expect(
      serviceLinkRedeployMessage({ ...change, kind: 'unlinked' }, []).title
    ).toBe('cache was unlinked from api')
  })

  test('explains that unlinking also needs a redeploy and names every environment', () => {
    const { title, description } = serviceLinkRedeployMessage(
      { kind: 'unlinked', serviceName: 'cache' },
      [{ name: 'production' }, { name: 'staging' }]
    )
    expect(title).toBe('cache was unlinked')
    expect(description).toContain('stay in the running app')
    expect(description).toContain(
      'Redeploy 2 environments (production, staging)'
    )
  })
})

describe('redeployCurrentDeployments', () => {
  function fakeApi(deployments: Record<number, DeploymentResponse>) {
    const calls: Array<{ fn: string; options: unknown }> = []
    const record =
      (fn: string) =>
      async (options: unknown): Promise<{ data: unknown }> => {
        calls.push({ fn, options })
        return { data: {} }
      }
    const api = {
      getDeployment: async (options: { path: { deployment_id: number } }) => ({
        data: deployments[options.path.deployment_id],
      }),
      triggerProjectPipeline: record('git'),
      deployFromImage: record('image'),
      deployFromStatic: record('static'),
      rollbackToDeployment: record('rollback'),
    } as unknown as RedeployApi
    return { api, calls }
  }

  test('retries only failed environments after partial success', async () => {
    const { api, calls } = fakeApi({
      10: deployment(10, 1, { branch: 'main' }),
      20: deployment(20, 2, { branch: 'main' }),
    })
    const trigger = api.triggerProjectPipeline
    let fail = true
    api.triggerProjectPipeline = (async (
      options: Parameters<typeof trigger>[0]
    ) => {
      if (options?.body?.environment_id === 2 && fail)
        throw new Error('unavailable')
      return trigger(options)
    }) as typeof trigger
    const completed = new Set<number>()
    const environments = [env(1, 'production', 10), env(2, 'staging', 20)]
    const first = await redeployCurrentDeployments(
      1,
      'git',
      environments,
      api,
      completed
    )
    expect(first[1].failed).toBe('unavailable')
    expect(completed.has(1)).toBe(true)
    fail = false
    await redeployCurrentDeployments(1, 'git', environments, api, completed)
    expect(calls).toHaveLength(2)
    expect(completed.size).toBe(2)
  })

  test('rebuilds each environment from the source it is running', async () => {
    const { api, calls } = fakeApi({
      10: deployment(10, 1, { branch: 'main', commit_hash: 'abc123' }),
      20: deployment(20, 2, {
        metadata: {
          deploymentSourceType: 'docker_image',
          externalImageRef: 'registry.example/app:1',
          command: null,
          healthCheckPath: '/healthz',
        },
      } as Partial<DeploymentResponse>),
    })
    const outcomes = await redeployCurrentDeployments(
      7,
      'git',
      [env(1, 'production', 10), env(2, 'staging', 20)],
      api
    )
    expect(outcomes).toEqual([
      { environment: 'production', skipped: undefined },
      { environment: 'staging', skipped: undefined },
    ])
    expect(calls).toEqual([
      {
        fn: 'git',
        options: {
          path: { id: 7 },
          body: {
            branch: 'main',
            commit: 'abc123',
            tag: undefined,
            environment_id: 1,
          },
          throwOnError: true,
        },
      },
      {
        fn: 'image',
        options: {
          path: { project_id: 7, environment_id: 2 },
          body: {
            command: [],
            health_check_path: '/healthz',
            image_ref: 'registry.example/app:1',
          },
          throwOnError: true,
        },
      },
    ])
  })

  test('runs an uploaded image again from what the server stored', async () => {
    const uploaded = (id: number, environmentId: number, status: string) =>
      deployment(id, environmentId, {
        status,
        metadata: {
          deploymentSourceType: 'docker_image',
          externalImageRef: 'temps.internal/project-7/environment-1/upload-a',
          imageUploadedLocally: true,
          uploadedImageId: 'sha256:0f3c9a',
        },
      } as Partial<DeploymentResponse>)
    const { api, calls } = fakeApi({
      10: uploaded(10, 1, 'completed'),
      20: uploaded(20, 2, 'failed'),
    })
    const outcomes = await redeployCurrentDeployments(
      7,
      'git',
      [env(1, 'production', 10), env(2, 'staging', 20)],
      api
    )
    expect(calls).toEqual([
      {
        fn: 'rollback',
        options: {
          path: { project_id: 7, deployment_id: 10 },
          throwOnError: true,
        },
      },
    ])
    expect(outcomes).toEqual([
      { environment: 'production', skipped: undefined },
      {
        environment: 'staging',
        skipped: 'it runs an uploaded image; upload it again',
      },
    ])
  })

  test('reports deployments that cannot be rebuilt instead of failing', async () => {
    const { api, calls } = fakeApi({
      10: deployment(10, 1, {
        metadata: { deploymentSourceType: 'uploaded_source' },
      } as Partial<DeploymentResponse>),
    })
    const outcomes = await redeployCurrentDeployments(
      7,
      'uploaded_source',
      [env(1, 'production', 10)],
      api
    )
    expect(calls).toEqual([])
    expect(outcomes[0].skipped).toContain('uploaded archive')
    expect(redeploySummary(outcomes)).toEqual({
      started: 0,
      message:
        'production not redeployed: it was deployed from an uploaded archive; upload it again',
    })
  })
})

describe('a redeploy that waits for approval', () => {
  const held = {
    error_code: 'APPROVAL_REQUIRED',
    approval_request_id: 7,
    detail: 'held as request #7',
  }
  function apiHolding(): { api: RedeployApi; asked: number[] } {
    const asked: number[] = []
    const api = {
      getDeployment: async (options: { path: { deployment_id: number } }) => ({
        data: deployment(
          options.path.deployment_id,
          options.path.deployment_id / 10,
          { branch: 'main' }
        ),
      }),
      triggerProjectPipeline: async (options: {
        body: { environment_id: number }
      }) => {
        asked.push(options.body.environment_id)
        if (options.body.environment_id === 1) throw held
        return { data: {} }
      },
    } as unknown as RedeployApi
    return { api, asked }
  }
  function recorder() {
    const said: Array<[string, string, string?, string?]> = []
    return {
      said,
      notify: {
        info: (
          title: string,
          options: { description: string; action?: { label: string } }
        ) =>
          void said.push([
            'info',
            title,
            options.description,
            options.action?.label,
          ]),
        success: (message: string) => void said.push(['success', message]),
        warning: (message: string) => void said.push(['warning', message]),
      },
    }
  }

  test('is not a failure, and is not asked for again', async () => {
    const { api, asked } = apiHolding()
    const completed = new Set<number>()
    const environments = [env(1, 'production', 10), env(2, 'staging', 20)]
    const outcomes = await redeployCurrentDeployments(
      1,
      'git',
      environments,
      api,
      completed
    )
    expect(outcomes.some((outcome) => outcome.failed)).toBe(false)
    await redeployCurrentDeployments(1, 'git', environments, api, completed)
    expect(asked).toEqual([1, 2])

    const { said, notify } = recorder()
    notifyRedeploy(outcomes, notify)
    expect(said).toEqual([
      [
        'info',
        'Sent for approval',
        'Redeploying staging. production is redeployed once another administrator approves it (request #7)',
        'View requests',
      ],
    ])
  })

  test('does not hide the failure of another environment', () => {
    const { said, notify } = recorder()
    notifyRedeploy(
      [
        {
          environment: 'production',
          held: { requestId: 7, toast: approvalRequiredToast(held) },
        },
        { environment: 'staging', failed: 'unavailable' },
      ],
      notify
    )
    expect(said).toHaveLength(1)
    expect(said[0][0]).toBe('warning')
    expect(said[0][1]).toContain('staging redeploy failed: unavailable')
    expect(said[0][1]).toContain('production is redeployed once')
  })
})

describe('redeploySummary', () => {
  test('summarises started environments', () => {
    expect(
      redeploySummary([{ environment: 'production', skipped: undefined }])
    ).toEqual({ started: 1, message: 'Redeploying production' })
    expect(
      redeploySummary([
        { environment: 'production' },
        { environment: 'staging' },
      ]).message
    ).toBe('Redeploying 2 environments')
    expect(redeploySummary([]).message).toBe('Nothing to redeploy')
  })
})

describe('redeployAvailability', () => {
  const apiFor = (
    deployments: Record<number, DeploymentResponse>
  ): Pick<RedeployApi, 'getDeployment'> =>
    ({
      getDeployment: async ({ path }: { path: { deployment_id: number } }) => ({
        data: deployments[path.deployment_id],
      }),
    }) as unknown as Pick<RedeployApi, 'getDeployment'>
  const made = (
    id: number,
    envId: number,
    type: 'manual' | 'external' | 'uploaded_source'
  ) => deployment(id, envId, { metadata: { deploymentSourceType: type } })
  const two = [env(3, 'production', 31), env(4, 'staging', 41)]

  test.each(['manual', 'external'] as const)(
    'every deployment being %s means there is no source to rebuild or upload',
    async (type) => {
      const api = apiFor({ 31: made(31, 3, type), 41: made(41, 4, type) })
      expect(await redeployAvailability(7, 'git', two, api)).toBe('no-source')
    }
  )

  test('every deployment being an uploaded archive means upload again', async () => {
    const api = apiFor({
      31: made(31, 3, 'uploaded_source'),
      41: made(41, 4, 'uploaded_source'),
    })
    expect(await redeployAvailability(7, 'git', two, api)).toBe('upload')
  })

  // Neither can be rebuilt in place, so offering a deploy dialog for the
  // project's default source would deploy something else; the redeploy
  // reports each environment instead.
  test('a mix of archive and no-source deployments is left to the redeploy to report', async () => {
    const api = apiFor({
      31: made(31, 3, 'uploaded_source'),
      41: made(41, 4, 'manual'),
    })
    expect(await redeployAvailability(7, 'git', two, api)).toBe('no-source')
  })

  test('one redeployable deployment is enough', async () => {
    const api = apiFor({
      31: made(31, 3, 'manual'),
      41: deployment(41, 4, { branch: 'main', commit_hash: 'abc123' }),
    })
    expect(await redeployAvailability(7, 'git', two, api)).toBe('redeploy')
  })
})

describe('canRedeployAnyInPlace', () => {
  const apiFor = (
    deployments: Record<number, DeploymentResponse | 'fail'>
  ): Pick<RedeployApi, 'getDeployment'> =>
    ({
      getDeployment: async ({ path }: { path: { deployment_id: number } }) => {
        const found = deployments[path.deployment_id]
        if (found === 'fail' || found === undefined) throw new Error('boom')
        return { data: found }
      },
    }) as unknown as Pick<RedeployApi, 'getDeployment'>

  test('a manual project running an image can still be redeployed', async () => {
    const api = apiFor({
      31: deployment(31, 3, { metadata: { externalImageRef: 'app:1' } }),
    })
    expect(
      await canRedeployAnyInPlace(7, 'manual', [env(3, 'production', 31)], api)
    ).toBe(true)
  })

  test('a manual project running a Git ref can still be redeployed', async () => {
    const api = apiFor({
      31: deployment(31, 3, { branch: 'main', commit_hash: 'abc123' }),
    })
    expect(
      await canRedeployAnyInPlace(7, 'manual', [env(3, 'production', 31)], api)
    ).toBe(true)
  })

  test('an uploaded archive cannot be redeployed in place', async () => {
    const api = apiFor({ 31: deployment(31, 3, {}) })
    expect(
      await canRedeployAnyInPlace(
        7,
        'uploaded_source',
        [env(3, 'production', 31)],
        api
      )
    ).toBe(false)
  })

  test('a Git project whose live deployment is an uploaded archive cannot', async () => {
    const api = apiFor({
      31: deployment(31, 3, {
        metadata: { deploymentSourceType: 'uploaded_source' },
      }),
    })
    expect(
      await canRedeployAnyInPlace(7, 'git', [env(3, 'production', 31)], api)
    ).toBe(false)
  })

  // Nothing was uploaded for these, so "upload the source again" would send
  // the user to something they never used; the redeploy explains instead.
  test.each(['manual', 'external'] as const)(
    'a deployment with source type %s keeps the Redeploy action, which explains there is no source',
    async (made) => {
      const api = apiFor({
        31: deployment(31, 3, { metadata: { deploymentSourceType: made } }),
      })
      expect(
        await canRedeployAnyInPlace(7, 'git', [env(3, 'production', 31)], api)
      ).toBe(true)
    }
  )

  test('one redeployable environment is enough to offer the action', async () => {
    const api = apiFor({
      31: deployment(31, 3, {}),
      41: deployment(41, 4, { metadata: { externalImageRef: 'app:2' } }),
    })
    expect(
      await canRedeployAnyInPlace(
        7,
        'uploaded_source',
        [env(3, 'production', 31), env(4, 'staging', 41)],
        api
      )
    ).toBe(true)
  })

  test('a deployment that cannot be read does not withhold the action', async () => {
    const api = apiFor({ 31: 'fail' })
    expect(
      await canRedeployAnyInPlace(
        7,
        'uploaded_source',
        [env(3, 'production', 31)],
        api
      )
    ).toBe(true)
  })

  test('a stalled lookup does not hold back the answer', async () => {
    const api = {
      getDeployment: () => new Promise(() => {}),
    } as unknown as Pick<RedeployApi, 'getDeployment'>
    const started = Date.now()
    expect(
      await canRedeployAnyInPlace(
        7,
        'uploaded_source',
        [env(3, 'production', 31)],
        api,
        30
      )
    ).toBe(true)
    expect(Date.now() - started).toBeLessThan(1000)
  })

  test('answers once one environment is redeployable, without waiting for the rest, and cancels them', async () => {
    let cancelled = false
    const api = {
      getDeployment: ({
        path,
        signal,
      }: {
        path: { deployment_id: number }
        signal?: AbortSignal
      }) => {
        if (path.deployment_id === 41) {
          return Promise.resolve({
            data: deployment(41, 4, {
              metadata: { externalImageRef: 'app:2' },
            }),
          })
        }
        return new Promise((_, reject) => {
          signal?.addEventListener('abort', () => {
            cancelled = true
            reject(new Error('aborted'))
          })
        })
      },
    } as unknown as Pick<RedeployApi, 'getDeployment'>
    expect(
      await canRedeployAnyInPlace(
        7,
        'uploaded_source',
        [env(3, 'production', 31), env(4, 'staging', 41)],
        api,
        5000
      )
    ).toBe(true)
    expect(cancelled).toBe(true)
  })

  test('nothing to decide is not a reason to withhold it', async () => {
    expect(
      await canRedeployAnyInPlace(7, 'uploaded_source', [], apiFor({}))
    ).toBe(true)
  })
})

describe('serviceLinkRedeployMessage for a source that cannot be redeployed', () => {
  test('says to upload the source again instead of offering a redeploy', () => {
    const { description } = serviceLinkRedeployMessage(
      { kind: 'linked', serviceName: 'synthetic-db' },
      [{ name: 'production' }],
      false
    )
    expect(description).toContain('Upload the source again')
    expect(description).not.toContain('Redeploy production')
  })
})

describe('acceptsSourceArchive', () => {
  // Mirrors the server's `accepts_source_archive`, which refuses the upload.
  test('an uploaded-source project always takes an archive', () => {
    expect(
      acceptsSourceArchive({
        source_type: 'uploaded_source',
        allow_alternate_sources: false,
      })
    ).toBe(true)
  })

  test('any other project takes one only while Other sources is on', () => {
    for (const source_type of [
      'git',
      'docker_image',
      'static_files',
      'manual',
    ] as const) {
      expect(
        acceptsSourceArchive({ source_type, allow_alternate_sources: true })
      ).toBe(true)
      expect(
        acceptsSourceArchive({ source_type, allow_alternate_sources: false })
      ).toBe(false)
      // A project that predates the setting reads as off, as on the server.
      expect(
        acceptsSourceArchive({ source_type, allow_alternate_sources: null })
      ).toBe(false)
      expect(acceptsSourceArchive({ source_type })).toBe(false)
    }
  })

  test('a monitoring-only project never takes one', () => {
    expect(
      acceptsSourceArchive({
        source_type: 'external',
        allow_alternate_sources: true,
      })
    ).toBe(false)
  })
})

describe('serviceLinkRedeployMessage for an upload the project would refuse', () => {
  test('says to turn on Other sources before uploading again', () => {
    const { description } = serviceLinkRedeployMessage(
      { kind: 'linked', serviceName: 'synthetic-db' },
      [{ name: 'production' }],
      false,
      false
    )
    expect(description).toContain('Other sources')
    expect(description).toContain('ask an administrator')
    expect(description).not.toContain('Redeploy production')
  })
})

describe('toastRedeployAfterLinkChange', () => {
  const change = { kind: 'linked', serviceName: 'synthetic-db' } as const
  const notifier = () => {
    const info: { title: string; options: Record<string, unknown> }[] = []
    return {
      info,
      notify: {
        info: (title: string, options: Record<string, unknown>) =>
          info.push({ title, options }),
        success: () => {},
        warning: () => {},
        error: () => {},
      },
    }
  }

  test('an uploaded source gets a notice without a Redeploy action', async () => {
    const api = mockApi({
      'GET /projects/7/environments': () =>
        jsonResponse([env(3, 'production', 31)]),
      'GET /projects/7/deployments/31': () =>
        jsonResponse(deployment(31, 3, {})),
    })
    const { info, notify } = notifier()
    await toastRedeployAfterLinkChange(
      { id: 7, name: 'synthetic-api', source_type: 'uploaded_source' },
      change,
      notify as never
    )
    expect(info).toHaveLength(1)
    expect(info[0].options.action).toBeUndefined()
    expect(info[0].options.description).toContain('Upload the source again')
    api.restore()
  })

  test('a Git project with Other sources off is told to turn it on, not to upload', async () => {
    const api = mockApi({
      'GET /projects/7/environments': () =>
        jsonResponse([env(3, 'production', 31)]),
      'GET /projects/7/deployments/31': () =>
        jsonResponse(
          deployment(31, 3, {
            metadata: { deploymentSourceType: 'uploaded_source' },
          })
        ),
    })
    const { info, notify } = notifier()
    await toastRedeployAfterLinkChange(
      {
        id: 7,
        name: 'synthetic-api',
        source_type: 'git',
        allow_alternate_sources: false,
      },
      change,
      notify as never
    )
    expect(info).toHaveLength(1)
    expect(info[0].title).toBe('synthetic-api: turn on Other sources to apply')
    expect(info[0].options.action).toBeUndefined()
    expect(info[0].options.description).toContain('Other sources')
    api.restore()
  })

  test('a Git project still gets the Redeploy now action', async () => {
    const api = mockApi({
      'GET /projects/7/environments': () =>
        jsonResponse([env(3, 'production', 31)]),
      'GET /projects/7/deployments/31': () =>
        jsonResponse(
          deployment(31, 3, { branch: 'main', commit_hash: 'abc123' })
        ),
    })
    const { info, notify } = notifier()
    await toastRedeployAfterLinkChange(
      { id: 7, name: 'synthetic-api', source_type: 'git' },
      change,
      notify as never
    )
    expect(info[0].options.action).toMatchObject({ label: 'Redeploy now' })
    // Eligibility came from reading the live deployment, not from a failed read.
    expect(api.called('GET', '/projects/7/deployments/31')).toBe(true)
    api.restore()
  })

  test('a manual project running an image still gets the Redeploy now action', async () => {
    const api = mockApi({
      'GET /projects/7/environments': () =>
        jsonResponse([env(3, 'production', 31)]),
      'GET /projects/7/deployments/31': () =>
        jsonResponse(
          deployment(31, 3, { metadata: { externalImageRef: 'app:1' } })
        ),
    })
    const { info, notify } = notifier()
    await toastRedeployAfterLinkChange(
      { id: 7, name: 'synthetic-api', source_type: 'manual' },
      change,
      notify as never
    )
    expect(info[0].options.action).toMatchObject({ label: 'Redeploy now' })
    api.restore()
  })
})
