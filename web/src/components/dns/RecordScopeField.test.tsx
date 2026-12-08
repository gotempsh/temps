// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { zodResolver } from '@hookform/resolvers/zod'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { useForm } from 'react-hook-form'
import { z } from 'zod'
import { Form } from '@/components/ui/form'
import { parseRecordScope, recordScopeSchema } from '@/lib/record-scope'
import { installBrowserWindow } from '@/test/dom'
import { RecordScopeField } from './RecordScopeField'

installBrowserWindow()
afterEach(cleanup)

const schema = z.object({ record_scope: recordScopeSchema })

function Harness({ onSubmit }: { onSubmit: (entries: string[]) => void }) {
  const form = useForm<z.infer<typeof schema>>({
    resolver: zodResolver(schema),
    defaultValues: { record_scope: '' },
  })
  return (
    <Form {...form}>
      <form
        onSubmit={form.handleSubmit((data) =>
          onSubmit(parseRecordScope(data.record_scope).entries)
        )}
      >
        <RecordScopeField control={form.control} />
        <button type="submit">Save</button>
      </form>
    </Form>
  )
}

test('shows an example of what the scope does', () => {
  const view = render(<Harness onSubmit={() => {}} />)
  expect(view.getByText('Only manage records under')).toBeTruthy()
  expect(view.getByPlaceholderText('apps.example.com')).toBeTruthy()
  expect(view.container.textContent).toContain(
    'never adds, changes or removes anything else in example.com'
  )
})

test('submits the domains typed, normalized', async () => {
  let submitted: string[] | null = null
  const view = render(<Harness onSubmit={(e) => (submitted = e)} />)
  fireEvent.change(view.getByPlaceholderText('apps.example.com'), {
    target: { value: 'Apps.Example.com.' },
  })
  fireEvent.click(view.getByText('Save'))
  await waitFor(() => expect(submitted).toEqual(['apps.example.com']))
})

test('says which entry is not a domain and does not submit', async () => {
  let submitted = false
  const view = render(<Harness onSubmit={() => (submitted = true)} />)
  fireEvent.change(view.getByPlaceholderText('apps.example.com'), {
    target: { value: '*.apps.example.com' },
  })
  fireEvent.click(view.getByText('Save'))
  await waitFor(() =>
    expect(
      view.getByText('Not a domain like apps.example.com: *.apps.example.com.')
    ).toBeTruthy()
  )
  expect(submitted).toBe(false)
})
