// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { removeNodeConsequences } from './useNodeRemoval'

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

test('without a gone host the plain removal text stays', () => {
  expect(text(removeNodeConsequences(null, null, null))).toContain(
    'Temps removes the containers it left on the node'
  )
})
