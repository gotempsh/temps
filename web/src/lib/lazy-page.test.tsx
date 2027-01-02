// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, beforeEach, expect, spyOn, test } from 'bun:test'
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react'
import { Suspense } from 'react'
import { Link, MemoryRouter, Route, Routes } from 'react-router'
import { ErrorBoundary } from '@/components/error/ErrorBoundary'
import { lazyPage } from './lazy-page'

let errorLog: ReturnType<typeof spyOn>
beforeEach(() => {
  errorLog = spyOn(console, 'error').mockImplementation(() => {})
})
afterEach(() => {
  cleanup()
  errorLog.mockRestore()
})

/** A file the server no longer has: not retried by itself, so tests are quick. */
const gone = () =>
  Object.assign(new Error('Loading chunk 27 failed'), {
    name: 'ChunkLoadError',
    type: 'missing',
  })
const missing = () => Promise.reject(gone())

const Deployments = ({ project }: { project: string }) => (
  <p>Deployments of {project}</p>
)

test('shows its fallback while downloading, then the page with its props', async () => {
  const Page = lazyPage(async () => ({ default: Deployments }), {
    fallback: <p>Loading page</p>,
  })
  render(<Page project="storefront" />)
  expect(screen.getByText('Loading page')).toBeTruthy()
  expect(await screen.findByText('Deployments of storefront')).toBeTruthy()
})

test('without a fallback it suspends to the boundary above', async () => {
  const Page = lazyPage(async () => ({ default: Deployments }))
  render(
    <Suspense fallback={<p>Shell placeholder</p>}>
      <Page project="storefront" />
    </Suspense>
  )
  expect(screen.getByText('Shell placeholder')).toBeTruthy()
  expect(await screen.findByText('Deployments of storefront')).toBeTruthy()
})

test('a preloaded page opens without a frame of its fallback', async () => {
  let loads = 0
  const Page = lazyPage(
    async () => {
      loads++
      return { default: Deployments }
    },
    { fallback: <p>Loading page</p> }
  )
  expect(await Page.preload()).toBe(true)
  render(<Page project="storefront" />)
  expect(screen.queryByText('Loading page')).toBeNull()
  expect(screen.getByText('Deployments of storefront')).toBeTruthy()
  expect(loads).toBe(1)
})

test('a page that re-renders after its download keeps what was typed', async () => {
  const Form = ({ project }: { project: string }) => (
    <input aria-label={`Name of ${project}`} />
  )
  const Page = lazyPage(async () => ({ default: Form }), {
    fallback: <p>Loading page</p>,
  })
  const view = render(<Page project="storefront" />)
  const input = (await screen.findByLabelText(
    'Name of storefront'
  )) as HTMLInputElement
  input.value = 'unsaved'
  await Page.preload()
  view.rerender(<Page project="shop" />)
  expect(
    (screen.getByLabelText('Name of shop') as HTMLInputElement).value
  ).toBe('unsaved')
})

test('a failed download is an error in place, and Try again downloads it', async () => {
  let fails = true
  const Page = lazyPage<typeof Deployments>(
    () => (fails ? missing() : Promise.resolve({ default: Deployments })),
    { fallback: <p>Loading page</p> }
  )
  render(
    <>
      <nav>Service tabs</nav>
      <Page project="storefront" />
    </>
  )
  expect(await screen.findByText('This page could not be loaded')).toBeTruthy()
  expect(screen.getByText('Service tabs')).toBeTruthy()
  expect(screen.getByRole('button', { name: 'Reload page' })).toBeTruthy()

  // Still broken: the same error again, not a blank page or a spinner.
  await act(async () => {
    fireEvent.click(screen.getByRole('button', { name: 'Try again' }))
  })
  expect(await screen.findByText('This page could not be loaded')).toBeTruthy()

  fails = false
  await act(async () => {
    fireEvent.click(screen.getByRole('button', { name: 'Try again' }))
  })
  expect(await screen.findByText('Deployments of storefront')).toBeTruthy()
})

test('going to another address of a page that failed asks for it again', async () => {
  let fails = true
  const Page = lazyPage<typeof Deployments>(
    () => (fails ? missing() : Promise.resolve({ default: Deployments })),
    { fallback: <p>Loading page</p> }
  )
  // One route for both, so the router keeps the page mounted between them.
  render(
    <MemoryRouter initialEntries={['/projects/storefront']}>
      <Link to="/projects/storefront?tab=all">Filter</Link>
      <Link to="/projects/billing">Billing</Link>
      <Routes>
        <Route path="/projects/:slug" element={<Page project="any" />} />
      </Routes>
    </MemoryRouter>
  )
  await screen.findByText('This page could not be loaded')
  fails = false

  // The same page with another filter is not another address.
  await act(async () => {
    fireEvent.click(screen.getByText('Filter'))
  })
  expect(screen.getByText('This page could not be loaded')).toBeTruthy()

  await act(async () => {
    fireEvent.click(screen.getByText('Billing'))
  })
  expect(await screen.findByText('Deployments of any')).toBeTruthy()
})

test('leaving a page that failed and coming back asks for it again', async () => {
  let fails = true
  const Page = lazyPage<typeof Deployments>(
    () => (fails ? missing() : Promise.resolve({ default: Deployments })),
    { fallback: <p>Loading page</p> }
  )
  const first = render(<Page project="storefront" />)
  await screen.findByText('This page could not be loaded')
  first.unmount()
  fails = false
  render(<Page project="storefront" />)
  expect(await screen.findByText('Deployments of storefront')).toBeTruthy()
})

test('a download that fails after the page was left is forgotten too', async () => {
  let fail = (_error: unknown) => {}
  let loads = 0
  const Page = lazyPage<typeof Deployments>(
    () => {
      loads++
      return loads === 1
        ? new Promise((_, reject) => {
            fail = reject
          })
        : Promise.resolve({ default: Deployments })
    },
    { fallback: <p>Loading page</p> }
  )
  const first = render(<Page project="storefront" />)
  expect(screen.getByText('Loading page')).toBeTruthy()
  first.unmount()
  fail(gone())
  await new Promise((resolve) => setTimeout(resolve, 1200))

  render(<Page project="storefront" />)
  expect(await screen.findByText('Deployments of storefront')).toBeTruthy()
  expect(loads).toBe(2)
})

test('a page opened right after its preload failed shows its error once', async () => {
  // Without React's test batching, which hides a page that downloads forever.
  const env = globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }
  const before = env.IS_REACT_ACT_ENVIRONMENT
  env.IS_REACT_ACT_ENVIRONMENT = false
  try {
    let loads = 0
    const Page = lazyPage<typeof Deployments>(
      async () => {
        loads++
        // Opened before the failed preload is a second old, and failing after.
        if (loads > 1) await new Promise((resolve) => setTimeout(resolve, 1300))
        return missing()
      },
      { fallback: <p>Loading page</p> }
    )
    expect(await Page.preload()).toBe(false)
    render(<Page project="storefront" />)
    expect(
      await screen.findByText('This page could not be loaded', undefined, {
        timeout: 3500,
      })
    ).toBeTruthy()
    expect(loads).toBe(2)
  } finally {
    env.IS_REACT_ACT_ENVIRONMENT = before
  }
})

test('a failed preload is silent and does not spend the page', async () => {
  let fails = true
  const Page = lazyPage<typeof Deployments>(() =>
    fails ? missing() : Promise.resolve({ default: Deployments })
  )
  expect(await Page.preload()).toBe(false)
  fails = false
  expect(await Page.preload()).toBe(true)
})

test('a page whose code fails as it starts is not a failed download', async () => {
  let loads = 0
  const Page = lazyPage<typeof Deployments>(
    async () => {
      loads++
      throw new ReferenceError('settings is not defined')
    },
    { fallback: <p>Loading page</p> }
  )
  render(
    <ErrorBoundary fallback={(error) => <p>Crashed: {error.message}</p>}>
      <Page project="storefront" />
    </ErrorBoundary>
  )
  expect(
    await screen.findByText('Crashed: settings is not defined')
  ).toBeTruthy()
  expect(screen.queryByText('This page could not be loaded')).toBeNull()
  expect(loads).toBe(1)
})

test("an error of the page's own goes to the boundary above, as before", async () => {
  const Broken = () => {
    throw new Error('render failed')
  }
  const Page = lazyPage(async () => ({ default: Broken }), {
    fallback: <p>Loading page</p>,
  })
  render(
    <ErrorBoundary fallback={(error) => <p>Caught above: {error.message}</p>}>
      <Page />
    </ErrorBoundary>
  )
  expect(await screen.findByText('Caught above: render failed')).toBeTruthy()
  expect(screen.queryByText('This page could not be loaded')).toBeNull()
})
