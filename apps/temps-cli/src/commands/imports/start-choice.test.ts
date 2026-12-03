// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { registerImportsCommands } from './index.js'
import { startMessage } from './start-choice.js'
import { runWithApi } from '../../lib/mock-api.js'

const NOTICE = "Executing this import starts 'shop' in temps with 12 variable(s) copied from coolify."

function plan(): Record<string, unknown> {
  return {
    source: 'docker',
    project: { name: 'shop' },
    environment: { name: 'production' },
    deployment: { image: 'nginx:1', env_vars: [], git: null },
    metadata: { complexity: 'low', warnings: [] },
    summary: {
      headline: "Migrate 'shop' from Docker: 1 application",
      overall_risk: 'low',
      resource_counts: { services: 0, domains: 1, environment_variables: 12 },
      critical_warnings: [],
      manual_actions_required: [],
      unsupported_features: [],
    },
    services: [],
    domains: [],
    start_notice: NOTICE,
    not_imported: [
      {
        name: 'worker',
        workload_id: 'app-2',
        reason: 'An import creates one temps project with one application',
        how_to_move: "Run the import again, pick 'worker' and give it its own project name.",
      },
    ],
    excluded_domains: [
      {
        domain: 'worker.example.com',
        belongs_to: 'worker',
        reason: "It routes to 'worker', which this import does not create",
      },
      {
        domain: 'example.com',
        reason: 'Only its path(s) /api route to this workload',
        what_to_do: 'Keep the current path routing',
      },
    ],
  }
}

function result(status: string): Record<string, unknown> {
  return {
    session_id: 's1',
    status,
    project_id: 42,
    environment_id: 7,
    deployment_id: null,
    step_results: [
      {
        step_id: 'start-application',
        step_title: 'Start the imported application',
        success: true,
        skipped: true,
        message: 'Imported and not started, as requested.',
        created_resources: [],
        duration_seconds: 0,
      },
    ],
  }
}

function routes(status = 'completed') {
  return {
    'GET /imports/sources': [{ source: 'docker', name: 'Docker', available: true }],
    'POST /imports/discover': { workloads: [{ id: 'c1', name: 'shop' }] },
    'POST /imports/plan': {
      session_id: 's1',
      plan: plan(),
      validation: { overall_status: 'passed', results: [] },
      can_execute: true,
    },
    'GET /imports/s1': { session_id: 's1', plan: plan(), warnings: [], errors: [] },
    'POST /imports/execute': result(status),
  }
}

const RUN = ['migrate', 'run', '-s', 'docker', '-w', 'c1', '--project-name', 'shop', '--yes']
const EXECUTE = ['migrate', 'execute', '--session-id', 's1', '--project-name', 'shop', '--yes']

function executeBody(run: Awaited<ReturnType<typeof runWithApi>>): Record<string, unknown> {
  return run.bodies.find((b) => b.request === 'POST /imports/execute')?.body as Record<string, unknown>
}

function output(run: Awaited<ReturnType<typeof runWithApi>>): string {
  return `${run.stdout}\n${run.stderr}`
}

describe('migrate run/execute start choice', () => {
  for (const [name, argv] of [
    ['run', RUN],
    ['execute', EXECUTE],
  ] as const) {
    test(`${name} starts the application by default, and says so first`, async () => {
      const run = await runWithApi(registerImportsCommands, argv, routes())
      expect(run.error).toBeUndefined()
      expect(executeBody(run).start).toBe(true)
      expect(output(run)).toContain(NOTICE)
      expect(output(run)).toContain('--no-start')
      expect(output(run)).toContain('Import completed')
    })

    test(`${name} --no-start asks not to start it and reports it as not started`, async () => {
      const run = await runWithApi(registerImportsCommands, [...argv, '--no-start'], routes('imported-not-started'))
      expect(run.error).toBeUndefined()
      expect(executeBody(run).start).toBe(false)
      const text = output(run)
      expect(text).toContain('without starting it')
      expect(text).not.toContain(NOTICE)
      expect(text).toContain('Imported, not started')
      expect(text).not.toContain('verified as responding')
      expect(text).not.toContain('Import finished with status')
    })
  }

  test('execute warns even when the stored plan cannot be read', async () => {
    const run = await runWithApi(registerImportsCommands, EXECUTE, {
      ...routes(),
      'GET /imports/s1': Response.json({ title: 'Not Found' }, { status: 404 }),
    })
    expect(executeBody(run).start).toBe(true)
    expect(output(run)).toContain('runs in both places')
  })

  test('--no-start runs nothing on a server that would ignore it', async () => {
    const oldPlan = { ...plan(), start_notice: undefined }
    const run = await runWithApi(registerImportsCommands, [...RUN, '--no-start'], {
      ...routes(),
      'POST /imports/plan': {
        session_id: 's1',
        plan: oldPlan,
        validation: { overall_status: 'passed', results: [] },
        can_execute: true,
      },
    })
    expect(String(run.error)).toContain('Nothing was imported')
    expect(run.requests).not.toContain('POST /imports/execute')

    const execute = await runWithApi(registerImportsCommands, [...EXECUTE, '--no-start'], {
      ...routes(),
      'GET /imports/s1': Response.json({ title: 'Not Found' }, { status: 404 }),
    })
    expect(String(execute.error)).toContain('Nothing was imported')
    expect(execute.requests).not.toContain('POST /imports/execute')
  })

  test('--no-start is refused for Vercel, whose migration always deploys', async () => {
    const run = await runWithApi(registerImportsCommands, ['migrate', 'run', '-s', 'vercel', '--no-start'], routes())
    expect(String(run.error)).toContain('--no-start is not supported for Vercel')
    expect(run.requests).toEqual(['GET /imports/sources'])
  })

  test('a dry run is not reported as a running application', async () => {
    const run = await runWithApi(registerImportsCommands, [...EXECUTE, '--dry-run'], routes())
    expect(executeBody(run).dry_run).toBe(true)
    expect(output(run)).toContain('nothing was created')
    expect(output(run)).not.toContain('verified as responding')
  })

  test('the plan lists what it leaves out, by name', async () => {
    const run = await runWithApi(registerImportsCommands, ['migrate', 'plan', '-s', 'docker', '-w', 'c1'], routes())
    const text = output(run)
    expect(text).toContain('Not Imported (1)')
    expect(text).toContain('worker')
    expect(text).toContain('Run the import again')
    expect(text).toContain('Domains Left Out (2)')
    expect(text).toContain('worker.example.com')
    expect(text).toContain("It routes to 'worker'")
    expect(text).toContain('Keep the current path routing.')
    expect(text).toContain('--no-start')
  })
})

test('startMessage falls back to a general warning without a plan', () => {
  expect(startMessage(true, undefined)).toContain('runs in both places')
  expect(startMessage(true, { start_notice: NOTICE })).toBe(NOTICE)
  expect(startMessage(false, { start_notice: NOTICE })).toContain('automatic deploys are off')
})
