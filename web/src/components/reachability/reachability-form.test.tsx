// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { zodResolver } from '@hookform/resolvers/zod'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { useState } from 'react'
import { useForm } from 'react-hook-form'
import { MemoryRouter } from 'react-router'
import type { SetupField } from '@/api/client'
import { Form, FormField, FormItem, FormMessage } from '@/components/ui/form'
import { applyValues, missingAnswers } from '@/lib/reachability'
import { installBrowserWindow } from '@/test/dom'
import { SetupFieldInput } from './SetupFieldInput'
import {
  reachabilityFormSchema,
  type ReachabilityFormValues,
} from './reachability-form'

installBrowserWindow()
afterEach(cleanup)

/** The optional choice a tunnel option asks (ADR 070 D1). */
const httpPolicy: SetupField = {
  key: 'http_policy',
  label: 'What it answers',
  help: null,
  kind: {
    type: 'choice',
    choices: [
      { value: 'https_only', label: 'HTTPS only (recommended)', help: null },
      { value: 'allow_http', label: 'Also plain HTTP on port 80', help: null },
    ],
  },
  required: false,
  placeholder: 'https_only',
}

test('an unanswered field, shown or left behind by another option, is valid', () => {
  const parsed = reachabilityFormSchema.safeParse({
    address: 'myapp.apps.example.com',
    principals: '',
    option: 'direct_manual_dns',
    values: { http_policy: undefined },
    confirmed: false,
  })
  expect(parsed.success).toBe(true)
})

test('answers to another option never reach the chosen one', () => {
  const answers = { http_policy: undefined, dns_provider_id: '3' }
  expect(missingAnswers([], answers)).toEqual([])
  expect(applyValues([], answers, 'myapp.apps.example.com')).toEqual({
    address: 'myapp.apps.example.com',
  })
})

/**
 * The page's form as far as this bug goes: the recommended tunnel option
 * shows its HTTP-policy choice, the user switches to the direct option,
 * which asks nothing, and submits.
 */
function Harness({ onSubmit }: { onSubmit: () => void }) {
  const [option, setOption] = useState('new_tunnel')
  const form = useForm<ReachabilityFormValues>({
    resolver: zodResolver(reachabilityFormSchema),
    defaultValues: {
      address: 'myapp.apps.example.com',
      principals: '',
      option,
      values: {},
      confirmed: false,
    },
  })
  return (
    <Form {...form}>
      <form onSubmit={form.handleSubmit(onSubmit)}>
        {option === 'new_tunnel' && (
          <SetupFieldInput
            field={httpPolicy}
            control={form.control}
            address="myapp.apps.example.com"
            token=""
          />
        )}
        <FormField
          control={form.control}
          name="values"
          render={() => (
            <FormItem>
              <FormMessage
                data-testid="values-message"
                label={(key) =>
                  key === httpPolicy.key ? httpPolicy.label : undefined
                }
              />
            </FormItem>
          )}
        />
        <button
          type="button"
          onClick={() => {
            setOption('direct_manual_dns')
            form.setValue('option', 'direct_manual_dns')
          }}
        >
          Direct
        </button>
        <button type="submit">Submit</button>
      </form>
    </Form>
  )
}

function renderHarness(onSubmit: () => void) {
  const queryClient = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  return render(
    <QueryClientProvider client={queryClient}>
      <MemoryRouter>
        <Harness onSubmit={onSubmit} />
      </MemoryRouter>
    </QueryClientProvider>
  )
}

test('the direct option submits after the tunnel option showed its choice', async () => {
  let submitted = 0
  const view = renderHarness(() => submitted++)
  expect(view.getByText('What it answers')).toBeTruthy()

  fireEvent.click(view.getByText('Direct'))
  fireEvent.click(view.getByText('Submit'))

  await waitFor(() => expect(submitted).toBe(1))
  expect(view.queryByTestId('values-message')).toBeNull()
  expect(view.container.textContent).not.toContain('undefined')
})
