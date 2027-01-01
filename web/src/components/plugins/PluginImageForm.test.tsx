// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, spyOn, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { renderToStaticMarkup } from 'react-dom/server'
import { MemoryRouter } from 'react-router'
import { toast } from 'sonner'
import { ALL_SERVICES_QUERY_KEY } from '@/hooks/useAllServices'
import { useAddPluginFromImage } from '@/hooks/usePlugins'
import { serverDatabasesQuery } from '@/lib/server-databases'
import type { PluginImageChoice } from '@/lib/add-plugin-navigation'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import {
  PluginImageFailure,
  PluginImageForm,
  PluginImageSteps,
} from './PluginImageForm'

installBrowserWindow()
afterEach(() => {
  cleanup()
  spyOn(toast, 'success').mockRestore()
})

const IMAGE = 'registry.example.com/acme/reports:1.2.0'

const markup = (node: React.ReactNode) =>
  renderToStaticMarkup(<MemoryRouter>{node}</MemoryRouter>)

test('nothing is shown about steps before the first run', () => {
  expect(
    markup(<PluginImageSteps at={null} running={false} failed={false} />)
  ).toBe('')
})

test('each step says whether it is done, running, failed or still to come', () => {
  const running = markup(<PluginImageSteps at="live" running failed={false} />)
  expect(running).toContain(
    'Create the service</span><span class="sr-only">: Done'
  )
  expect(running).toContain(
    'Deploy the image</span><span class="sr-only">: Done'
  )
  expect(running).toContain(
    'Wait until it is live</span><span class="sr-only">: In progress'
  )
  expect(running).toContain(
    'Add it as a plugin</span><span class="sr-only">: Not started'
  )

  const failed = markup(<PluginImageSteps at="live" running={false} failed />)
  expect(failed).toContain(
    'Wait until it is live</span><span class="sr-only">: Failed'
  )
  expect(failed).toContain(
    'Add it as a plugin</span><span class="sr-only">: Not started'
  )

  // Neither running nor failed: the last step finished as well.
  const finished = markup(
    <PluginImageSteps at="add" running={false} failed={false} />
  )
  expect(finished.match(/: Done/g)).toHaveLength(4)
})

test('a failure gives the reason and links the service that was kept', () => {
  const html = markup(
    <PluginImageFailure
      error={{
        title: 'The deployment did not become live',
        detail: 'It exited.',
      }}
      progress={{ projectSlug: 'reports' }}
    />
  )
  expect(html).toContain('It exited.')
  expect(html).toContain('href="/projects/reports"')
  expect(html).toContain('was created and is kept')
  // Nothing was created: there is nothing to link.
  expect(
    markup(<PluginImageFailure error={{ detail: 'Refused.' }} progress={{}} />)
  ).not.toContain('is kept')
})

function Harness({
  initial,
  onAdded,
  onCancel,
  onSensitiveError = () => false,
}: {
  initial?: PluginImageChoice
  onAdded: (name: string) => void
  onCancel: () => void
  onSensitiveError?: (error: unknown, retry: () => void) => boolean
}) {
  const flow = useAddPluginFromImage()
  return (
    <PluginImageForm
      configured
      initial={initial}
      flow={flow}
      onSensitiveError={onSensitiveError}
      onAdded={onAdded}
      onCancel={onCancel}
    />
  )
}

function renderForm(props: React.ComponentProps<typeof Harness>) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  const view = render(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <Harness {...props} />
      </MemoryRouter>
    </QueryClientProvider>
  )
  return Object.assign(view, { client })
}

/** Services of the installation, as the list answers them. */
const SERVICES = [
  { id: 4, name: 'main-cluster', service_type: 'postgres', status: 'running' },
  { id: 5, name: 'sessions', service_type: 'redis', status: 'running' },
  // Object storage is not a database a plugin is given.
  { id: 6, name: 'uploads', service_type: 's3', status: 'running' },
]

function temps({
  status = 'completed',
  refuseAdd = false,
  services = SERVICES as unknown[] | Response | (() => Response),
} = {}) {
  const sent: Record<string, unknown> = {}
  /** Every service asked for, in the order it was. */
  const projects: Array<Record<string, unknown>> = []
  const api = mockApi({
    'GET /external-services': () =>
      typeof services === 'function'
        ? services()
        : services instanceof Response
          ? services
          : jsonResponse(services),
    'GET /projects/by-slug/reports': () =>
      jsonResponse({ title: 'Not found' }, 404),
    'GET /projects/by-slug/audit': () =>
      jsonResponse({ title: 'Not found' }, 404),
    'POST /projects': async (request) => {
      sent.project = await request.json()
      projects.push(sent.project as Record<string, unknown>)
      return jsonResponse({ id: 7, name: 'reports', slug: 'reports' }, 201)
    },
    'GET /projects/7/environments': () =>
      jsonResponse([{ id: 9, name: 'production' }]),
    'POST /projects/7/environments/9/deploy/image': async (request) => {
      sent.deploy = await request.json()
      return jsonResponse({ id: 42, slug: 'deploy-42', project_id: 7 }, 202)
    },
    'GET /projects/7/deployments/42': () => jsonResponse({ id: 42, status }),
    'POST /x/plugins/services/reserve': () =>
      jsonResponse({ project_id: 7, message: 'Set aside.' }),
    'POST /x/plugins/services': () =>
      refuseAdd
        ? jsonResponse(
            { title: 'Not a plugin', detail: 'The service did not answer.' },
            400
          )
        : jsonResponse(
            {
              name: 'reports',
              version: '1.2.0',
              project_id: 7,
              environment_id: 9,
            },
            201
          ),
  })
  return { api, sent, projects }
}

test('one click creates the service, deploys the image and adds the plugin', async () => {
  const announced = spyOn(toast, 'success').mockImplementation(() => 'id')
  const { api, sent } = temps()
  const added: string[] = []
  let closed = 0
  const view = renderForm({
    onAdded: (name) => added.push(name),
    onCancel: () => closed++,
  })

  fireEvent.change(view.getByLabelText('Image'), { target: { value: IMAGE } })
  // The service is named after the image; nothing else has to be typed.
  expect((view.getByLabelText('Service name') as HTMLInputElement).value).toBe(
    'reports'
  )
  expect((view.getByLabelText('Port') as HTMLInputElement).value).toBe('8080')
  expect(view.getByText(/A tag can be moved to other content/)).toBeTruthy()
  expect(view.getByText(`temps plugin add --image ${IMAGE}`)).toBeTruthy()

  fireEvent.click(view.getByRole('button', { name: 'Add plugin' }))
  await waitFor(() => expect(added).toEqual(['reports']))

  expect(sent.project).toMatchObject({ name: 'reports', exposed_port: 8080 })
  expect(sent.deploy).toEqual({
    image_ref: IMAGE,
    health_check_path: '/health',
  })
  expect(api.called('POST', '/x/plugins/services')).toBe(true)
  // Adding is not cancelling: where to go next is the page's choice.
  expect(closed).toBe(0)
  expect(announced).toHaveBeenCalledTimes(1)
  api.restore()
})

test('the command for a terminal adds the service the form would', () => {
  const view = renderForm({ onAdded: () => {}, onCancel: () => {} })
  fireEvent.change(view.getByLabelText('Image'), { target: { value: IMAGE } })
  fireEvent.change(view.getByLabelText('Service name'), {
    target: { value: 'audit' },
  })
  fireEvent.change(view.getByLabelText('Port'), { target: { value: '3000' } })

  const command = `temps plugin add --image ${IMAGE} --name audit --port 3000`
  expect(view.getByText(command)).toBeTruthy()
  expect(
    view
      .getByRole('button', { name: 'Copy command' })
      .closest('div')
      ?.querySelector('code')?.textContent
  ).toBe(command)
})

test('a listing fills in its image and names the service after the plugin', async () => {
  const { api, sent } = temps()
  const added: string[] = []
  const digest = `registry.example.com/acme/reports-plugin@sha256:${'a'.repeat(64)}`
  const view = renderForm({
    initial: { image: digest, name: 'reports' },
    onAdded: (name) => added.push(name),
    onCancel: () => {},
  })
  expect((view.getByLabelText('Image') as HTMLInputElement).value).toBe(digest)
  expect((view.getByLabelText('Service name') as HTMLInputElement).value).toBe(
    'reports'
  )
  // Named by digest: there is no tag to warn about.
  expect(view.queryByText(/A tag can be moved/)).toBeNull()

  fireEvent.click(view.getByRole('button', { name: 'Add plugin' }))
  await waitFor(() => expect(added).toEqual(['reports']))
  expect(sent.deploy).toMatchObject({ image_ref: digest })
  api.restore()
})

test('a name typed by hand is kept when the image changes', () => {
  const view = renderForm({ onAdded: () => {}, onCancel: () => {} })
  fireEvent.change(view.getByLabelText('Image'), { target: { value: IMAGE } })
  fireEvent.change(view.getByLabelText('Service name'), {
    target: { value: 'audit' },
  })
  fireEvent.change(view.getByLabelText('Image'), {
    target: { value: 'registry.example.com/acme/other:2.0.0' },
  })
  expect((view.getByLabelText('Service name') as HTMLInputElement).value).toBe(
    'audit'
  )
})

test('nothing is sent for an image, a name or a port that cannot be one', async () => {
  const { api } = temps()
  const view = renderForm({ onAdded: () => {}, onCancel: () => {} })
  fireEvent.click(view.getByRole('button', { name: 'Add plugin' }))
  await view.findByText("Enter the plugin's image.")
  await view.findByText('Name the service the plugin runs as.')

  fireEvent.change(view.getByLabelText('Image'), {
    target: { value: 'two words' },
  })
  fireEvent.change(view.getByLabelText('Service name'), {
    target: { value: 'Not A Slug' },
  })
  fireEvent.change(view.getByLabelText('Port'), { target: { value: '70000' } })
  fireEvent.click(view.getByRole('button', { name: 'Add plugin' }))
  await view.findByText('An image reference has no spaces.')
  await view.findByText('Use lowercase letters, digits and hyphens.')
  await view.findByText('A port is between 1 and 65535.')
  expect(api.calls).toEqual([])
  api.restore()
})

test('a step that fails is shown where it failed, with the service kept and a way to try again', async () => {
  const { api } = temps({ status: 'failed' })
  const added: string[] = []
  const view = renderForm({
    onAdded: (name) => added.push(name),
    onCancel: () => {},
  })
  fireEvent.change(view.getByLabelText('Image'), { target: { value: IMAGE } })
  fireEvent.click(view.getByRole('button', { name: 'Add plugin' }))

  await view.findByText(/Deployment 42 of reports ended as failed/)
  expect(view.getByRole('button', { name: 'Try again' })).toBeTruthy()
  expect(view.getByRole('link', { name: 'reports' }).getAttribute('href')).toBe(
    '/projects/reports'
  )
  const progress = view.getByRole('status', { name: 'Progress' })
  expect(progress.textContent).toContain('Wait until it is live: Failed')
  expect(progress.textContent).toContain('Add it as a plugin: Not started')
  expect(added).toEqual([])
  expect(api.called('POST', '/x/plugins/services')).toBe(false)
  api.restore()
})

test('a verification request is handed on with a retry that only repeats the last step', async () => {
  const { api } = temps({ refuseAdd: true })
  const handed: Array<() => void> = []
  const view = renderForm({
    onAdded: () => {},
    onCancel: () => {},
    onSensitiveError: (_error, retry) => {
      handed.push(retry)
      return true
    },
  })
  fireEvent.change(view.getByLabelText('Image'), { target: { value: IMAGE } })
  fireEvent.click(view.getByRole('button', { name: 'Add plugin' }))
  await waitFor(() => expect(handed).toHaveLength(1))
  await view.findByText('The service did not answer.')

  const before = api.calls.length
  handed[0]()
  await waitFor(() => expect(handed).toHaveLength(2))
  const repeated = api.calls.slice(before)
  expect(repeated).toEqual([{ method: 'POST', path: '/x/plugins/services' }])
  api.restore()
})

test('the terminal command has its own row, with only a copy button beside it', async () => {
  const digest = `registry.example.com/acme/reports:1.2.0@sha256:${'ab'.repeat(32)}`
  const view = renderForm({
    initial: { image: digest, name: 'audit' },
    onAdded: () => {},
    onCancel: () => {},
  })

  const command = `temps plugin add --image ${digest} --name audit`
  const code = await view.findByText(command)
  expect(code.parentElement?.textContent).toBe(command)
  // One long word, so it breaks anywhere instead of leaving the page.
  expect(code.className).toContain('break-all')
  expect(
    code.parentElement?.contains(
      view.getByRole('button', { name: 'Copy command' })
    )
  ).toBe(true)
})

test('a plugin is given a database with its service, and the command says the same', async () => {
  const { api, sent } = temps()
  const added: string[] = []
  const view = renderForm({
    onAdded: (name) => added.push(name),
    onCancel: () => {},
  })
  fireEvent.change(view.getByLabelText('Image'), { target: { value: IMAGE } })
  // Nothing is created for a plugin that was not given one.
  expect(
    (view.getByRole('radio', { name: 'None' }) as HTMLButtonElement).dataset
      .state
  ).toBe('checked')

  fireEvent.click(view.getByRole('radio', { name: 'PostgreSQL' }))
  expect(view.getAllByText(/Created as reports-db and linked/)).toHaveLength(4)
  expect(
    view.getByText(`temps plugin add --image ${IMAGE} --database postgres`)
  ).toBeTruthy()
  // The installation's services are listed only when one of them is asked for.
  expect(api.called('GET', '/external-services')).toBe(false)

  fireEvent.click(view.getByRole('button', { name: 'Add plugin' }))
  await waitFor(() => expect(added).toEqual(['reports']))
  expect(sent.project).toMatchObject({
    name: 'reports',
    managed_services: [{ name: 'reports-db', service_type: 'postgres' }],
  })
  expect(view.getByRole('status').textContent).toContain(
    'Create the service and its database: Done'
  )
  api.restore()
})

test('a plugin can be linked to a service that already exists', async () => {
  const { api, sent } = temps()
  const added: string[] = []
  const view = renderForm({
    onAdded: (name) => added.push(name),
    onCancel: () => {},
  })
  fireEvent.change(view.getByLabelText('Image'), { target: { value: IMAGE } })
  fireEvent.click(view.getByRole('radio', { name: 'An existing service' }))

  const cluster = await view.findByRole('radio', { name: 'main-cluster' })
  expect(view.getByRole('radio', { name: 'sessions' })).toBeTruthy()
  expect(view.queryByRole('radio', { name: 'uploads' })).toBeNull()

  // Not chosen yet: nothing is created for a link to nothing.
  fireEvent.click(view.getByRole('button', { name: 'Add plugin' }))
  await view.findByText('Choose the service the plugin is linked to.')
  expect(api.called('POST', '/projects')).toBe(false)

  fireEvent.click(cluster)
  expect(
    view.queryByText('Choose the service the plugin is linked to.')
  ).toBeNull()
  expect(
    view.getByText(`temps plugin add --image ${IMAGE} --database-service 4`)
  ).toBeTruthy()
  fireEvent.click(view.getByRole('button', { name: 'Add plugin' }))
  await waitFor(() => expect(added).toEqual(['reports']))
  expect(sent.project).toMatchObject({ storage_service_ids: [4] })
  expect(sent.project).not.toHaveProperty('managed_services')
  expect(view.getByRole('status').textContent).toContain(
    'Create the service and link its database: Done'
  )
  api.restore()
})

test('services that cannot be listed say so and can be asked for again', async () => {
  const { api } = temps({
    services: jsonResponse({ title: 'Unavailable' }, 503),
  })
  const view = renderForm({ onAdded: () => {}, onCancel: () => {} })
  fireEvent.click(view.getByRole('radio', { name: 'An existing service' }))

  await view.findByText('The services could not be listed.')
  const before = api.calls.length
  fireEvent.click(view.getByRole('button', { name: 'Retry' }))
  await waitFor(() => expect(api.calls.length).toBeGreaterThan(before))
  api.restore()
})

test('an installation without a database service says to create one with the plugin', async () => {
  const { api } = temps({ services: [SERVICES[2]] })
  const view = renderForm({ onAdded: () => {}, onCancel: () => {} })
  fireEvent.click(view.getByRole('radio', { name: 'An existing service' }))
  await view.findByText(
    /No PostgreSQL, MariaDB, MongoDB or Redis service exists yet/
  )
  api.restore()
})

test('once the service exists its database is the one it was created with', async () => {
  const { api } = temps({ status: 'failed' })
  const view = renderForm({ onAdded: () => {}, onCancel: () => {} })
  fireEvent.change(view.getByLabelText('Image'), { target: { value: IMAGE } })
  fireEvent.click(view.getByRole('radio', { name: 'Redis' }))
  fireEvent.click(view.getByRole('button', { name: 'Add plugin' }))

  await view.findByRole('button', { name: 'Try again' })
  await view.findByText(/The service was created with this choice/)
  for (const radio of view.getAllByRole('radio'))
    expect((radio as HTMLButtonElement).disabled).toBe(true)
  // The rest of the form is still there to correct.
  expect((view.getByLabelText('Image') as HTMLInputElement).disabled).toBe(
    false
  )
  api.restore()
})

test('another service name is another service, created with the database chosen for it', async () => {
  const { api, projects } = temps({ status: 'failed' })
  const view = renderForm({ onAdded: () => {}, onCancel: () => {} })
  fireEvent.change(view.getByLabelText('Image'), { target: { value: IMAGE } })
  fireEvent.click(view.getByRole('radio', { name: 'An existing service' }))
  fireEvent.click(await view.findByRole('radio', { name: 'main-cluster' }))
  fireEvent.click(view.getByRole('button', { name: 'Add plugin' }))
  await view.findByText(/The service was created with this choice/)
  expect(projects).toHaveLength(1)
  expect(projects[0]).toMatchObject({
    name: 'reports',
    storage_service_ids: [4],
  })

  // The service that was made keeps its database; the one now named has none
  // yet, and is not given the other's without being asked.
  fireEvent.change(view.getByLabelText('Service name'), {
    target: { value: 'audit' },
  })
  expect(
    view.queryByText(/The service was created with this choice/)
  ).toBeNull()
  for (const radio of view.getAllByRole('radio'))
    expect((radio as HTMLButtonElement).disabled).toBe(false)
  fireEvent.click(view.getByRole('radio', { name: 'None' }))
  expect(
    view.getByText(`temps plugin add --image ${IMAGE} --name audit`)
  ).toBeTruthy()

  fireEvent.click(view.getByRole('button', { name: 'Try again' }))
  await waitFor(() => expect(projects).toHaveLength(2))
  expect(projects[1]).toMatchObject({ name: 'audit' })
  expect(projects[1]).not.toHaveProperty('storage_service_ids')
  expect(projects[1]).not.toHaveProperty('managed_services')
  // It exists now, with that choice.
  await view.findByText(/The service was created with this choice/)
  expect(view.getByRole('status').textContent).toContain(
    'Create the service: Done'
  )

  api.restore()
})

test('the name of the service that was created is that service again, with its database', async () => {
  const { api, projects } = temps({ status: 'failed' })
  const view = renderForm({ onAdded: () => {}, onCancel: () => {} })
  const checked = (name: string) =>
    (view.getByRole('radio', { name }) as HTMLButtonElement).dataset.state ===
    'checked'
  const deployments = () =>
    api.calls.filter(({ path }) => path.endsWith('/deploy/image')).length
  fireEvent.change(view.getByLabelText('Image'), { target: { value: IMAGE } })
  fireEvent.click(view.getByRole('radio', { name: 'PostgreSQL' }))
  fireEvent.click(view.getByRole('button', { name: 'Add plugin' }))
  await view.findByText(/The service was created with this choice/)

  // Another service is named, and given no database.
  fireEvent.change(view.getByLabelText('Service name'), {
    target: { value: 'audit' },
  })
  fireEvent.click(view.getByRole('radio', { name: 'None' }))
  // What the last run did is not rewritten by what is chosen for the next.
  expect(view.getByRole('status').textContent).toContain(
    'Create the service and its database: Done'
  )

  // The first name again: the service that exists has PostgreSQL, whatever
  // was chosen for the other since, and trying again goes on with it.
  fireEvent.change(view.getByLabelText('Service name'), {
    target: { value: 'reports' },
  })
  expect(checked('PostgreSQL')).toBe(true)
  expect(checked('None')).toBe(false)
  expect(
    view.getByText(/The service was created with this choice/)
  ).toBeTruthy()
  // The command for a terminal goes on with the service too: the one that
  // creates it with its database would stop at a service that exists.
  expect(
    view.getByText(
      `temps plugin add --image ${IMAGE} --project 7 --name reports`
    )
  ).toBeTruthy()
  expect(view.queryByText(/--database postgres/)).toBeNull()
  const before = deployments()
  fireEvent.click(view.getByRole('button', { name: 'Try again' }))
  await waitFor(() => expect(deployments()).toBe(before + 1))
  await view.findByRole('button', { name: 'Try again' })
  expect(view.queryByText(/The service has another database/)).toBeNull()
  expect(projects).toHaveLength(1)

  // And the other name is still the choice made for it.
  fireEvent.change(view.getByLabelText('Service name'), {
    target: { value: 'audit' },
  })
  expect(checked('None')).toBe(true)
  expect(
    (view.getByRole('radio', { name: 'None' }) as HTMLButtonElement).disabled
  ).toBe(false)
  api.restore()
})

test('a choice made for the next service does not rewrite the steps of the last run', async () => {
  const { api } = temps({ status: 'failed' })
  const view = renderForm({ onAdded: () => {}, onCancel: () => {} })
  fireEvent.change(view.getByLabelText('Image'), { target: { value: IMAGE } })
  fireEvent.click(view.getByRole('button', { name: 'Add plugin' }))
  await view.findByRole('button', { name: 'Try again' })
  expect(view.getByRole('status').textContent).toContain(
    'Create the service: Done'
  )

  fireEvent.change(view.getByLabelText('Service name'), {
    target: { value: 'audit' },
  })
  fireEvent.click(view.getByRole('radio', { name: 'PostgreSQL' }))
  // No database was made: the run that is shown created a service without.
  expect(view.getByRole('status').textContent).toContain(
    'Create the service: Done'
  )
  expect(view.getByRole('status').textContent).not.toContain('its database')
  api.restore()
})

test('a service that has its database is tried again without the services being listed', async () => {
  let fail = false
  const { api, projects } = temps({
    refuseAdd: true,
    services: () =>
      fail
        ? jsonResponse({ title: 'Unavailable' }, 503)
        : jsonResponse(SERVICES),
  })
  const adds = () =>
    api.calls.filter(
      ({ method, path }) => method === 'POST' && path === '/x/plugins/services'
    ).length
  const view = renderForm({ onAdded: () => {}, onCancel: () => {} })
  fireEvent.change(view.getByLabelText('Image'), { target: { value: IMAGE } })
  fireEvent.click(view.getByRole('radio', { name: 'An existing service' }))
  fireEvent.click(await view.findByRole('radio', { name: 'main-cluster' }))
  fireEvent.click(view.getByRole('button', { name: 'Add plugin' }))
  // Created, linked and deployed: only adding it as a plugin is left.
  await view.findByRole('button', { name: 'Try again' })
  expect(adds()).toBe(1)
  expect(projects[0]).toMatchObject({ storage_service_ids: [4] })

  // The services cannot be listed any more and what was read of them is
  // gone, which a service that is linked already does not need: they are
  // not asked for again.
  fail = true
  const listings = () =>
    api.calls.filter(({ path }) => path === '/external-services').length
  const listed = listings()
  view.client.removeQueries({ queryKey: ['external-services'] })
  const cluster = view.getByRole('radio', { name: 'main-cluster' })
  expect((cluster as HTMLButtonElement).dataset.state).toBe('checked')
  expect((cluster as HTMLButtonElement).disabled).toBe(true)
  expect(view.queryByText('The services could not be listed.')).toBeNull()
  // Linking is done with the service: the command only deploys to it.
  expect(
    view.getByText(
      `temps plugin add --image ${IMAGE} --project 7 --name reports`
    )
  ).toBeTruthy()
  expect(view.queryByText(/--database-service/)).toBeNull()

  fireEvent.click(view.getByRole('button', { name: 'Try again' }))
  await waitFor(() => expect(adds()).toBe(2))
  expect(view.queryByText(/No service is chosen/)).toBeNull()
  expect(projects).toHaveLength(1)
  expect(listings()).toBe(listed)
  api.restore()
})

test('the command for a service whose deployment failed sets the port that was corrected', async () => {
  // The image listens on 9090, not on the 8080 the service was created
  // with: its deployment fails.
  const { api } = temps({ status: 'failed' })
  const view = renderForm({ onAdded: () => {}, onCancel: () => {} })
  fireEvent.change(view.getByLabelText('Image'), { target: { value: IMAGE } })
  fireEvent.click(view.getByRole('button', { name: 'Add plugin' }))
  await view.findByRole('button', { name: 'Try again' })
  // The service is named with its id: on another server that id is
  // another service, which the command refuses by its name.
  expect(
    view.getByText(
      `temps plugin add --image ${IMAGE} --project 7 --name reports`
    )
  ).toBeTruthy()
  // A deployment that failed is not continued with: nothing says it is.
  expect(view.queryByText(/Try again continues with deployment/)).toBeNull()

  // Try again would set the service to the corrected port before it
  // deploys, and so does the command.
  fireEvent.change(view.getByLabelText('Port'), { target: { value: '9090' } })
  expect(
    view.getByText(
      `temps plugin add --image ${IMAGE} --project 7 --name reports --port 9090`
    )
  ).toBeTruthy()
  fireEvent.change(view.getByLabelText('Port'), { target: { value: '8080' } })
  expect(
    view.getByText(
      `temps plugin add --image ${IMAGE} --project 7 --name reports`
    )
  ).toBeTruthy()
  api.restore()
})

test('the command is said to deploy again while a deployment can be continued with', async () => {
  // The image is live: only adding the service as a plugin was refused.
  const { api } = temps({ refuseAdd: true })
  const view = renderForm({ onAdded: () => {}, onCancel: () => {} })
  fireEvent.change(view.getByLabelText('Image'), { target: { value: IMAGE } })
  expect(view.queryByText(/This command deploys the image again/)).toBeNull()
  fireEvent.click(view.getByRole('button', { name: 'Add plugin' }))
  await view.findByRole('button', { name: 'Try again' })
  const said =
    'This command deploys the image again. Try again continues with deployment 42.'
  expect(view.getByText(said)).toBeTruthy()

  // Another port or another image is another deployment from the form
  // too: there is none to continue with.
  fireEvent.change(view.getByLabelText('Port'), { target: { value: '9090' } })
  expect(view.queryByText(said)).toBeNull()
  fireEvent.change(view.getByLabelText('Port'), { target: { value: '8080' } })
  expect(view.getByText(said)).toBeTruthy()
  fireEvent.change(view.getByLabelText('Image'), {
    target: { value: `${IMAGE}-rc1` },
  })
  expect(view.queryByText(said)).toBeNull()
  api.restore()
})

test('a service chosen before is not linked once the choice was changed', async () => {
  let listed = 0
  const { api } = temps({
    // Listed once, then not again.
    services: () =>
      ++listed === 1
        ? jsonResponse(SERVICES)
        : jsonResponse({ title: 'Unavailable' }, 503),
  })
  const view = renderForm({ onAdded: () => {}, onCancel: () => {} })
  fireEvent.change(view.getByLabelText('Image'), { target: { value: IMAGE } })
  fireEvent.click(view.getByRole('radio', { name: 'An existing service' }))
  fireEvent.click(await view.findByRole('radio', { name: 'main-cluster' }))
  expect(
    view.getByText(`temps plugin add --image ${IMAGE} --database-service 4`)
  ).toBeTruthy()

  fireEvent.click(view.getByRole('radio', { name: 'None' }))
  fireEvent.click(view.getByRole('radio', { name: 'An existing service' }))
  await view.findByText('The services could not be listed.')
  // Nothing is shown as chosen, so nothing is: not in the command, and not
  // in what Add plugin sends.
  expect(view.queryByRole('radio', { name: 'main-cluster' })).toBeNull()
  expect(view.getByText(`temps plugin add --image ${IMAGE}`)).toBeTruthy()
  fireEvent.click(view.getByRole('button', { name: 'Add plugin' }))
  await view.findByText(/No service is chosen while they cannot be listed/)
  expect(api.called('POST', '/projects')).toBe(false)
  expect(api.called('GET', '/projects/by-slug/reports')).toBe(false)
  api.restore()
})

test("a database made with the service is read again by what lists the server's databases", async () => {
  const { api } = temps({ status: 'failed' })
  const view = renderForm({ onAdded: () => {}, onCancel: () => {} })
  // What the sidebar's Server row and the pages that link databases read.
  const lists = [serverDatabasesQuery().queryKey, ALL_SERVICES_QUERY_KEY]
  for (const key of lists) view.client.setQueryData(key, [])
  const stale = () =>
    lists.map((key) => view.client.getQueryState(key)?.isInvalidated)

  // Nothing is made for a plugin without a database: nothing is read again.
  fireEvent.change(view.getByLabelText('Image'), { target: { value: IMAGE } })
  fireEvent.click(view.getByRole('button', { name: 'Add plugin' }))
  await view.findByRole('button', { name: 'Try again' })
  expect(stale()).toEqual([false, false])

  // Made with another service, it is there although the deployment failed.
  fireEvent.change(view.getByLabelText('Service name'), {
    target: { value: 'audit' },
  })
  fireEvent.click(view.getByRole('radio', { name: 'PostgreSQL' }))
  fireEvent.click(view.getByRole('button', { name: 'Try again' }))
  await waitFor(() => expect(stale()).toEqual([true, true]))
  api.restore()
})

test('the names of services break where the screen ends', () => {
  const view = renderForm({ onAdded: () => {}, onCancel: () => {} })
  // The rule is inherited by the names and the descriptions under them.
  expect(
    view.getByRole('radiogroup', { name: 'Database' }).closest('fieldset')
      ?.className
  ).toContain('[overflow-wrap:anywhere]')
})

test('choosing an existing service again starts with none of them chosen', async () => {
  const { api } = temps()
  const view = renderForm({ onAdded: () => {}, onCancel: () => {} })
  fireEvent.change(view.getByLabelText('Image'), { target: { value: IMAGE } })
  fireEvent.click(view.getByRole('radio', { name: 'An existing service' }))
  fireEvent.click(await view.findByRole('radio', { name: 'main-cluster' }))

  fireEvent.click(view.getByRole('radio', { name: 'None' }))
  fireEvent.click(view.getByRole('radio', { name: 'An existing service' }))
  const cluster = await view.findByRole('radio', { name: 'main-cluster' })
  expect((cluster as HTMLButtonElement).dataset.state).toBe('unchecked')
  expect(view.getByText(`temps plugin add --image ${IMAGE}`)).toBeTruthy()
  fireEvent.click(view.getByRole('button', { name: 'Add plugin' }))
  await view.findByText('Choose the service the plugin is linked to.')
  expect(api.called('POST', '/projects')).toBe(false)
  api.restore()
})

test('a list that cannot be read again links nothing until it is read and shows the choice', async () => {
  let fail = false
  const { api, projects } = temps({
    services: () =>
      fail
        ? jsonResponse({ title: 'Unavailable' }, 503)
        : jsonResponse(SERVICES),
  })
  const added: string[] = []
  const view = renderForm({
    onAdded: (name) => added.push(name),
    onCancel: () => {},
  })
  fireEvent.change(view.getByLabelText('Image'), { target: { value: IMAGE } })
  fireEvent.click(view.getByRole('radio', { name: 'An existing service' }))
  fireEvent.click(await view.findByRole('radio', { name: 'main-cluster' }))

  // The list is read again, as it is when the window is returned to, and
  // that fails: the choices give way to the failure.
  fail = true
  await view.client.refetchQueries({ queryKey: ['external-services'] })
  await view.findByText('The services could not be listed.')
  expect(view.getByText(`temps plugin add --image ${IMAGE}`)).toBeTruthy()
  fireEvent.click(view.getByRole('button', { name: 'Add plugin' }))
  await view.findByText(/No service is chosen while they cannot be listed/)
  expect(projects).toEqual([])

  // Read again, the service chosen is shown chosen, and is what is linked.
  fail = false
  fireEvent.click(view.getByRole('button', { name: 'Retry' }))
  const cluster = await view.findByRole('radio', { name: 'main-cluster' })
  expect((cluster as HTMLButtonElement).dataset.state).toBe('checked')
  // A service is chosen again: nothing still says that none is.
  expect(view.queryByText(/No service is chosen/)).toBeNull()
  expect(view.queryByText(/Choose the service/)).toBeNull()
  fireEvent.click(view.getByRole('button', { name: 'Add plugin' }))
  await waitFor(() => expect(added).toEqual(['reports']))
  expect(projects[0]).toMatchObject({ storage_service_ids: [4] })
  api.restore()
})

test('what was said about a service not chosen is gone with that choice', async () => {
  const { api } = temps()
  const view = renderForm({ onAdded: () => {}, onCancel: () => {} })
  fireEvent.change(view.getByLabelText('Image'), { target: { value: IMAGE } })
  fireEvent.click(view.getByRole('radio', { name: 'An existing service' }))
  await view.findByRole('radio', { name: 'main-cluster' })
  fireEvent.click(view.getByRole('button', { name: 'Add plugin' }))
  await view.findByText('Choose the service the plugin is linked to.')

  fireEvent.click(view.getByRole('radio', { name: 'PostgreSQL' }))
  expect(
    view.queryByText('Choose the service the plugin is linked to.')
  ).toBeNull()
  // Nor is it back with the choice, before anything was asked again.
  fireEvent.click(view.getByRole('radio', { name: 'An existing service' }))
  await view.findByRole('radio', { name: 'main-cluster' })
  expect(
    view.queryByText('Choose the service the plugin is linked to.')
  ).toBeNull()
  api.restore()
})

// Given directly: no listing names an engine yet, so nothing opens the form
// this way today.
test('a form opened with an engine starts on it', () => {
  const view = renderForm({
    initial: { image: IMAGE, name: 'reports', database: 'postgres' },
    onAdded: () => {},
    onCancel: () => {},
  })
  expect(
    (view.getByRole('radio', { name: 'PostgreSQL' }) as HTMLButtonElement)
      .dataset.state
  ).toBe('checked')
  expect(
    view.getByText(`temps plugin add --image ${IMAGE} --database postgres`)
  ).toBeTruthy()
})
