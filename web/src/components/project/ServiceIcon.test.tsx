// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import {
  act,
  cleanup,
  fireEvent,
  render,
  waitFor,
} from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { ServiceIcon, type ServiceIconProps } from './ServiceIcon'

installBrowserWindow()
afterEach(cleanup)

const MEDIA = 'GET /deployments/latest-media'

function icon(service: ServiceIconProps['service']) {
  return render(
    <QueryClientProvider client={new QueryClient()}>
      <ServiceIcon service={service} />
    </QueryClientProvider>
  )
}

/** Lets a request that was going to be made leave the batcher. */
const settle = () => new Promise((resolve) => setTimeout(resolve, 20))

test('shows the latest deployment favicon of a project', async () => {
  const api = mockApi({
    [MEDIA]: () =>
      jsonResponse({
        projects: { 7: { url: 'https://app.example.test/' } },
      }),
  })
  const view = icon({ id: 7, name: 'Example' })
  await waitFor(() =>
    expect(view.container.querySelector('img')?.getAttribute('src')).toBe(
      'https://app.example.test/favicon.ico'
    )
  )
  expect(api.calls.map((call) => call.path)).toEqual([
    '/deployments/latest-media',
  ])
})

test('a site that serves no /favicon.ico shows the icon it declares, not its initial', async () => {
  // The site declares <link rel="icon" href="/icon.png"> and answers
  // /favicon.ico with a 404 page: each image that fails to load moves on.
  mockApi({
    [MEDIA]: () =>
      jsonResponse({
        projects: { 12: { url: 'https://app.example.test/' } },
      }),
  })
  const view = icon({ id: 12, name: 'Example' })
  const src = () => view.container.querySelector('img')?.getAttribute('src')
  await waitFor(() =>
    expect(src()).toBe('https://app.example.test/favicon.ico')
  )
  while (src() !== 'https://app.example.test/icon.png') {
    const img = view.container.querySelector('img')
    if (!img) throw new Error('fell back to the initial before /icon.png')
    fireEvent.error(img)
  }
  expect(view.container.textContent).toBe('')
})

test('a site that serves only /favicon.svg shows it, sized like a .ico', async () => {
  // The site answers /favicon.ico with a 404 and declares no <link rel="icon">;
  // a browser tab finds /favicon.svg by convention, and so does the icon.
  mockApi({
    [MEDIA]: () =>
      jsonResponse({
        projects: { 13: { url: 'https://app.example.com/' } },
      }),
  })
  const view = icon({ id: 13, name: 'Example' })
  const img = () => view.container.querySelector('img')
  await waitFor(() =>
    expect(img()?.getAttribute('src')).toBe(
      'https://app.example.com/favicon.ico'
    )
  )
  const icoClass = img()?.getAttribute('class')
  while (img()?.getAttribute('src') !== 'https://app.example.com/favicon.svg') {
    const current = img()
    if (!current) throw new Error('fell back to the initial before favicon.svg')
    fireEvent.error(current)
  }
  expect(img()?.getAttribute('class')).toBe(icoClass ?? null)
  expect(icoClass).toContain('object-contain')
  expect(view.container.textContent).toBe('')
})

test('when every icon path fails, shows the screenshot, then the initial', async () => {
  mockApi({
    [MEDIA]: () =>
      jsonResponse({
        projects: {
          14: {
            url: 'https://app.example.com/',
            screenshot_location: 'screenshots/14.webp',
          },
        },
      }),
  })
  const view = icon({ id: 14, name: 'example' })
  const img = () => view.container.querySelector('img')
  await waitFor(() =>
    expect(img()?.getAttribute('src')).toBe(
      'https://app.example.com/favicon.ico'
    )
  )
  const tried: string[] = []
  while (img()?.getAttribute('src')?.startsWith('https://app.example.com/')) {
    const current = img()
    if (!current) break
    tried.push(current.getAttribute('src') ?? '')
    fireEvent.error(current)
  }
  expect(tried).toContain('https://app.example.com/favicon.svg')
  expect(tried[tried.length - 1]).toBe(
    'https://app.example.com/apple-touch-icon.png'
  )
  expect(img()?.getAttribute('src')).toBe('/api/files/screenshots/14.webp')
  const screenshot = img()
  if (!screenshot) throw new Error('the screenshot was skipped')
  fireEvent.error(screenshot)
  expect(img()).toBeNull()
  expect(view.container.textContent).toBe('E')
})

test('a template image stays ahead of the deployment favicon', async () => {
  mockApi({
    [MEDIA]: () =>
      jsonResponse({
        projects: { 15: { url: 'https://app.example.com/' } },
      }),
  })
  const view = icon({
    id: 15,
    name: 'Example',
    service_template_image_url: '/presets/example.svg',
  })
  await act(settle)
  const img = () => view.container.querySelector('img')
  expect(img()?.getAttribute('src')).toBe('/presets/example.svg')
  const template = img()
  if (!template) throw new Error('the template image is missing')
  fireEvent.error(template)
  expect(img()?.getAttribute('src')).toBe('https://app.example.com/favicon.ico')
})

test('prefers the template image of a project', () => {
  mockApi({ [MEDIA]: () => jsonResponse({ projects: {} }) })
  const view = icon({
    id: 8,
    name: 'Example',
    service_template_image_url: '/presets/example.svg',
  })
  expect(view.container.querySelector('img')?.getAttribute('src')).toBe(
    '/presets/example.svg'
  )
})

test('a project with no deployment shows its initial, without a second label', async () => {
  mockApi({ [MEDIA]: () => jsonResponse({ projects: {} }) })
  const view = icon({ id: 9, name: 'example' })
  await settle()
  expect(view.container.textContent).toBe('E')
  expect(view.container.querySelector('[role="img"]')).toBeNull()
})

test('a service that runs a plugin shows a plugin mark and asks for no media', async () => {
  const api = mockApi({
    [MEDIA]: () =>
      jsonResponse({
        projects: { 11: { url: 'https://plugin.example.test/' } },
      }),
  })
  const view = icon({ id: 11, name: 'example', is_plugin: true })
  await settle()
  expect(api.calls).toEqual([])
  expect(view.container.querySelector('img')).toBeNull()
  expect(view.container.querySelector('[data-plugin-mark]')).not.toBeNull()
  expect(view.container.textContent).toBe('')
})

test('a failed media request still shows the initial', async () => {
  mockApi({ [MEDIA]: () => jsonResponse({ title: 'Boom' }, 500) })
  const view = icon({ id: 10, name: 'example' })
  await settle()
  expect(view.container.textContent).toBe('E')
})

test('asks for no media for an external project or one with no id', async () => {
  const api = mockApi({})
  icon({ id: 11, name: 'External', source_type: 'external' })
  icon({ name: 'No id' })
  await settle()
  expect(api.calls).toEqual([])
})
