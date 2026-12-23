// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import type { RemoveNodeResponse } from '@/api/client/types.gen'
import {
  removedNodeNotice,
  removeNodeConsequences,
  retiredMembersNote,
} from './useNodeRemoval'

const replica = {
  service_id: 4,
  member: 'orders-node-2',
  member_role: 'replica',
  description: "postgres 'orders' (id 4) member 'orders-node-2' (replica)",
}

function text(node: ReturnType<typeof removeNodeConsequences>): string {
  return renderToStaticMarkup(<p>{node}</p>)
    .replace(/<[^>]+>/g, '')
    .replace(/&#x27;/g, "'")
    .replace(/&quot;/g, '"')
    .replace(/&amp;/g, '&')
}

test('a gone host’s removal names the members it retires and what happens to them', () => {
  const said = text(
    removeNodeConsequences(null, null, null, {
      members: [replica],
      servingContainers: 0,
    })
  )
  expect(said).toContain(
    "its cluster members cannot be moved: postgres 'orders' (id 4) member 'orders-node-2' (replica)"
  )
  expect(said).toContain('start its agent and move them instead')
  expect(said).toContain(
    'dropped from its cluster’s failover monitor and its container recorded as orphaned.'
  )
  expect(said).not.toContain('live deployments')
})

test('containers still serving there are named too, since the same forced removal records them', () => {
  const said = text(
    removeNodeConsequences(null, null, null, {
      members: [replica],
      servingContainers: 3,
    })
  )
  expect(said).toContain(
    'as are the 3 container(s) live deployments still have on it.'
  )
})

test('a serving or unconfirmed-container refusal of a gone host also names the members it retires', () => {
  const retiring = { members: [replica], servingContainers: 2 }
  const serving = text(
    removeNodeConsequences(
      null,
      null,
      { count: 2, environments: ['shop / production'] },
      retiring
    )
  )
  expect(serving).toContain('a drain cannot move the 2 container(s)')
  expect(serving).toContain('shop / production')
  expect(serving).toContain(
    "Removing it anyway also retires its cluster members: postgres 'orders' (id 4) member 'orders-node-2' (replica)"
  )

  const unconfirmed = text(
    removeNodeConsequences(
      null,
      { count: 1, lines: ['web-1 (abc123)'] },
      null,
      retiring
    )
  )
  expect(unconfirmed).toContain('could not confirm that 1 container(s)')
  expect(unconfirmed).toContain(
    "Removing it anyway also retires its cluster members: postgres 'orders' (id 4) member 'orders-node-2' (replica)"
  )

  // Without members to retire, the refusal says nothing about them.
  expect(
    text(
      removeNodeConsequences(null, null, { count: 2, environments: [] }, null)
    )
  ).not.toContain('cluster members')
})

test('without a gone host the plain removal text stays', () => {
  expect(text(removeNodeConsequences(null, null, null))).toContain(
    'Temps removes the containers it left on the node'
  )
})

test('a removal that retired cluster members warns, naming them and how to restore redundancy', () => {
  const notice = removedNodeNotice({
    retired_members: [
      "member 'orders-node-2' of service 'orders' (id 4), dropped from its cluster's monitor",
      "member 'ledger-node-3' of service 'ledger' (id 9); its cluster's monitor did not confirm the drop (timed out), so run `pg_autoctl drop node --force --name ledger-node-3` on the monitor",
    ],
  } as RemoveNodeResponse)
  expect(notice.description).toContain(
    "Cluster members retired with it: member 'orders-node-2' of service 'orders' (id 4), dropped from its cluster's monitor; member 'ledger-node-3'"
  )
  expect(notice.description).toContain(
    '`pg_autoctl drop node --force --name ledger-node-3`'
  )
  expect(notice.description).toContain(
    'Add a member on another node to each of these services to restore its redundancy.'
  )
})

test('retired members are named alongside lost environments', () => {
  const notice = removedNodeNotice({
    lost_environments: ['shop / production'],
    retired_members: ["member 'orders-node-2' of service 'orders' (id 4)"],
  } as RemoveNodeResponse)
  expect(notice.description).toContain('shop / production')
  expect(notice.description).toContain("member 'orders-node-2'")
})

test('a plain removal is a plain success', () => {
  expect(removedNodeNotice({} as RemoveNodeResponse)).toEqual({})
  expect(removedNodeNotice(undefined)).toEqual({})
})

test('a failed removal names the members it had already retired', () => {
  const note = retiredMembersNote({
    status: 409,
    title: 'Cluster Member Kept',
    retired_members: [
      "postgres 'orders' (id 4) member 'orders-node-2' (replica)",
    ],
  })
  expect(note).toContain(
    "Cluster members already retired before it stopped: postgres 'orders' (id 4) member 'orders-node-2' (replica)."
  )
  expect(note).toContain('Add a member on another node')
  expect(retiredMembersNote({ status: 409, retired_members: [] })).toBe(
    undefined
  )
  expect(retiredMembersNote({ status: 500 })).toBe(undefined)
  expect(retiredMembersNote(null)).toBe(undefined)
})
