// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { AreaTranslator, TextKey } from '@/i18n'
import { rowStateLabel, type TreeState } from '@/lib/entity-tree'

/**
 * The words of a tree row's state in the language of the console.
 *
 * `lib/entity-tree.ts` and `lib/reach-summary.ts` say a state in English and
 * count by those words, so the words are looked up here, where they are
 * shown. A test runs every state they can say through this list.
 */
const STATES: Record<string, TextKey<'shell'>> = {
  healthy: 'state.healthy',
  unhealthy: 'state.unhealthy',
  up: 'state.up',
  degraded: 'state.degraded',
  down: 'state.down',
  'not deployed': 'state.notDeployed',
  running: 'state.running',
  failed: 'state.failed',
  'node lost': 'state.nodeLost',
  starting: 'state.starting',
  stopped: 'state.stopped',
  active: 'state.active',
  'renewal failed': 'state.renewalFailed',
  pending: 'state.pending',
  conflict: 'state.conflict',
  draining: 'state.draining',
  drained: 'state.drained',
  offline: 'state.offline',
  reachable: 'state.reachable',
  'reachable on your network': 'state.reachableNetwork',
  'reachable on this computer': 'state.reachableComputer',
  'reachable on the server only': 'state.reachableServer',
  'not reachable from the internet': 'state.notReachableInternet',
  'partly reachable': 'state.partlyReachable',
  'not reachable': 'state.notReachable',
  'this computer only': 'state.computerOnly',
  'the server only': 'state.serverOnly',
}

const PART_REACHABLE = /^(\d+) of (\d+) reachable( on your network)?$/
const COUNTED = /^(\d+) (.+)$/

/** One state's words, or `undefined` for one this list does not know. */
export function translateState(
  t: AreaTranslator<'shell'>,
  label: string
): string | undefined {
  const known = STATES[label.toLowerCase()]
  if (known) return t(known)
  const part = PART_REACHABLE.exec(label)
  if (part)
    return t(part[3] ? 'state.partNetwork' : 'state.part', {
      count: part[1],
      total: part[2],
    })
  const counted = COUNTED.exec(label)
  const state = counted && translateState(t, counted[2])
  return state ? t('state.counted', { state, count: counted[1] }) : undefined
}

export function rowStateText(
  t: AreaTranslator<'shell'>,
  state: TreeState
): string {
  // English is how the state is already said.
  if (t.locale === 'en') return rowStateLabel(state)
  const words = (label: string) => translateState(t, label) ?? label
  return state.reach
    ? `${words(state.label)} · ${words(state.reach.label)}`
    : words(state.label)
}
