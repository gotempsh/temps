// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import type { ReactElement } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { MemoryRouter } from 'react-router'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type {
  PlacementNode,
  SandboxPlacementResponse,
  UserResponse,
} from '@/api/client'
import { getSandboxPlacementQueryKey } from '@/api/client/@tanstack/react-query.gen'
import { AuthContext } from '@/contexts/AuthContext-shared'
import {
  SandboxNodesCard,
  UnrequestedSandboxesFailWarning,
} from './SandboxNodesCard'
import { SandboxNodeBadge, SandboxNodeValue } from './SandboxNode'
import {
  allowedNodeIdsFromForm,
  automaticPlacementPreview,
  placementExcludesControlPlane,
  placementFormDirty,
  placementFormValues,
  sandboxCountLabel,
  sandboxRunningLabel,
} from './sandbox-placement'

const controlPlane: PlacementNode = {
  id: 0,
  name: 'control-plane',
  is_control_plane: true,
  status: 'active',
  allowed: true,
  eligible: true,
  reason: null,
  running_sandboxes: 1,
  stopped_sandboxes: 0,
  hosted_sandboxes: 1,
  live_sandboxes: 1,
  takes_unrequested_sandboxes: true,
}
const worker: PlacementNode = {
  id: 3,
  name: 'worker-1',
  is_control_plane: false,
  status: 'active',
  allowed: true,
  eligible: true,
  reason: null,
  running_sandboxes: 0,
  stopped_sandboxes: 0,
  hosted_sandboxes: 0,
  live_sandboxes: 0,
  takes_unrequested_sandboxes: true,
}
const AVAILABLE = { available: true, reason: null }

function renderCard(
  placement: SandboxPlacementResponse | undefined,
  role = 'admin'
) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  if (placement) client.setQueryData(getSandboxPlacementQueryKey(), placement)
  return renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <AuthContext.Provider
        value={{
          user: { id: 1, role } as unknown as UserResponse,
          isLoading: false,
          error: null,
          logout: async () => {},
          refetch: () => {},
        }}
      >
        <MemoryRouter>
          <SandboxNodesCard />
        </MemoryRouter>
      </AuthContext.Provider>
    </QueryClientProvider>
  )
}

describe('SandboxNodesCard', () => {
  test('is read-only for non-admins and says why', () => {
    const html = renderCard(
      {
        allowed_node_ids: null,
        nodes: [controlPlane, worker],
        automatic_placement: AVAILABLE,
      },
      'user'
    )
    expect(html).toContain(
      'Only administrators can change which nodes run sandboxes.'
    )
    // Every checkbox and the Save button are disabled.
    expect(html.match(/role="checkbox"[^>]*disabled=""/g)?.length).toBe(3)
    expect(html).toMatch(/type="submit" disabled="">Save<\/button>/)
  })

  test('onboards a single-node install towards adding a worker', () => {
    const html = renderCard({
      allowed_node_ids: null,
      nodes: [controlPlane],
      automatic_placement: AVAILABLE,
    })
    expect(html).toContain('Only the control plane is available.')
    expect(html).toContain('temps join')
    expect(html).toContain('href="/settings/nodes"')
  })

  test('warns what changes when the control plane is left out', () => {
    const html = renderCard({
      allowed_node_ids: [3],
      nodes: [controlPlane, worker],
      automatic_placement: AVAILABLE,
    })
    expect(html).toContain('The control plane will not take new sandboxes')
    expect(html).toContain('Fleet')
    expect(html).toContain('snapshots')
    expect(html).toContain('Managed AI application workspaces still always run')
  })

  test('no control-plane warning while every node is allowed', () => {
    const html = renderCard({
      allowed_node_ids: null,
      nodes: [controlPlane, worker],
      automatic_placement: AVAILABLE,
    })
    expect(html).not.toContain('The control plane will not take new sandboxes')
  })

  test('marks a dedicated node and says how to use it', () => {
    const html = renderCard({
      allowed_node_ids: null,
      nodes: [controlPlane, { ...worker, dedicated: true }],
      automatic_placement: AVAILABLE,
    })
    expect(html).toContain('Dedicated')
    expect(html).toContain('Only takes sandboxes that request it')
    expect(html).toContain('--node worker-1')
  })

  test('an ordinary worker carries no dedicated badge', () => {
    const html = renderCard({
      allowed_node_ids: null,
      nodes: [controlPlane, worker],
      automatic_placement: AVAILABLE,
    })
    expect(html).not.toContain('Only takes sandboxes that request it')
    expect(html).not.toContain('>Dedicated<')
  })

  test('shows why a node does not take new sandboxes', () => {
    const html = renderCard({
      allowed_node_ids: null,
      nodes: [
        controlPlane,
        { ...worker, eligible: false, reason: 'node address is plain http' },
      ],
      automatic_placement: AVAILABLE,
    })
    expect(html).toContain(
      'Not taking new sandboxes: node address is plain http'
    )
  })

  test('counts running and stopped sandboxes apart', () => {
    const html = renderCard({
      allowed_node_ids: null,
      nodes: [
        controlPlane,
        {
          ...worker,
          running_sandboxes: 2,
          stopped_sandboxes: 13,
          hosted_sandboxes: 15,
          live_sandboxes: 15,
        },
      ],
      automatic_placement: AVAILABLE,
    })
    expect(html).toContain('2 running · 13 stopped')
    expect(html).not.toContain('15 sandboxes')
  })

  test('puts a long count under the node name on narrow screens', () => {
    const html = renderCard({
      allowed_node_ids: null,
      nodes: [
        {
          ...worker,
          running_sandboxes: 2,
          stopped_sandboxes: 13,
          hosted_sandboxes: 16,
          live_sandboxes: 16,
        },
      ],
      automatic_placement: AVAILABLE,
    })
    expect(html).toContain('2 running · 13 stopped · 1 starting')
    const row = html.match(/data-testid="sandbox-node-row" class="([^"]*)"/)
    expect(row?.[1].split(' ')).toEqual(
      expect.arrayContaining(['flex-col', 'sm:flex-row'])
    )
    const count = html.match(/data-testid="sandbox-node-count" class="([^"]*)"/)
    // Never refuses to shrink at phone width.
    expect(count?.[1].split(' ')).not.toContain('shrink-0')
    expect(count?.[1].split(' ')).toContain('sm:shrink-0')
  })

  test('warns that creates without a node fail when only a dedicated worker is allowed', () => {
    const dedicated = {
      ...worker,
      dedicated: true,
      takes_unrequested_sandboxes: false,
    }
    const html = renderCard({
      allowed_node_ids: [3],
      nodes: [controlPlane, dedicated],
      automatic_placement: {
        available: false,
        reason: 'new sandboxes created without a node will fail: dedicated',
      },
    })
    expect(html).toContain('New sandboxes created without a node will fail')
    expect(html).toContain('The allowed workers are dedicated')
    // The misleading "will go to the allowed worker" text is not shown.
    expect(html).not.toContain('will go to the allowed worker')
  })

  test('shows the server reason for the saved list when the preview fails too', () => {
    const reason =
      'worker-1 is offline, and the control plane runs no workloads'
    const html = renderCard({
      allowed_node_ids: [3],
      nodes: [
        controlPlane,
        { ...worker, status: 'offline', takes_unrequested_sandboxes: false },
      ],
      automatic_placement: { available: false, reason },
    })
    expect(html).toContain('New sandboxes created without a node will fail')
    expect(html).toContain(reason)
  })

  test('loads with skeleton rows, not text', () => {
    const html = renderCard(undefined)
    expect(html).not.toContain('Loading nodes')
    expect(html.match(/sandbox-node-skeleton-row/g)).toHaveLength(2)
  })
})

describe('sandbox placement form', () => {
  const data: SandboxPlacementResponse = {
    allowed_node_ids: [3, 0, 42],
    nodes: [controlPlane, worker],
    automatic_placement: AVAILABLE,
  }

  test('drops ids of removed nodes and sorts the selection', () => {
    expect(placementFormValues(data)).toEqual({
      allowAll: false,
      selected: [0, 3],
    })
    expect(
      placementFormValues({
        allowed_node_ids: null,
        nodes: [controlPlane, worker],
        automatic_placement: AVAILABLE,
      })
    ).toEqual({ allowAll: true, selected: [0, 3] })
  })

  test('always sends allowed_node_ids explicitly', () => {
    expect(allowedNodeIdsFromForm({ allowAll: true, selected: [3] })).toBeNull()
    expect(
      allowedNodeIdsFromForm({ allowAll: false, selected: [3, 0] })
    ).toEqual([0, 3])
    expect(allowedNodeIdsFromForm({ allowAll: false, selected: [] })).toEqual(
      []
    )
  })

  test('dirty compares sets, not order', () => {
    const saved = {
      allowed_node_ids: [3, 0],
      nodes: [controlPlane, worker],
      automatic_placement: AVAILABLE,
    }
    expect(
      placementFormDirty(saved, { allowAll: false, selected: [0, 3] })
    ).toBe(false)
    expect(placementFormDirty(saved, { allowAll: false, selected: [3] })).toBe(
      true
    )
    expect(
      placementFormDirty(saved, { allowAll: true, selected: [0, 3] })
    ).toBe(true)
    expect(
      placementFormDirty(
        {
          allowed_node_ids: null,
          nodes: [controlPlane],
          automatic_placement: AVAILABLE,
        },
        { allowAll: true, selected: [] }
      )
    ).toBe(false)
  })

  test('flags a selection without the control plane', () => {
    expect(
      placementExcludesControlPlane({ allowAll: false, selected: [3] })
    ).toBe(true)
    expect(
      placementExcludesControlPlane({ allowAll: false, selected: [0, 3] })
    ).toBe(false)
    expect(
      placementExcludesControlPlane({ allowAll: true, selected: [3] })
    ).toBe(false)
    // Nothing selected has its own "nobody can create sandboxes" message.
    expect(
      placementExcludesControlPlane({ allowAll: false, selected: [] })
    ).toBe(false)
  })
})

describe('automatic placement preview', () => {
  const dedicated = {
    ...worker,
    dedicated: true,
    takes_unrequested_sandboxes: false,
  }

  test('only a dedicated worker allowed leaves creates without a node nowhere', () => {
    expect(
      automaticPlacementPreview([controlPlane, dedicated], {
        allowAll: false,
        selected: [3],
      })
    ).toEqual({ available: false, cause: 'dedicated' })
  })

  test('a server that does not report the capability gets no warning', () => {
    // An older server's response has no takes_unrequested_sandboxes.
    const { takes_unrequested_sandboxes: _, ...olderControlPlane } =
      controlPlane
    const { takes_unrequested_sandboxes: __, ...olderWorker } = worker
    expect(
      automaticPlacementPreview([olderControlPlane, olderWorker], {
        allowAll: true,
        selected: [],
      })
    ).toEqual({ available: true })
    expect(
      automaticPlacementPreview([olderControlPlane, olderWorker], {
        allowAll: false,
        selected: [3],
      })
    ).toEqual({ available: true })
  })

  test('the control plane or an ordinary worker takes them', () => {
    const nodes = [controlPlane, dedicated, { ...worker, id: 4 }]
    expect(
      automaticPlacementPreview(nodes, { allowAll: false, selected: [0, 3] })
    ).toEqual({ available: true })
    expect(
      automaticPlacementPreview(nodes, { allowAll: false, selected: [3, 4] })
    ).toEqual({ available: true })
    expect(
      automaticPlacementPreview(nodes, { allowAll: true, selected: [] })
    ).toEqual({
      available: true,
    })
  })

  test('an empty selection has its own message', () => {
    expect(
      automaticPlacementPreview([controlPlane], {
        allowAll: false,
        selected: [],
      })
    ).toEqual({ available: true })
  })

  test('an allowed worker that is offline is not dedicated, but still takes nothing', () => {
    expect(
      automaticPlacementPreview(
        [controlPlane, { ...worker, takes_unrequested_sandboxes: false }],
        { allowAll: false, selected: [3] }
      )
    ).toEqual({ available: false, cause: 'unavailable' })
  })

  test('a dedicated worker with an offline ordinary worker is not "all dedicated"', () => {
    const offline = { ...worker, id: 4, takes_unrequested_sandboxes: false }
    expect(
      automaticPlacementPreview([controlPlane, dedicated, offline], {
        allowAll: false,
        selected: [3, 4],
      })
    ).toEqual({ available: false, cause: 'mixed' })
  })
})

describe('unrequested sandboxes warning', () => {
  const render = (node: ReactElement) => renderToStaticMarkup(node)

  test('mixed selections say naming the offline node fails too', () => {
    const html = render(<UnrequestedSandboxesFailWarning cause="mixed" />)
    expect(html).toContain('Name a dedicated worker')
    expect(html).not.toContain('The allowed workers are dedicated')
  })

  test('the saved reason is shown even when the preview also fails', () => {
    const reason = 'worker-2 is offline and the control plane runs no workloads'
    const html = render(
      <UnrequestedSandboxesFailWarning
        cause="unavailable"
        savedReason={reason}
      />
    )
    expect(html).toContain(reason)
    // The server's reason replaces the generic one, not the other way round.
    expect(html).not.toContain('None of the allowed nodes can take')
  })

  test('the saved reason stands alone when the preview would succeed', () => {
    const html = render(
      <UnrequestedSandboxesFailWarning
        cause={null}
        savedReason="worker-2 is offline"
      />
    )
    expect(html).toContain('worker-2 is offline')
  })
})

describe('sandbox count label', () => {
  test('names running and stopped sandboxes', () => {
    const count = (running: number, stopped: number, hosted: number) =>
      sandboxCountLabel({
        running_sandboxes: running,
        stopped_sandboxes: stopped,
        hosted_sandboxes: hosted,
      })
    expect(count(2, 13, 15)).toBe('2 running · 13 stopped')
    expect(count(0, 3, 3)).toBe('0 running · 3 stopped')
    expect(count(1, 0, 1)).toBe('1 running')
    expect(count(1, 0, 2)).toBe('1 running · 1 starting')
    expect(count(0, 0, 0)).toBe('No sandboxes')
  })

  test('a total from an older server is shown as a total, never as running', () => {
    // Such a response has only live_sandboxes, which counts stopped ones too.
    const older = (live: number) =>
      ({ live_sandboxes: live }) as unknown as PlacementNode
    expect(sandboxCountLabel(older(15))).toBe('15 sandboxes')
    expect(sandboxCountLabel(older(1))).toBe('1 sandbox')
    expect(sandboxCountLabel(older(0))).toBe('No sandboxes')
    expect(sandboxRunningLabel(older(15))).toBe('15 sandboxes')
    expect(sandboxRunningLabel(older(15))).not.toContain('running')
    expect(sandboxRunningLabel({ ...worker, running_sandboxes: 2 })).toBe(
      '2 running'
    )
  })
})

describe('sandbox node display', () => {
  const render = (node: ReactElement) =>
    renderToStaticMarkup(<MemoryRouter>{node}</MemoryRouter>)

  test('the list badge only appears for worker sandboxes', () => {
    expect(
      render(
        <SandboxNodeBadge
          sandbox={{ node_id: null, node_name: 'control-plane' }}
          canOpenNode
        />
      )
    ).toBe('')
  })

  test('the list badge links to the node for admins only', () => {
    const admin = render(
      <SandboxNodeBadge
        sandbox={{ node_id: 3, node_name: 'worker-1' }}
        canOpenNode
      />
    )
    expect(admin).toContain('href="/settings/nodes/3"')
    expect(admin).toContain('worker-1')
    const user = render(
      <SandboxNodeBadge
        sandbox={{ node_id: 3, node_name: 'worker-1' }}
        canOpenNode={false}
      />
    )
    expect(user).not.toContain('href=')
    expect(user).toContain('worker-1')
  })

  test('the detail fact names the control plane or the worker', () => {
    expect(
      render(
        <SandboxNodeValue
          sandbox={{ node_id: null, node_name: 'control-plane' }}
          canOpenNode
        />
      )
    ).toBe('Control plane')
    expect(
      render(
        <SandboxNodeValue
          sandbox={{ node_id: 3, node_name: 'worker-1' }}
          canOpenNode
        />
      )
    ).toContain('href="/settings/nodes/3"')
    expect(
      render(
        <SandboxNodeValue
          sandbox={{ node_id: 3, node_name: 'worker-1' }}
          canOpenNode={false}
        />
      )
    ).toBe('worker-1')
  })
})
