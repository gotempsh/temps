// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { cleanup, fireEvent, render } from '@testing-library/react'
import { QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter, Route, Routes, useLocation } from 'react-router'
import type { ProjectDsnResponse, ProjectResponse } from '@/api/client'
import { listDsnsOptions } from '@/api/client/@tanstack/react-query.gen'
import { ingestSetupFixture } from '@/lib/ingest-setup.fixture'
import { installBrowserWindow } from '@/test/dom'
import { ErrorTrackingSetup } from './ErrorTrackingSetup'
import { ingestSetupClient } from './ingest-setup-cache.test-helpers'

installBrowserWindow()
afterEach(cleanup)

test('the plain HTTP option shows the DSN its examples read from $SENTRY_DSN', () => {
  const dsn = 'https://0123456789abcdef@temps.example.com/42'
  const client = ingestSetupClient({
    kind: 'loaded',
    data: ingestSetupFixture(),
  })
  client.setQueryData(listDsnsOptions({ path: { project_id: 42 } }).queryKey, [
    { dsn } as ProjectDsnResponse,
  ])

  const view = render(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <ErrorTrackingSetup
          project={
            { id: 42, name: 'My app', slug: 'my-app' } as ProjectResponse
          }
        />
      </MemoryRouter>
    </QueryClientProvider>
  )
  fireEvent.click(view.getByText('Any language or framework'))
  fireEvent.click(view.getByRole('button', { name: 'Continue' }))

  expect(view.getByTestId('plain-http-errors')).toBeTruthy()
  expect(view.container.textContent).toContain(`SENTRY_DSN=${dsn}`)
})

function Location() {
  const location = useLocation()
  return <p data-testid="location">{location.pathname + location.search}</p>
}

test('skipping to errors opens every environment, where the first events land', () => {
  const client = ingestSetupClient({
    kind: 'loaded',
    data: ingestSetupFixture(),
  })
  client.setQueryData(listDsnsOptions({ path: { project_id: 42 } }).queryKey, [
    {
      dsn: 'https://0123456789abcdef@temps.example.com/42',
    } as ProjectDsnResponse,
  ])
  const view = render(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={['/projects/my-app/errors/setup']}>
        <Routes>
          <Route
            path="/projects/my-app/errors/setup"
            element={
              <ErrorTrackingSetup
                project={
                  { id: 42, name: 'My app', slug: 'my-app' } as ProjectResponse
                }
              />
            }
          />
          <Route path="*" element={<Location />} />
        </Routes>
      </MemoryRouter>
    </QueryClientProvider>
  )
  fireEvent.click(view.getByText('Any language or framework'))
  fireEvent.click(view.getByRole('button', { name: 'Continue' }))
  fireEvent.click(view.getByRole('button', { name: /start listening/ }))
  fireEvent.click(view.getByRole('button', { name: 'Skip to errors' }))

  expect(view.getByTestId('location').textContent).toBe(
    '/projects/my-app/errors?env=all'
  )
})

function renderSetup() {
  const client = ingestSetupClient({
    kind: 'loaded',
    data: ingestSetupFixture(),
  })
  client.setQueryData(listDsnsOptions({ path: { project_id: 42 } }).queryKey, [
    {
      dsn: 'https://0123456789abcdef@temps.example.com/42',
    } as ProjectDsnResponse,
  ])
  return render(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <ErrorTrackingSetup
          project={
            { id: 42, name: 'My app', slug: 'my-app' } as ProjectResponse
          }
        />
      </MemoryRouter>
    </QueryClientProvider>
  )
}

test('Android setup reads the DSN from BuildConfig and links mapping upload', () => {
  const view = renderSetup()
  fireEvent.click(view.getByText('Android'))
  fireEvent.click(view.getByRole('button', { name: 'Continue' }))

  expect(view.container.textContent).toContain('io.sentry:sentry-android')
  expect(view.container.textContent).toContain(
    'options.dsn = BuildConfig.SENTRY_DSN'
  )
  expect(view.getByText('3. Readable stack traces')).toBeTruthy()
  expect(
    view.getByRole('link', { name: 'Upload mappings' }).getAttribute('href')
  ).toBe('/projects/my-app/errors/source-maps#proguard-mappings')
  // An Android app sends no source maps, CSP or NEL reports.
  expect(view.queryByRole('link', { name: 'Upload source maps' })).toBeNull()
  expect(view.queryByText('Browser policy and network reports')).toBeNull()
})

test('a browser app is shown CSP and network reports', () => {
  const view = renderSetup()
  fireEvent.click(view.getByText('React'))
  fireEvent.click(view.getByRole('button', { name: 'Continue' }))
  expect(view.getByText('Browser policy and network reports')).toBeTruthy()
})

test('the Android snippet defines the BuildConfig field it reads, as code', () => {
  const view = renderSetup()
  fireEvent.click(view.getByText('Android'))
  fireEvent.click(view.getByRole('button', { name: 'Continue' }))

  const lines = (view.container.textContent ?? '')
    .split('\n')
    .map((line) => line.trim())
  // AGP 8 generates no BuildConfig class unless the build asks for one.
  expect(lines).toContain('buildConfig = true')
  // The field `BuildConfig.SENTRY_DSN` reads is declared, not commented out.
  expect(
    lines.some((line) =>
      line.startsWith('buildConfigField("String", "SENTRY_DSN",')
    )
  ).toBe(true)
  // The custom Application class needs its import and its manifest entry.
  expect(lines).toContain('import android.app.Application')
  expect(view.container.textContent).toContain('android:name=".MyApplication"')
})

test('platforms whose traces are readable as sent skip the upload step', () => {
  const view = renderSetup()
  fireEvent.click(view.getByText('Python'))
  fireEvent.click(view.getByRole('button', { name: 'Continue' }))

  expect(view.getByText('2. Initialize the SDK')).toBeTruthy()
  expect(view.queryByText('3. Readable stack traces')).toBeNull()
})
