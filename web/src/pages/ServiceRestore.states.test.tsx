// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { fireEvent, render, within } from '@testing-library/react'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { renderToStaticMarkup } from 'react-dom/server'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { Link, MemoryRouter, Route, Routes } from 'react-router'
import type { RestoreRunView } from '@/api/client/types.gen'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { ServiceRestore } from './ServiceRestore'
import {
  restoreCapabilitiesQuery,
  restoreOwnBackupsQuery,
  restoreRunQuery,
  restoreServiceQuery,
  restoreSourcesQuery,
  restoreSourceBackupsQuery,
  serviceRestoreRunsQuery,
} from './service-restore/restore-queries'
import { toQueryError } from './service-restore/restore-state'

const SERVICE_ID = 7
const T0 = Date.UTC(2026, 0, 2, 3, 4, 5)

type Seed =
  { data: unknown; updatedAt?: number } | { error: unknown } | 'pending'

interface PageSeeds {
  url?: string
  locationState?: unknown
  service?: Seed
  capabilities?: Seed
  sources?: Seed
  navigationHref?: string
  trackedBackups?: Seed
  scannedBackups?: Seed
  ownBackups?: Seed
  runs?: Seed
  run?: {
    id: number
    seed: Seed | { data: unknown; updatedAt?: number; error: unknown }
  }
}

const serviceData = {
  service: { id: SERVICE_ID, name: 'orders-db', service_type: 'postgres' },
  sensitive_parameters: [],
}
const capabilitiesData = {
  service_type: 'postgres',
  capabilities: {},
  restore_in_place: true,
  restore_to_new_service: true,
  pitr: false,
  suggested_new_service_name: 'orders-db-restored',
}
const sourceData = [
  {
    id: 1,
    name: 'primary-bucket',
    bucket_name: 'backups',
    is_default: true,
  },
]

function runRow(overrides: Partial<RestoreRunView> = {}): RestoreRunView {
  return {
    id: 31,
    created_at: '2026-01-02T03:00:00Z',
    mode: 'in_place',
    phase: 'restore',
    source_backup_id: 4,
    source_backup: { id: 4 },
    cancellable: true,
    source_service_id: SERVICE_ID,
    status: 'running',
    ...overrides,
  }
}

const problem = (status: number | undefined) =>
  status === undefined
    ? toQueryError(new TypeError('Failed to fetch'), undefined)
    : toQueryError({ title: 'Problem', detail: 'injected' }, status)

function seed(
  client: QueryClient,
  queryKey: readonly unknown[],
  value:
    Seed | { data: unknown; updatedAt?: number; error: unknown } | undefined
) {
  if (value === undefined || value === 'pending') return
  if ('data' in value) {
    client.setQueryData(queryKey, value.data, { updatedAt: value.updatedAt })
  }
  if ('error' in value) {
    const query = client.getQueryCache().build(client, { queryKey })
    query.setState({
      status: 'error',
      error: value.error as Error,
      fetchStatus: 'idle',
    })
  }
}

function urlParts(url: string) {
  const [pathname, search = ''] = url.split('?')
  return { pathname, search: search ? `?${search}` : '' }
}

const START_DISABLED =
  /<button[^>]*disabled=""[^>]*>(?:(?!<\/button>).)*Start restore/

function restorePage(seeds: PageSeeds) {
  const client = new QueryClient({
    defaultOptions: {
      queries: { retry: false, retryOnMount: false, staleTime: Infinity },
    },
  })
  seed(
    client,
    restoreServiceQuery(SERVICE_ID).queryKey,
    seeds.service ?? { data: serviceData }
  )
  seed(
    client,
    restoreCapabilitiesQuery(SERVICE_ID).queryKey,
    seeds.capabilities ?? { data: capabilitiesData }
  )
  seed(
    client,
    restoreSourcesQuery().queryKey,
    seeds.sources ?? { data: sourceData }
  )
  seed(
    client,
    restoreSourceBackupsQuery(1, true).queryKey,
    seeds.scannedBackups
  )
  seed(
    client,
    restoreSourceBackupsQuery(1, false).queryKey,
    seeds.trackedBackups
  )
  seed(client, restoreOwnBackupsQuery(SERVICE_ID).queryKey, seeds.ownBackups)
  seed(
    client,
    serviceRestoreRunsQuery(SERVICE_ID).queryKey,
    seeds.runs ?? { data: [] }
  )
  if (seeds.run) {
    seed(client, restoreRunQuery(seeds.run.id).queryKey, seeds.run.seed)
  }
  const page = (
    <QueryClientProvider client={client}>
      <MemoryRouter
        initialEntries={[
          {
            ...urlParts(seeds.url ?? `/storage/${SERVICE_ID}/restore`),
            state: seeds.locationState,
          },
        ]}
      >
        {seeds.navigationHref && (
          <>
            <Link to={seeds.navigationHref}>Open snapshot</Link>
            {seeds.url && <Link to={seeds.url}>Return to snapshot</Link>}
          </>
        )}
        <BreadcrumbProvider>
          <Routes>
            <Route path="/storage/:id/restore" element={<ServiceRestore />} />
          </Routes>
        </BreadcrumbProvider>
      </MemoryRouter>
    </QueryClientProvider>
  )
  return { page, client }
}

function renderPage(seeds: PageSeeds = {}) {
  const { page, client } = restorePage(seeds)
  const markup = renderToStaticMarkup(page)
  client.clear()
  return markup
}

const repository =
  's3://backups-bucket/external_services/postgres/service-a/walg'
const locations = ['base_0001', 'base_0002'].map(
  (base) => `${repository}/basebackups_005/${base}_backup_stop_sentinel.json`
)
const scannedRows = (keys: string[]) => ({
  data: {
    scan_errors: [],
    backups: keys.map((location, i) => ({
      location,
      source: 's3_scan',
      id: 0,
      backup_id: '',
      engine: 'postgres',
      format: 'walg',
      state: 'completed',
      origin_service_name: 'service-a',
      created_at: `2026-01-0${i + 1}T00:00:00Z`,
    })),
  },
})

describe('service load errors (#1238)', () => {
  test('loading shows a skeleton, not a spinner', () => {
    const markup = renderPage({ service: 'pending' })
    expect(markup).toContain('Loading restore options')
    expect(markup).toContain('animate-pulse')
    expect(markup).not.toContain('animate-spin')
  })

  test('403 explains who can grant access and offers Retry and Back', () => {
    const markup = renderPage({ service: { error: problem(403) } })
    expect(markup).toContain(
      'Ask an administrator or the project owner for access to this database.'
    )
    expect(markup).toContain('Retry')
    expect(markup).toContain('Back to databases')
    expect(markup).not.toContain('animate-spin')
    expect(markup).not.toContain('animate-pulse')
  })

  test('404 says the database is gone or the link is wrong', () => {
    const markup = renderPage({ service: { error: problem(404) } })
    expect(markup).toContain(
      'This database no longer exists or the link is wrong.'
    )
    expect(markup).toContain('Retry')
  })

  test('500 and network failures say it could not be loaded', () => {
    for (const status of [500, undefined]) {
      const markup = renderPage({ service: { error: problem(status) } })
      expect(markup).toContain(
        'Could not load this database. Check your connection and retry.'
      )
      expect(markup).toContain('Retry')
      expect(markup).not.toContain('animate-spin')
    }
  })
})

describe('capability and source errors (#1238)', () => {
  test('a capabilities failure disables restore with an inline reason', () => {
    const markup = renderPage({ capabilities: { error: problem(500) } })
    expect(markup).toContain('Could not load the restore options')
    expect(markup).toContain('Restore modes stay disabled until they load.')
    expect(markup).toMatch(START_DISABLED)
    expect(markup).toMatch(/<button[^>]*disabled=""[^>]*id="mode-in-place"/)
  })

  test('an in-place restore the server refuses is disabled with its reason (#2069)', () => {
    const markup = renderPage({
      capabilities: {
        data: {
          ...capabilitiesData,
          restore_in_place: false,
          restore_in_place_unavailable_reason:
            'this cluster has members on worker nodes',
        },
      },
    })
    expect(markup).toMatch(/<button[^>]*disabled=""[^>]*id="mode-in-place"/)
    expect(markup).toMatch(
      /data-testid="in-place-unavailable-reason">Unavailable: (<!-- -->)?this cluster has members on worker nodes</
    )
    expect(markup).not.toMatch(/<button[^>]*disabled=""[^>]*id="mode-new"/)
  })

  test('an available in-place restore shows no unavailable reason', () => {
    const markup = renderPage()
    expect(markup).not.toContain('in-place-unavailable-reason')
  })

  test('restore modes are disabled while capabilities load', () => {
    const markup = renderPage({ capabilities: 'pending' })
    expect(markup).toContain(
      'Checking which restore modes this database supports'
    )
    expect(markup).toMatch(/<button[^>]*disabled=""[^>]*id="mode-in-place"/)
  })

  test('a failed source list is an error with Retry, never "no sources"', () => {
    for (const status of [404, 500, undefined]) {
      const markup = renderPage({ sources: { error: problem(status) } })
      expect(markup).toContain('Could not load storage sources')
      expect(markup).toContain('Retry')
      expect(markup).not.toContain('No storage sources yet')
    }
  })

  test("a refused source list falls back to the database's own backups", () => {
    const markup = renderPage({
      sources: { error: problem(403) },
      ownBackups: {
        data: {
          page: 1,
          page_size: 100,
          total: 1,
          backups: [
            {
              backup_id: '5b7c2f0e-0000-4000-8000-000000000001',
              backup_type: 'full',
              compression_type: 'gzip',
              external_service_backup_id: 9,
              id: 41,
              name: 'postgres backup (orders-db)',
              s3_location: 'backups/orders-db/41',
              s3_source_id: 2,
              s3_source_name: 'primary-bucket',
              size_bytes: 2048,
              started_at: '2026-01-01T10:00:00Z',
              state: 'completed',
            },
          ],
        },
      },
    })
    // No dead end: no error card, no "ask an administrator", no retry.
    expect(markup).not.toContain('Could not load storage sources')
    expect(markup).not.toContain('You do not have permission to read')
    expect(markup).toContain('Your role cannot choose a storage source.')
    // The backup can be picked.
    expect(markup).toContain('The postgres backups of this database.')
    expect(markup).toContain('Restore backup from')
    expect(markup).toContain('Tracked')
    expect(markup).toContain('completed')
  })

  test('a refused source list with no backups of its own says so, not "ask an administrator"', () => {
    const markup = renderPage({
      sources: { error: problem(403) },
      ownBackups: {
        data: { page: 1, page_size: 100, total: 0, backups: [] },
      },
    })
    expect(markup).toContain('This database has no backups yet.')
    expect(markup).not.toContain('Could not load storage sources')
  })

  test('a link to an S3-only backup shows its origin and any scan errors', () => {
    const markup = renderPage({
      url: `/storage/${SERVICE_ID}/restore?source=1&location=service-a/backup.sql.gz`,
      scannedBackups: {
        data: {
          backups: [
            {
              source: 's3_scan',
              id: 0,
              backup_id: '',
              engine: 'postgres',
              name: 'service-a',
              origin_service_name: 'service-a',
              location: 'service-a/backup.sql.gz',
              format: 'pg_dump',
              state: 'completed',
              created_at: '2026-01-02T03:00:00Z',
            },
          ],
          scan_errors: ['Could not read WAL-G metadata'],
        },
      },
    })
    expect(markup).toContain(
      'Also search the S3 bucket for backups made by other servers'
    )
    expect(markup).toContain('Found in S3')
    expect(markup).toContain('Could not read WAL-G metadata')
  })

  test('selects exactly one imported WAL-G snapshot and blocks ambiguous repository paths', () => {
    for (const location of locations) {
      const markup = renderPage({
        url: `/storage/${SERVICE_ID}/restore?source=1&location=${encodeURIComponent(location)}`,
        scannedBackups: scannedRows(locations),
      })
      const radios =
        markup.match(
          /<button[^>]*role="radio"[^>]*aria-label="Restore backup[^>]*>/g
        ) ?? []
      expect(radios).toHaveLength(2)
      expect(
        radios.filter((tag) => tag.includes('aria-checked="true"'))
      ).toHaveLength(1)
      expect(
        radios.find((tag) => tag.includes('aria-checked="true"'))
      ).toContain(`value="s3:${location}"`)
    }
    const ambiguous = renderPage({
      url: `/storage/${SERVICE_ID}/restore?source=1&location=${encodeURIComponent(repository)}`,
      scannedBackups: scannedRows([repository, repository]),
    })
    expect(ambiguous).toContain('Update the destination Temps server')
    expect(ambiguous).toMatch(START_DISABLED)
    expect(ambiguous).not.toContain(`Selected: ${repository}`)
  })

  test('a genuinely empty source list onboards', () => {
    const markup = renderPage({ sources: { data: [] } })
    expect(markup).toContain('No storage sources yet')
    expect(markup).toContain('/backups/s3-sources/new')
    expect(markup).not.toContain('Could not load storage sources')
  })

  test('a failed active-run check blocks starting with Retry', () => {
    const markup = renderPage({ runs: { error: problem(500) } })
    expect(markup).toContain('Could not check for a running restore')
    expect(markup).toMatch(START_DISABLED)
  })
})

describe('run tracking (#1237)', () => {
  const url = `/storage/${SERVICE_ID}/restore?run=31`

  test('initial polling failure: status unknown, nothing confirmed, no Start', () => {
    const markup = renderPage({
      url,
      run: { id: 31, seed: { error: problem(500) } },
    })
    expect(markup).toContain(
      'Restore status could not be refreshed; the restore may still be running. No status has been confirmed yet.'
    )
    expect(markup).toContain('Copy run ID')
    expect(markup).toContain('Retry')
    expect(markup).toContain('Back to service')
    expect(markup).toContain('keeps running on')
    expect(markup).not.toContain('Starting…')
    expect(markup).not.toContain('Start restore')
    expect(markup).not.toMatch(
      /<button[^>]*disabled=""[^>]*>(?:(?!<\/button>).)*Back to service/
    )
  })

  test('failure after known progress shows the last confirmed phase', () => {
    const markup = renderPage({
      url,
      run: {
        id: 31,
        seed: { data: runRow(), updatedAt: T0, error: problem(undefined) },
      },
    })
    expect(markup).toContain(
      'Restore status could not be refreshed; the restore may still be running. Last confirmed phase: Restore data,'
    )
    expect(markup).toContain('(last confirmed)')
    expect(markup).not.toContain('Start restore')
  })

  test('permission failure explains signing in again', () => {
    const markup = renderPage({
      url,
      run: { id: 31, seed: { error: problem(403) } },
    })
    expect(markup).toContain('You may need to sign in again')
    expect(markup).toContain('Retry')
  })

  test('a missing run is not-found, not a failed restore', () => {
    const markup = renderPage({
      url,
      run: { id: 31, seed: { error: problem(404) } },
    })
    expect(markup).toContain('Restore run not found')
    expect(markup).not.toContain('Restore failed')
  })

  test('reload with the run in the URL keeps progress', () => {
    const markup = renderPage({
      url,
      run: { id: 31, seed: { data: runRow(), updatedAt: T0 } },
    })
    expect(markup).toContain('run #31')
    expect(markup).toContain('Restore data')
    expect(markup).not.toContain('Start restore')
  })

  test('reload without the run in the URL reattaches to the active run', () => {
    const markup = renderPage({
      runs: {
        data: [runRow({ id: 31 }), runRow({ id: 30, status: 'completed' })],
      },
    })
    expect(markup).toContain(
      'Following restore run #31, which was already in progress for this database.'
    )
    expect(markup).not.toContain('Start restore')
  })

  test('an in-place restore lets the user copy the name to type', () => {
    const markup = renderPage({
      url: `/storage/${SERVICE_ID}/restore?mode=in_place`,
    })
    expect(markup).toContain('Type the service name to confirm')
    expect(markup).toContain('aria-label="Copy &quot;orders-db&quot;"')
  })

  test('no active run in history shows the restore form', () => {
    const markup = renderPage({
      runs: { data: [runRow({ id: 30, status: 'completed' })] },
    })
    expect(markup).toContain('Start restore')
  })

  test('a 409 conflict attaches to the running restore and says so', () => {
    const markup = renderPage({
      url,
      locationState: { restoreAttach: 'already_active' },
      run: { id: 31, seed: { data: runRow(), updatedAt: T0 } },
    })
    expect(markup).toContain(
      'A restore was already running on this database, so a new one was not started. Following run #31 instead.'
    )
  })

  test('an interrupted run shows its own outcome and next steps', () => {
    const message =
      'This restore was interrupted when Temps restarted during restore. The database may be partially restored. Check its health and data before retrying.'
    const markup = renderPage({
      url,
      run: {
        id: 31,
        seed: {
          data: runRow({
            status: 'interrupted',
            error_message: message,
            finished_at: '2026-01-02T03:10:00Z',
          }),
        },
      },
    })
    expect(markup).toContain('Restore interrupted')
    expect(markup).toContain(message)
    expect(markup).toContain(`/storage/${SERVICE_ID}/logs`)
    expect(markup).toContain('Check database health')
    expect(markup).toContain('Start a new restore')
    expect(markup).not.toContain('Restore failed')
  })

  test('completed and failed runs render their terminal state', () => {
    const completed = renderPage({
      url,
      run: {
        id: 31,
        seed: { data: runRow({ status: 'completed', phase: 'completed' }) },
      },
    })
    expect(completed).toContain('completed')
    expect(completed).toContain('Start a new restore')
    expect(completed).not.toContain('keeps running on')

    const failed = renderPage({
      url,
      run: {
        id: 31,
        seed: {
          data: runRow({ status: 'failed', error_message: 'disk full' }),
        },
      },
    })
    expect(failed).toContain('Restore failed')
    expect(failed).toContain('disk full')
  })
})

describe('imported backup interaction', () => {
  installBrowserWindow()

  test('partial scans retain the selected orphan across storage source changes until a complete scan removes it', async () => {
    let partial = true
    const api = mockApi({
      'GET /backups/s3-sources/1/backups': () =>
        jsonResponse({
          backups: [],
          scan_errors: partial ? ['Could not list backups'] : [],
          last_updated: '2026-01-01T00:00:00Z',
        }),
    })
    const { page, client } = restorePage({
      url: `/storage/${SERVICE_ID}/restore?source=1&location=${encodeURIComponent(locations[0])}`,
      scannedBackups: scannedRows([locations[0]]),
      sources: {
        data: [...sourceData, { ...sourceData[0], id: 2, is_default: false }],
      },
      navigationHref: `?source=2&location=${encodeURIComponent(locations[1])}`,
    })
    seed(
      client,
      restoreSourceBackupsQuery(2, true).queryKey,
      scannedRows([locations[1]])
    )
    const view = render(page)
    try {
      await view.findByText(`Selected: ${locations[0]}`)
      fireEvent.click(view.getByRole('button', { name: 'Refresh' }))
      await view.findByText('Previously discovered')
      expect(view.getByText(`Selected: ${locations[0]}`)).toBeTruthy()
      fireEvent.click(view.getByRole('link', { name: 'Open snapshot' }))
      await view.findByText(`Selected: ${locations[1]}`)
      expect(view.queryByText('Previously discovered')).toBeNull()
      fireEvent.click(view.getByRole('link', { name: 'Return to snapshot' }))
      await view.findByText(`Selected: ${locations[0]}`)
      expect(view.getByText('Previously discovered')).toBeTruthy()
      partial = false
      fireEvent.click(view.getByRole('button', { name: 'Refresh' }))
      await view.findByText('The linked backup is not on this source')
      expect(view.queryByText('Previously discovered')).toBeNull()
    } finally {
      view.unmount()
      client.clear()
      api.restore()
    }
  })

  test('navigating to an orphan link starts a scoped scan and keeps tracked rows visible until it finishes', async () => {
    let finish: ((response: Response) => void) | undefined
    const row = {
      ...scannedRows(locations).data.backups[0],
      source: 'db',
      id: 18,
      backup_id: 'backup-a',
      origin_service_name: 'tracked-service',
    }
    const tracked = {
      backups: [row],
      scan_errors: [],
      last_updated: row.created_at,
    }
    const api = mockApi({
      'GET /backups/s3-sources/1/backups': (request) =>
        new URL(request.url).searchParams.get('include_s3_scan') === 'true'
          ? new Promise<Response>((resolve) => {
              finish = resolve
            })
          : jsonResponse(tracked),
    })
    const { page, client } = restorePage({
      trackedBackups: { data: tracked },
      navigationHref: `?source=1&location=${encodeURIComponent(locations[1])}`,
    })
    const view = render(page)
    try {
      const checkbox = view.getByLabelText(
        'Also search the S3 bucket for backups made by other servers'
      )
      expect(checkbox.getAttribute('aria-checked')).toBe('false')
      fireEvent.click(view.getByRole('link', { name: 'Open snapshot' }))
      await view.findByText('Searching the S3 bucket…')
      expect(checkbox.getAttribute('aria-checked')).toBe('true')
      expect(view.getByText('tracked-service')).toBeTruthy()
      expect(
        view.queryByText('The linked backup is not on this source')
      ).toBeNull()
      if (!finish) throw new Error('Expected a pending bucket scan')
      finish(
        jsonResponse({
          ...tracked,
          backups: [row, ...scannedRows([locations[1]]).data.backups],
        })
      )
      await view.findByText(`Selected: ${locations[1]}`)
      fireEvent.click(checkbox)
      expect(checkbox.getAttribute('aria-checked')).toBe('false')
      expect(view.queryByText(`Selected: ${locations[1]}`)).toBeNull()
    } finally {
      view.unmount()
      client.clear()
      api.restore()
    }
  })

  test('previews and starts only the selected snapshot, and keeps failure details on screen', async () => {
    const previews: string[] = []
    const starts: string[] = []
    const detail =
      'Re-enter this S3 source’s credentials on the destination server.'
    const api = mockApi({
      'GET /external-services/7/restore-runs': () => jsonResponse([]),
      'POST /external-services/7/restore-plan': async (request) => {
        previews.push((await request.json()).backup_location)
        if (previews.length === 1)
          return jsonResponse({ title: 'Preview failed', detail }, 500)
        return jsonResponse({
          strategy: 'walg_restore',
          destructive: false,
          cross_service: true,
          target_service: { container: 'service-b' },
          source_backup: { location_was_resolved: false },
          errors: [],
          warnings: [],
          steps: [],
        })
      },
      'POST /external-services/7/restore': async (request) => {
        starts.push((await request.json()).backup_location)
        return jsonResponse(
          {
            title: 'Internal Server Error',
            detail: 'The restore operation could not be completed',
          },
          500
        )
      },
    })
    const { page, client } = restorePage({
      url: `/storage/7/restore?source=1&mode=new_service&location=${encodeURIComponent(locations[0])}`,
      scannedBackups: scannedRows(locations),
    })
    const view = render(page)
    try {
      expect(await view.findByText(detail)).toBeTruthy()
      fireEvent.click(view.getByRole('button', { name: 'Retry preview' }))
      await view.findByText('walg_restore')
      const group = within(
        view.getByRole('radiogroup', { name: 'Backup to restore' })
      )
      fireEvent.click(group.getByRole('radio', { checked: false }))
      await view.findByText(`Selected: ${locations[1]}`)
      await view.findByText('walg_restore')
      expect(group.getAllByRole('radio', { checked: true })).toHaveLength(1)
      expect(previews).toEqual([locations[0], locations[0], locations[1]])
      fireEvent.click(view.getByRole('button', { name: 'Start restore' }))
      expect(await view.findByText(/Check the restore history/)).toBeTruthy()
      expect(starts).toEqual([locations[1]])
    } finally {
      view.unmount()
      client.clear()
      api.restore()
    }
  })
})
