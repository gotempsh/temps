// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, beforeEach, expect, test } from 'bun:test'
import { act, cleanup, render } from '@testing-library/react'
import { MemoryRouter, Route, Routes } from 'react-router'
import { installBrowserWindow } from '@/test/dom'
import { setProjectTourActive } from '@/lib/project-tour'
import { ProjectTour } from './ProjectTour'

installBrowserWindow()

const happyDom = (globalThis as { happyDOM?: { setURL(url: string): void } })
  .happyDOM

beforeEach(() => {
  window.localStorage.clear()
  happyDom?.setURL('http://localhost/projects/hello')
})
afterEach(() => {
  cleanup()
  // Shared by every test in the process.
  setProjectTourActive(false)
  window.localStorage.clear()
  happyDom?.setURL('http://localhost/')
})

const page = (hold: boolean) => (
  <MemoryRouter initialEntries={['/projects/hello']}>
    <Routes>
      <Route path="/projects/:slug/*" element={<ProjectTour hold={hold} />} />
    </Routes>
  </MemoryRouter>
)
// Longer than the tour waits before it starts on its own.
const wait = () =>
  act(() => new Promise<void>((resolve) => setTimeout(resolve, 1_000)))

test('the tour waits for the first deployment, then starts', async () => {
  const view = render(page(true))
  await wait()
  expect(view.queryByTestId('project-tour-card')).toBeNull()

  view.rerender(page(false))
  await wait()
  expect(view.getByTestId('project-tour-card')).toBeTruthy()
})
