// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, mock, test } from 'bun:test'
import { cleanup, fireEvent, render } from '@testing-library/react'
import type { ExecuteImportResponse, StepResult } from '@/api/client/types.gen'
import { installBrowserWindow } from '@/test/dom'
import { ImportResult } from './ImportResult'

installBrowserWindow()
afterEach(cleanup)

function step(overrides: Partial<StepResult>): StepResult {
  return {
    step_id: 'create-service-db',
    step_title: "Create managed service 'db'",
    success: true,
    skipped: false,
    message: 'Created',
    created_resources: [],
    duration_seconds: 1,
    ...overrides,
  }
}

function result(
  status: ExecuteImportResponse['status'],
  step_results: StepResult[]
): ExecuteImportResponse {
  return {
    session_id: 's',
    status,
    project_id: 42,
    environment_id: 7,
    deployment_id: null,
    step_results,
  }
}

test('an import that was not started is not called completed or failed', () => {
  const onOpenProject = mock((_id: number) => {})
  const view = render(
    <ImportResult
      result={result('imported-not-started', [
        step({}),
        step({
          step_id: 'start-application',
          step_title: 'Start the imported application',
          skipped: true,
          message: 'To start it, press Deploy on the project page.',
        }),
      ])}
      onOpenProject={onOpenProject}
    />
  )
  expect(view.getByText('Imported, not started')).toBeTruthy()
  expect(view.getByText('What happened and what is next')).toBeTruthy()
  expect(view.getByText('(Skipped)')).toBeTruthy()
  expect(view.getByText(/press Deploy on the project page/)).toBeTruthy()
  expect(view.queryByText('Import completed')).toBeNull()
  expect(view.queryByText('Import failed')).toBeNull()
  fireEvent.click(view.getByRole('button', { name: 'Open project' }))
  expect(onOpenProject.mock.calls).toEqual([[42]])
})

test('a failed import is shown as failed with the step that failed', () => {
  const view = render(
    <ImportResult
      result={result('failed', [
        step({}),
        step({
          step_id: 'deploy-application',
          step_title: 'Deploy the imported application',
          success: false,
          message: 'Deployment did not succeed',
        }),
      ])}
      onOpenProject={() => {}}
    />
  )
  expect(view.getByText('Import failed')).toBeTruthy()
  expect(view.getByText('Deployment did not succeed')).toBeTruthy()
  // What did work is shown too: it exists and has to be kept or removed.
  expect(view.getByText(/Create managed service 'db'/)).toBeTruthy()
  expect(view.getByText('(Succeeded)')).toBeTruthy()
  expect(view.getByText('(Failed)')).toBeTruthy()
})

test('is never blank while the new project is being looked up', () => {
  const view = render(
    <ImportResult result={undefined} onOpenProject={() => {}} />
  )
  expect(view.getByRole('status').textContent).toBe(
    'Opening your new service...'
  )
  // Placeholders of the result, not a spinner.
  expect(view.container.querySelector('.animate-pulse')).not.toBeNull()
  expect(view.container.querySelector('.animate-spin')).toBeNull()
})

test('a running import is completed', () => {
  const view = render(
    <ImportResult
      result={result('completed', [step({})])}
      onOpenProject={() => {}}
    />
  )
  expect(view.getByText('Import completed')).toBeTruthy()
})
