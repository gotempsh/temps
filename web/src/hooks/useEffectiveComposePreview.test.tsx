// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, render, waitFor } from '@testing-library/react'
import type { ComposeSecurityResponse } from '@/api/client'
import type { ComposePreviewRepository } from '@/lib/compose-preview'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { useEffectiveComposePreview } from './useEffectiveComposePreview'

installBrowserWindow()
afterEach(cleanup)

const publicRepository: ComposePreviewRepository = {
  kind: 'public',
  provider: 'github',
  owner: 'example',
  repo: 'shop',
}

function security(
  disabled: string[],
  pinned: string[]
): ComposeSecurityResponse {
  return {
    policy: { disabled_checks: disabled },
    host_pinned_checks: pinned,
  } as unknown as ComposeSecurityResponse
}

function Probe(props: {
  repository: ComposePreviewRepository | null
  security: ComposeSecurityResponse | undefined
}) {
  const query = useEffectiveComposePreview({
    projectId: 42,
    request: {
      path: 'docker-compose.yml',
      composeOverride: 'include: [common.yml]',
      excludedServices: [],
    },
    enabled: true,
    ...props,
  })
  return <p>{query.isSuccess ? 'previewed' : 'waiting'}</p>
}

function previews() {
  const bodies: Record<string, unknown>[] = []
  const answer = async (request: Request) => {
    bodies.push(await request.json())
    return jsonResponse({
      path: 'docker-compose.yml',
      effectiveCompose: '',
      enabledServices: [],
      disabledServices: [],
      redactedValues: 0,
    })
  }
  mockApi({
    'POST /git/public/github/example/shop/compose-file': answer,
    'POST /repositories/7/compose-file/preview': answer,
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  const wrap = (props: Parameters<typeof Probe>[0]) => (
    <QueryClientProvider client={client}>
      <Probe {...props} />
    </QueryClientProvider>
  )
  return { bodies, wrap }
}

test('a public preview does not apply an exception the host policy suspends', async () => {
  const { bodies, wrap } = previews()
  const stored = security(['include', 'gpu'], ['include'])
  render(wrap({ repository: publicRepository, security: stored }))

  await waitFor(() => expect(bodies).toHaveLength(1))
  expect(bodies[0].previewPolicy).toEqual({ disabled_checks: ['gpu'] })
  // The stored policy is what a later edit sends back, so it stays whole.
  expect(stored.policy.disabled_checks as string[]).toEqual(['include', 'gpu'])
})

test('a check that becomes pinned makes a new preview instead of reusing the passed one', async () => {
  const { bodies, wrap } = previews()
  const view = render(
    wrap({ repository: publicRepository, security: security(['include'], []) })
  )
  await waitFor(() => expect(view.getByText('previewed')).toBeTruthy())
  expect(bodies[0].previewPolicy).toEqual({ disabled_checks: ['include'] })

  view.rerender(
    wrap({
      repository: publicRepository,
      security: security(['include'], ['include']),
    })
  )
  await waitFor(() => expect(bodies).toHaveLength(2))
  expect(bodies[1].previewPolicy).toEqual({ disabled_checks: [] })
})

test('a connected preview names the project; a public one never does', async () => {
  const { bodies, wrap } = previews()
  const view = render(
    wrap({
      repository: { kind: 'connected', repositoryId: 7 },
      security: security([], []),
    })
  )
  await waitFor(() => expect(bodies).toHaveLength(1))
  expect(bodies[0].projectId).toBe(42)

  view.rerender(
    wrap({ repository: publicRepository, security: security([], []) })
  )
  await waitFor(() => expect(bodies).toHaveLength(2))
  expect('projectId' in bodies[1]).toBe(false)
})

test('nothing is previewed before the policy or the repository is known', async () => {
  const { bodies, wrap } = previews()
  const view = render(
    wrap({ repository: publicRepository, security: undefined })
  )
  view.rerender(wrap({ repository: null, security: security([], []) }))
  await new Promise((resolve) => setTimeout(resolve, 50))
  expect(bodies).toHaveLength(0)
})
