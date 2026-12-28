// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

// The names Temps removed from uploaded images, as the banner, the card and the
// server page all read them. Shared by the tests beside each of the three.

import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { render } from '@testing-library/react'
import type { ReactNode } from 'react'
import { MemoryRouter } from 'react-router'
import { listUploadedImageNamesQueryKey } from '@/api/client/@tanstack/react-query.gen'
import type { ServerImageNamesResponse } from '@/api/client/types.gen'
import { AuthContext } from '@/contexts/AuthContext-shared'

/** A server that finished: three names removed, one kept. */
export const done: ServerImageNamesResponse = {
  node_id: 0,
  completed_at: '2026-12-27T12:00:00Z',
  removed_count: 3,
  removed: [
    { name: 'web:1', image_id: 'sha256:aa' },
    { name: 'web:2', image_id: 'sha256:bb' },
  ],
  kept_count: 1,
  kept: [
    {
      name: 'tool:1',
      image_id: 'sha256:aa',
      reason: 'container',
      container: 'helper',
    },
  ],
}

/** A server that could not be asked. */
export const away: ServerImageNamesResponse = {
  node_id: 3,
  node_name: 'worker-3',
  last_error: 'the server is offline',
  removed_count: 0,
  removed: [],
  kept_count: 0,
  kept: [],
}

/** Renders `content` for a signed-in user, with `servers` as the stored answer. */
export function showWithImageNames(
  content: ReactNode,
  servers: ServerImageNamesResponse[],
  role = 'admin',
  client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
) {
  client.setQueryData(listUploadedImageNamesQueryKey(), { servers })
  return render(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <AuthContext.Provider
          value={{
            user: {
              id: 1,
              name: 'Operator',
              username: 'operator',
              avatar_url: '',
              mfa_enabled: false,
              role,
            },
            isLoading: false,
            error: null,
            logout: async () => {},
            refetch: () => {},
          }}
        >
          {content}
        </AuthContext.Provider>
      </MemoryRouter>
    </QueryClientProvider>
  )
}
