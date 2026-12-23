// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, mock, test } from 'bun:test'
import { cleanup, fireEvent, render } from '@testing-library/react'
import { installBrowserWindow } from '@/test/dom'
import { LeftOut, StartChoice } from './ImportPlanScope'

installBrowserWindow()
afterEach(cleanup)

const NOTICE =
  "Executing this import starts 'shop' in temps with 12 variable(s) copied from coolify."

test('says the application starts and offers not to', () => {
  const onStartChange = mock((_start: boolean) => {})
  const view = render(
    <StartChoice notice={NOTICE} start onStartChange={onStartChange} />
  )
  expect(view.getByText('The application will start')).toBeTruthy()
  expect(view.getByText(NOTICE)).toBeTruthy()

  const checkbox = view.getByRole('checkbox', {
    name: 'Import without starting',
  })
  expect(checkbox.getAttribute('aria-checked')).toBe('false')
  fireEvent.click(checkbox)
  expect(onStartChange.mock.calls).toEqual([[false]])
})

test('says what importing without starting does, and can be undone', () => {
  const onStartChange = mock((_start: boolean) => {})
  const view = render(
    <StartChoice notice={NOTICE} start={false} onStartChange={onStartChange} />
  )
  expect(view.getByText('The application will not start')).toBeTruthy()
  expect(view.queryByText(NOTICE)).toBeNull()
  expect(view.getByText(/Git push does not start it/)).toBeTruthy()
  fireEvent.click(view.getByRole('checkbox'))
  expect(onStartChange.mock.calls).toEqual([[true]])
})

test('still warns when the plan carries no notice', () => {
  const view = render(
    <StartChoice notice={null} start onStartChange={() => {}} />
  )
  expect(view.getByText(/starts the application in temps/)).toBeTruthy()
  expect(view.getByText(/runs in both places/)).toBeTruthy()
})

test('does not offer to import without starting when the server would ignore it', () => {
  const onStartChange = mock((_start: boolean) => {})
  const view = render(
    <StartChoice notice={undefined} start onStartChange={onStartChange} />
  )
  fireEvent.click(view.getByRole('checkbox'))
  expect(onStartChange.mock.calls).toEqual([])
  expect(view.getByText(/Update it to use this option/)).toBeTruthy()
})

test('the choice cannot change while the import runs', () => {
  const onStartChange = mock((_start: boolean) => {})
  const view = render(
    <StartChoice notice={NOTICE} start disabled onStartChange={onStartChange} />
  )
  fireEvent.click(view.getByRole('checkbox'))
  expect(onStartChange.mock.calls).toEqual([])
})

test('lists every workload and domain left out, with what to do', () => {
  const view = render(
    <LeftOut
      plan={{
        not_imported: [
          {
            name: 'worker',
            workload_id: 'app-2',
            reason: 'An import creates one temps project with one application',
            how_to_move: "Run the import again, pick 'worker'.",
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
      }}
    />
  )
  expect(view.getByText('Not imported (1)')).toBeTruthy()
  expect(view.getByText('worker')).toBeTruthy()
  expect(view.getByText(/Run the import again, pick 'worker'/)).toBeTruthy()
  expect(view.getByText('Domains left out (2)')).toBeTruthy()
  expect(view.getByText(/Keep the current path routing\./)).toBeTruthy()
  expect(view.getByText('worker.example.com')).toBeTruthy()
  expect(view.getByText(/It routes to 'worker'/)).toBeTruthy()
})

test('shows nothing when nothing is left out', () => {
  expect(render(<LeftOut plan={{}} />).container.textContent).toBe('')
})
