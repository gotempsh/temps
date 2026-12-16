// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { ContextType } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { MemoryRouter } from 'react-router'
import type { ProguardMappingPageResponse, ProjectResponse } from '@/api/client'
import { listProguardMappingsQueryKey } from '@/api/client/@tanstack/react-query.gen'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { installBrowserWindow } from '@/test/dom'
import { ProguardMappings } from './ProguardMappings'
import { uploadCommands, waitingFor } from './proguard-mappings'

installBrowserWindow()

const UUID = '3f1c2e4d-0a1b-4c2d-8e3f-112233445566'
const project = { id: 3, slug: 'shop' } as ProjectResponse

const page = (total: number): ProguardMappingPageResponse => ({
  data: [],
  page: 1,
  page_size: 1,
  total_count: total,
  max_mappings: 100,
  max_mapping_bytes: 52_428_800,
})

function render(url: string, lookup?: ProguardMappingPageResponse) {
  const client = new QueryClient()
  if (lookup) {
    client.setQueryData(
      listProguardMappingsQueryKey({
        path: { project_id: 3 },
        query: { uuid: UUID, page: 1, page_size: 1 },
      }),
      lookup
    )
  }
  return renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={[url]}>
        <ProguardMappings project={project} />
      </MemoryRouter>
    </QueryClientProvider>
  )
}

describe('waitingFor', () => {
  test('reads the mapping and the group to return to', () => {
    expect(
      waitingFor(new URLSearchParams(`mapping=${UUID.toUpperCase()}&from=12`))
    ).toEqual({ uuid: UUID, fromGroupId: 12 })
  })

  test('ignores a malformed UUID or group', () => {
    expect(waitingFor(new URLSearchParams('mapping=abc&from=12'))).toEqual({
      uuid: null,
      fromGroupId: null,
    })
    expect(waitingFor(new URLSearchParams(`mapping=${UUID}&from=-1`))).toEqual({
      uuid: UUID,
      fromGroupId: null,
    })
  })
})

describe('uploadCommands', () => {
  test('fill in the server, the project and the UUID a crash names', () => {
    const { sentryCli, gradle } = uploadCommands(
      'https://temps.example.test',
      'shop',
      UUID
    )
    expect(sentryCli).toContain(
      'SENTRY_URL=https://temps.example.test sentry-cli upload-proguard'
    )
    expect(sentryCli).toContain('--org temps --project shop')
    expect(sentryCli).toContain(`--uuid ${UUID}`)
    expect(gradle).toContain('projectName.set("shop")')
    expect(gradle).toContain('autoUploadProguardMapping.set(true)')
    expect(
      uploadCommands('https://x.test', 'shop', null).sentryCli
    ).not.toContain('--uuid')
  })
})

describe('ProguardMappings', () => {
  test('without a crash to wait for it shows the instructions only', () => {
    const html = render('/projects/shop/errors/source-maps')
    expect(html).toContain('id="proguard-mappings"')
    expect(html).toContain('ProGuard and R8 mappings')
    expect(html).toContain('Keeps the newest 100, up to 50 MiB each.')
    expect(html).toContain('--project shop')
    expect(html).toContain(
      'href="/projects/shop/errors/source-maps/credentials"'
    )
    expect(html).not.toContain('Waiting for mapping')
  })

  test('a crash that linked here waits for its mapping', () => {
    const html = render(
      `/projects/shop/errors/source-maps?mapping=${UUID}&from=12`,
      page(0)
    )
    expect(html).toContain('Waiting for mapping')
    expect(html).toContain(UUID)
    expect(html).toContain('stored crashes are deobfuscated when it arrives')
    expect(html).toContain('href="/projects/shop/errors/12"')
  })

  test('once the mapping is stored it says so, with the way back', () => {
    const html = render(
      `/projects/shop/errors/source-maps?mapping=${UUID}&from=12`,
      page(1)
    )
    expect(html).toContain('Mapping received')
    expect(html).not.toContain('Waiting for mapping')
    expect(html).toContain('Back to error')
  })
})

describe('deleting a mapping', () => {
  const listed = {
    data: [
      {
        id: 5,
        uuid: UUID,
        name: 'mapping.txt',
        size_bytes: 1024,
        checksum: 'abc',
        created_at: '2026-12-06T10:00:00Z',
      },
    ],
    page: 1,
    page_size: 20,
    total_count: 1,
    max_mappings: 100,
    max_mapping_bytes: 52_428_800,
  }
  const renderAs = (role: string) => {
    const client = new QueryClient()
    client.setQueryData(
      listProguardMappingsQueryKey({
        path: { project_id: 3 },
        query: { page: 1, page_size: 20 },
      }),
      listed
    )
    return renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <AuthContext.Provider
          value={
            { user: { id: 1, role } } as unknown as NonNullable<
              ContextType<typeof AuthContext>
            >
          }
        >
          <MemoryRouter initialEntries={['/projects/shop/errors/source-maps']}>
            <ProguardMappings project={project} />
          </MemoryRouter>
        </AuthContext.Provider>
      </QueryClientProvider>
    )
  }

  test('every role with error_tracking:write may delete, platform_admin included', () => {
    for (const role of ['admin', 'platform_admin', 'user']) {
      expect(renderAs(role)).toContain(`Delete mapping ${UUID}`)
    }
  })

  test('a reader only lists mappings', () => {
    for (const role of ['reader', 'api_reader']) {
      expect(renderAs(role)).not.toContain(`Delete mapping ${UUID}`)
    }
  })
})
