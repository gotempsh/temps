// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { ReactElement } from 'react'

import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { LabelRequestBadge, NodeLabelRequest } from './NodeLabelRequest'

afterEach(cleanup)

function show(element: ReactElement) {
  return render(
    <QueryClientProvider client={new QueryClient()}>
      {element}
    </QueryClientProvider>
  )
}

test('a node that asks for nothing shows nothing to approve', () => {
  const view = show(
    <>
      <NodeLabelRequest
        nodeId={7}
        labels={{ region: 'eu' }}
        requested={undefined}
      />
      <LabelRequestBadge node={{}} />
    </>
  )
  expect(view.queryByText('Approve labels')).toBeNull()
  expect(view.queryByText('Labels to approve')).toBeNull()
})

test('approving sends exactly the labels that were shown', async () => {
  const requested = { region: 'us', gpu: 'true' }
  let sent: unknown
  mockApi({
    'POST /internal/nodes/7/labels/approve': async (request: Request) => {
      sent = await request.json()
      return jsonResponse({ node_id: 7, labels: requested })
    },
  })
  const view = show(
    <>
      <NodeLabelRequest
        nodeId={7}
        labels={{ region: 'eu', zone: 'a' }}
        requested={requested}
      />
      <LabelRequestBadge node={{ reported_labels: requested }} />
    </>
  )
  expect(view.getByText('Labels to approve')).toBeTruthy()
  expect(view.getByText('+ gpu=true')).toBeTruthy()
  expect(view.getByText('region: eu → us')).toBeTruthy()
  expect(view.getByText('- zone=a')).toBeTruthy()

  fireEvent.click(view.getByText('Approve labels'))
  await waitFor(() => expect(sent).toEqual({ labels: requested }))
})
