// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ProjectResponse } from '@/api/client'
import { describe, expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { MemoryRouter } from 'react-router'
import { ProjectCard, ProjectHealth } from './ProjectCard'

const project = {
  id: 1,
  name: 'Example',
  slug: 'example',
  preset: null,
  last_deployment: '2026-09-02T12:00:00Z',
} as unknown as ProjectResponse

describe('ProjectCard deployment state', () => {
  test('compact identity consumes the row space left by bounded actions', () => {
    const markup = renderToStaticMarkup(
      <MemoryRouter>
        <ProjectCard
          project={{
            ...project,
            name: 'A project name long enough to need the available row width',
          }}
          layout="compact"
        />
      </MemoryRouter>
    )

    expect(markup).toContain('flex min-w-0 flex-1 items-center gap-3')
    expect(markup).toContain('truncate font-semibold group-hover:underline')
    expect(markup).toContain('flex shrink-0 items-center gap-2')
  })

  test('in every layout the health goes under the name where both do not fit', () => {
    // Two statuses ("Up · this computer only") are wider than a dot. On a
    // phone they must not squeeze the name to nothing: the row wraps, and
    // the name truncates only against the whole line.
    for (const layout of ['wide', 'compact', 'dense'] as const) {
      const markup = renderToStaticMarkup(
        <MemoryRouter>
          <ProjectCard project={project} layout={layout} />
        </MemoryRouter>
      )
      const row =
        /<div data-row="name" class="([^"]*)"><span class="([^"]*)">Example<\/span>/.exec(
          markup
        )
      expect(row?.[1].split(' ')).toContain('flex-wrap')
      expect(row?.[2].split(' ')).toEqual(
        expect.arrayContaining(['min-w-0', 'max-w-full', 'truncate'])
      )
    }
  })

  test('compact card drops the traffic block and fixed height on phones', () => {
    const markup = renderToStaticMarkup(
      <MemoryRouter>
        <ProjectCard project={project} layout="compact" />
      </MemoryRouter>
    )

    // The traffic panel stays in the DOM for sm+ but is hidden below `sm`,
    // so a phone shows more than two cards per screen.
    expect(markup).toContain('max-sm:hidden')
    expect(markup).toContain('sm:min-h-44')
    expect(markup).not.toContain(' min-h-44 ')
  })

  test('does not repeat a slug that is identical to the project name', () => {
    const markup = renderToStaticMarkup(
      <MemoryRouter>
        <ProjectCard
          project={{ ...project, slug: project.name }}
          layout="compact"
        />
      </MemoryRouter>
    )

    expect(markup.match(/>Example</g)).toHaveLength(1)
  })

  for (const layout of ['compact', 'dense', 'wide'] as const) {
    test(`${layout} layout uses the latest deployment status`, () => {
      const markup = renderToStaticMarkup(
        <MemoryRouter>
          <ProjectCard
            project={project}
            layout={layout}
            latestDeploymentMedia={{ latest_attempt_status: 'failed' }}
          />
        </MemoryRouter>
      )

      expect(markup).toContain('Last attempt')
      expect(markup).not.toContain('>Deployed<')
    })
  }

  test('shows explicit loading and unavailable states for deployment metadata', () => {
    const loading = renderToStaticMarkup(
      <MemoryRouter>
        <ProjectCard project={project} latestDeploymentMediaLoading />
      </MemoryRouter>
    )
    const unavailable = renderToStaticMarkup(
      <MemoryRouter>
        <ProjectCard project={project} latestDeploymentMediaError />
      </MemoryRouter>
    )

    expect(loading).not.toContain('Last attempt')
    expect(unavailable).toContain('Unavailable')
    expect(unavailable).not.toContain('Last attempt')
  })

  test('shows persisted service-template identity and logo', () => {
    const serviceProject = {
      ...project,
      project_type: 'service',
      template_slug: 'keycloak',
      service_template_version: '1.0.0',
      service_template_image_url: '/templates/keycloak.svg',
    } as ProjectResponse
    const markup = renderToStaticMarkup(
      <MemoryRouter>
        <ProjectCard
          project={serviceProject}
          layout="compact"
          latestDeploymentMedia={{
            latest_attempt_status: 'deployed',
            url: 'https://keycloak.example.test',
          }}
        />
      </MemoryRouter>
    )

    expect(markup).toContain('Service template')
    expect(markup).toContain('Service template keycloak 1.0.0')
    expect(markup).toContain('src="/templates/keycloak.svg"')
  })
})

describe('ProjectCard in a dense list', () => {
  const render = (overrides: Partial<ProjectResponse>) =>
    renderToStaticMarkup(
      <MemoryRouter>
        <ProjectCard project={{ ...project, ...overrides }} layout="dense" />
      </MemoryRouter>
    )

  test('a monitored service is one row like the others, not a card', () => {
    const markup = render({
      source_type: 'external',
      hosting: 'external',
      last_deployment: null,
    } as Partial<ProjectResponse>)
    expect(markup).toContain('href="/projects/example"')
    expect(markup).not.toContain('rounded-xl border bg-card')
    expect(markup).toContain('Monitored')
    expect(markup).toContain('Runs outside Temps')
    expect(markup).not.toContain('Source upload')
  })

  test('a service that runs a plugin says so and asks its address for nothing', () => {
    const plugin = renderToStaticMarkup(
      <MemoryRouter>
        <ProjectCard
          project={{ ...project, is_plugin: true }}
          layout="dense"
          latestDeploymentMedia={{
            latest_attempt_status: 'deployed',
            url: 'https://plugin.example.test',
            screenshot_location: 'screenshots/plugin.png',
          }}
        />
      </MemoryRouter>
    )
    expect(plugin).toContain('>Plugin</')
    expect(plugin).toContain('data-plugin-mark')
    expect(plugin).not.toContain('<img')

    const ordinary = render({ is_plugin: false })
    expect(ordinary).not.toContain('>Plugin</')
    expect(ordinary).not.toContain('data-plugin-mark')
  })

  test('every row shows it opens its service', () => {
    expect(render({})).toContain('lucide-chevron-right')
  })
})

describe('ProjectHealth', () => {
  const up = {
    tone: 'healthy' as const,
    label: 'Up',
    detail: 'The app answers.',
  }

  test('an app that is up and reachable keeps its quiet dot', () => {
    const markup = renderToStaticMarkup(<ProjectHealth indicator={up} />)
    expect(markup).toContain('bg-emerald-500')
    expect(markup).toContain('<span class="sr-only">Up</span>')
    expect(markup).not.toContain('data-status')
  })

  test('up and not reachable are two statuses, each in its own colour', () => {
    const markup = renderToStaticMarkup(
      <ProjectHealth
        indicator={{
          ...up,
          reach: {
            tone: 'bad',
            label: 'not reachable',
            detail: 'shop.example.com has no DNS record.',
          },
        }}
      />
    )
    // The app's status keeps its green: a broken route is not a red "Down".
    expect(markup).toContain('bg-emerald-500')
    expect(markup).toContain('<span data-status="answers">Up</span>')
    expect(markup).toMatch(
      /<span data-status="reach" class="text-red-700[^"]*">not reachable<\/span>/
    )
    expect(markup).toContain(
      'title="Up · not reachable: The app answers. shop.example.com has no DNS record."'
    )
  })

  test('down and not reachable says both', () => {
    const markup = renderToStaticMarkup(
      <ProjectHealth
        indicator={{
          tone: 'down',
          label: 'Down',
          detail: 'The app does not answer.',
          reach: { tone: 'bad', label: 'not reachable', detail: 'No route.' },
        }}
      />
    )
    expect(markup).toContain('bg-red-500')
    expect(markup).toContain('<span data-status="answers">Down</span>')
    expect(markup).toContain('not reachable')
  })

  test('an app that only opens on this computer is said without alarm', () => {
    const markup = renderToStaticMarkup(
      <ProjectHealth
        indicator={{
          ...up,
          reach: {
            tone: 'idle',
            label: 'this computer only',
            detail: 'Add a domain to let others in.',
          },
        }}
      />
    )
    expect(markup).toMatch(
      /<span data-status="reach" class="text-muted-foreground">this computer only<\/span>/
    )
  })
})
