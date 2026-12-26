// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import type { ProjectResponse } from '@/api/client'
import { getDeploymentApiAccessQueryKey } from '@/api/client/@tanstack/react-query.gen'
import { FlagsSetupGuide } from './FlagsSetupGuide'

const project = { id: 1, slug: 'sample-app' } as unknown as ProjectResponse

function render(mode: string, features: string[]) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  client.setQueryData(
    getDeploymentApiAccessQueryKey({ path: { project_id: 1 } }),
    {
      project_id: 1,
      mode,
      chosen: true,
      features,
      permissions: [],
      used_features: [],
      available_features: [],
    } as never
  )
  const html = renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <FlagsSetupGuide project={project} />
      </MemoryRouter>
    </QueryClientProvider>
  )
  client.clear()
  return html
}

test('says when the apps of the project cannot read flags, and where to allow it', () => {
  for (const html of [render('none', []), render('features', ['email'])]) {
    expect(html).toContain('apps cannot read flags')
    expect(html).toContain('/projects/sample-app/settings/deployment-tokens')
  }
  for (const html of [render('full', []), render('features', ['flags'])]) {
    expect(html).not.toContain('apps cannot read flags')
  }
})
