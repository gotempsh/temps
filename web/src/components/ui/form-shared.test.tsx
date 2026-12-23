// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { cleanup, render, waitFor } from '@testing-library/react'
import { useEffect } from 'react'
import { useForm } from 'react-hook-form'
import { installBrowserWindow } from '@/test/dom'
import { Form, FormField, FormItem, FormMessage } from './form'
import { fieldErrorText } from './form-shared'

installBrowserWindow()
afterEach(cleanup)

test('a field error with a message says it', () => {
  expect(fieldErrorText({ type: 'custom', message: 'Pick one.' }, 'x')).toBe(
    'Pick one.'
  )
})

test('an error on a record names each nested field and what is wrong', () => {
  const error = {
    http_policy: { type: 'invalid_type', message: 'Expected text.' },
    gate: { teams: { type: 'custom', message: 'Pick a team.' } },
  }
  expect(fieldErrorText(error, 'values')).toBe(
    'http_policy: Expected text. gate.teams: Pick a team.'
  )
  expect(
    fieldErrorText(error, 'values', (path) =>
      path === 'http_policy' ? 'What it answers' : undefined
    )
  ).toBe('What it answers: Expected text. gate.teams: Pick a team.')
})

test('an error that says nothing still names its field', () => {
  expect(fieldErrorText({ type: 'custom' }, 'values')).toBe(
    'values is not valid.'
  )
  expect(fieldErrorText({ type: 'custom', message: '' }, 'values')).toBe(
    'values is not valid.'
  )
  expect(fieldErrorText(undefined, 'values')).toBeNull()
})

type Values = { values: Record<string, string> }

function Nested() {
  const form = useForm<Values>({ defaultValues: { values: {} } })
  useEffect(() => {
    form.setError('values.http_policy', {
      type: 'invalid_type',
      message: 'Expected text, got nothing.',
    })
  }, [form])
  return (
    <Form {...form}>
      <FormField
        control={form.control}
        name="values"
        render={() => (
          <FormItem>
            <FormMessage
              data-testid="message"
              label={(key) =>
                key === 'http_policy' ? 'What it answers' : undefined
              }
            />
          </FormItem>
        )}
      />
    </Form>
  )
}

test('FormMessage on a record with a nested error never shows undefined', async () => {
  const view = render(<Nested />)
  await waitFor(() =>
    expect(view.getByTestId('message').textContent).toBe(
      'What it answers: Expected text, got nothing.'
    )
  )
})
