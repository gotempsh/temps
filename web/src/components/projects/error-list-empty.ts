// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { GroupStatusView } from '@/components/error-tracking/saved-search-view'

/** What the error list says when nothing matches its filters. */
export interface ErrorListEmptyCopy {
  title: string
  description: string
  /** True when groups exist outside the selected environment. */
  offerAllEnvironments: boolean
}

function statusWord(status: GroupStatusView): string {
  return status === 'all' ? '' : `${status} `
}

/**
 * The empty list's copy. `elsewhere` is how many groups the same filters
 * find in every environment, read only when an environment is selected and
 * nothing matched in it: a DSN not tied to an environment stores groups
 * with none, which the default (production) view never lists.
 */
export function errorListEmptyCopy({
  status,
  rangeLabel,
  environmentName,
  elsewhere,
}: {
  status: GroupStatusView
  rangeLabel: string
  /** The selected environment's name, or undefined for all of them. */
  environmentName: string | undefined
  elsewhere: number | undefined
}): ErrorListEmptyCopy {
  if (
    environmentName !== undefined &&
    elsewhere !== undefined &&
    elsewhere > 0
  ) {
    return {
      title: `No ${statusWord(status)}errors in ${environmentName}`,
      description: `${elsewhere.toLocaleString()} ${
        elsewhere === 1 ? 'group matches' : 'groups match'
      } in other environments, or ${
        elsewhere === 1 ? 'has' : 'have'
      } none because their DSN is not tied to one.`,
      offerAllEnvironments: true,
    }
  }
  const scope =
    environmentName !== undefined ? ' for the selected environment' : ''
  if (status === 'unresolved') {
    return {
      title: 'No unresolved errors',
      description: `Nothing needs attention in the ${rangeLabel}${scope}.`,
      offerAllEnvironments: false,
    }
  }
  return {
    title:
      status === 'resolved' ? 'No resolved errors' : 'No errors in this period',
    description: `No ${statusWord(status)}error groups found in the ${rangeLabel}${scope}.`,
    offerAllEnvironments: false,
  }
}
