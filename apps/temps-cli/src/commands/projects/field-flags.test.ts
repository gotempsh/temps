// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { registerProjectsCommands } from './index.js'
import { runWithApi } from '../../lib/mock-api.js'

const project = {
  id: 7,
  slug: 'web',
  name: 'web',
  main_branch: 'main',
  directory: '.',
  preset: 'nextjs',
  repo_owner: 'acme',
  repo_name: 'web',
  git_provider_connection_id: null,
}
const lookup = { 'GET /projects/by-slug/web': project }

describe('projects request fields', () => {
  test('settings sends the extra settings without asking anything', async () => {
    const run = await runWithApi(
      registerProjectsCommands,
      ['projects', 'settings', '-p', 'web', '--shield-mode', 'log', '--preview-envs-on-demand', '--log-ingest-lines-per-sec', '500', '--json'],
      { ...lookup, 'POST /projects/7/settings': project },
      { stdin: '' },
    )
    expect(run.error).toBeUndefined()
    expect(run.bodies[0]?.body).toEqual({ shield_mode: 'log', preview_envs_on_demand: true, log_ingest_lines_per_sec: 500 })
  })

  test('update sends build settings and switches', async () => {
    const run = await runWithApi(
      registerProjectsCommands,
      ['projects', 'update', '-p', 'web', '--yes', '--build-command', 'bun run build', '--output-dir', 'dist', '--no-is-web-app', '--preset-config', '{"buildCommand":"bun run build"}', '--json'],
      { ...lookup, 'PUT /projects/7': project },
    )
    expect(run.error).toBeUndefined()
    expect(run.bodies[0]?.body).toMatchObject({
      name: 'web',
      build_command: 'bun run build',
      output_dir: 'dist',
      is_web_app: false,
      preset_config: { buildCommand: 'bun run build' },
    })
  })

  test('config sends deployment settings without asking anything', async () => {
    const run = await runWithApi(
      registerProjectsCommands,
      ['projects', 'config', '-p', 'web', '--exposed-port', '8080', '--build-location', 'node', '--health', '{"path":"/healthz"}', '--json'],
      { ...lookup, 'PATCH /projects/7/deployment-config': {} },
      { stdin: '' },
    )
    expect(run.error).toBeUndefined()
    expect(run.bodies[0]?.body).toEqual({ exposedPort: 8080, buildLocation: 'node', health: { path: '/healthz' } })
  })

  test('an invalid value fails before any request', async () => {
    const run = await runWithApi(registerProjectsCommands, ['projects', 'config', '-p', 'web', '--build-location', 'moon'], {})
    expect(run.error?.message).toMatch(/--build-location must be one of control_plane, node, ci/)
    expect(run.requests).toEqual([])
  })

  test('create sends the switches for the new service', async () => {
    const run = await runWithApi(
      registerProjectsCommands,
      ['projects', 'create', '--external', '--name', 'site', '--performance-metrics-enabled', '--expected-slug', 'site', '--yes'],
      { 'POST /projects': { id: 8, slug: 'site', name: 'site' } },
    )
    expect(run.error).toBeUndefined()
    expect(run.bodies[0]?.body).toMatchObject({ name: 'site', hosting: 'external', performance_metrics_enabled: true, expected_slug: 'site' })
  })

  test('create sends the managed services to set up with the project', async () => {
    const services = [{ name: 'shop-db', service_type: 'postgres', env_aliases: { DATABASE_URL: 'POSTGRES_URL' } }]
    const run = await runWithApi(
      registerProjectsCommands,
      ['projects', 'create', '--manual', '--name', 'shop', '--managed-services', JSON.stringify(services), '--yes'],
      { 'POST /projects': { id: 9, slug: 'shop', name: 'shop' } },
    )
    expect(run.error).toBeUndefined()
    expect(run.bodies[0]?.body).toMatchObject({ name: 'shop', managed_services: services })
  })
})

describe('projects git request fields', () => {
  test('sends sparse checkout and preset settings with the repository', async () => {
    const run = await runWithApi(
      registerProjectsCommands,
      ['projects', 'git', '-p', 'web', '--yes', '--pull-only-root-directory', '--preset-config', '{"outputDir":"out"}', '--json'],
      { ...lookup, 'POST /projects/7/git': project },
    )
    expect(run.error).toBeUndefined()
    expect(run.bodies.at(-1)?.body).toMatchObject({
      repo_owner: 'acme',
      repo_name: 'web',
      pull_only_root_directory: true,
      preset_config: { outputDir: 'out' },
    })
  })
})

describe('projects create --is-public-repo', () => {
  const presets = { presets: [{ slug: 'nixpacks-node' }, { slug: 'nextjs' }], total: 2 }

  test('creates the project from the clone URL without a git connection', async () => {
    const run = await runWithApi(
      registerProjectsCommands,
      ['projects', 'create', '-n', 'demo', '--repo', 'acme/web', '--branch', 'main', '--preset', 'nixpacks-node', '--is-public-repo', '-y'],
      { 'GET /presets': presets, 'POST /projects': project },
    )
    expect(run.error).toBeUndefined()
    expect(run.requests.some((r) => r.includes('git/connections') || r.includes('/git'))).toBe(false)
    expect(run.bodies.find((b) => b.request.startsWith('POST /projects'))?.body).toMatchObject({
      repo_owner: 'acme',
      repo_name: 'web',
      git_url: 'https://github.com/acme/web.git',
      is_public_repo: true,
      preset: 'nixpacks-node',
    })
  })

  test('without --branch it uses the default branch the repository reports', async () => {
    const run = await runWithApi(
      registerProjectsCommands,
      ['projects', 'create', '-n', 'demo', '--repo', 'acme/web', '--preset', 'nixpacks-node', '--is-public-repo', '-y'],
      { 'GET /presets': presets, 'GET /git/public/github/acme/web': { default_branch: 'master' }, 'POST /projects': project },
    )
    expect(run.error).toBeUndefined()
    expect(run.bodies.find((b) => b.request.startsWith('POST /projects'))?.body).toMatchObject({ main_branch: 'master' })
  })

  test('without --branch and no way to read the default, it asks for --branch instead of guessing', async () => {
    const run = await runWithApi(
      registerProjectsCommands,
      ['projects', 'create', '-n', 'demo', '--repo', 'acme/web', '--git-url', 'https://git.example.test/acme/web.git', '--preset', 'nixpacks-node', '--is-public-repo', '-y'],
      { 'GET /presets': presets },
    )
    expect(run.exitCode).toBe(1)
    expect(run.requests.some((r) => r.startsWith('POST /projects'))).toBe(false)
    expect(run.stderr + run.stdout).toContain('--branch')
  })

  test('the error for an unsupported host never prints credentials from the URL', async () => {
    const run = await runWithApi(
      registerProjectsCommands,
      ['projects', 'create', '-n', 'demo', '--repo', 'acme/web', '--git-url', 'https://user:secret-token@git.example.test/acme/web.git', '--preset', 'nixpacks-node', '--is-public-repo', '-y'],
      { 'GET /presets': presets },
    )
    expect(run.exitCode).toBe(1)
    expect(run.stderr + run.stdout).not.toContain('secret-token')
  })

  test('a --git-url for another repository than --repo is refused before any lookup', async () => {
    const run = await runWithApi(
      registerProjectsCommands,
      ['projects', 'create', '-n', 'demo', '--repo', 'acme/web', '--git-url', 'https://github.com/acme/fork.git', '--preset', 'nixpacks-node', '--is-public-repo', '-y'],
      { 'GET /presets': presets },
    )
    expect(run.exitCode).toBe(1)
    expect(run.requests.some((r) => r.startsWith('GET /git/public') || r.startsWith('POST'))).toBe(false)
    expect(run.stderr + run.stdout).toContain('--git-url')
  })

  test('a matching --git-url (any case, with .git) is accepted', async () => {
    const run = await runWithApi(
      registerProjectsCommands,
      ['projects', 'create', '-n', 'demo', '--repo', 'acme/web', '--branch', 'main', '--git-url', 'https://github.com/ACME/Web.git', '--preset', 'nixpacks-node', '--is-public-repo', '-y'],
      { 'GET /presets': presets, 'POST /projects': project },
    )
    expect(run.error).toBeUndefined()
    expect(run.bodies.find((b) => b.request.startsWith('POST /projects'))?.body).toMatchObject({ git_url: 'https://github.com/ACME/Web.git' })
  })

  test('rejects a preset the server does not list, naming the valid ones', async () => {
    const run = await runWithApi(
      registerProjectsCommands,
      ['projects', 'create', '-n', 'demo', '--repo', 'acme/web', '--preset', 'nodejs', '--is-public-repo', '-y'],
      { 'GET /presets': presets },
    )
    expect(run.exitCode).toBe(1)
    expect(run.requests).toEqual(['GET /presets'])
    expect(run.stderr + run.stdout).toContain('nixpacks-node')
  })
})

describe('projects git preset', () => {
  const presets = { presets: [{ slug: 'nixpacks-node' }], total: 1 }

  test('--yes keeps a null preset null instead of sending a made-up one', async () => {
    const run = await runWithApi(
      registerProjectsCommands,
      ['projects', 'git', '-p', 'web', '--yes', '--json'],
      { 'GET /projects/by-slug/web': { ...project, preset: null }, 'POST /projects/7/git': project },
    )
    expect(run.error).toBeUndefined()
    expect(run.bodies.at(-1)?.body).toMatchObject({ preset: null })
  })

  test('sends a preset the server lists and refuses one it does not', async () => {
    const ok = await runWithApi(
      registerProjectsCommands,
      ['projects', 'git', '-p', 'web', '--yes', '--preset', 'nixpacks-node', '--json'],
      { ...lookup, 'GET /presets': presets, 'POST /projects/7/git': project },
    )
    expect(ok.bodies.at(-1)?.body).toMatchObject({ preset: 'nixpacks-node' })

    const bad = await runWithApi(
      registerProjectsCommands,
      ['projects', 'git', '-p', 'web', '--yes', '--preset', 'docker', '--json'],
      { ...lookup, 'GET /presets': presets },
    )
    expect(bad.exitCode).toBe(1)
    expect(bad.requests.some((r) => r.startsWith('POST'))).toBe(false)
    expect(bad.stderr + bad.stdout).toContain('nixpacks-node')
  })
})
