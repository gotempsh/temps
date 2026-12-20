// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { createContext, useContext } from 'react'
import type { ServiceIconProps } from '@/components/project/ServiceIcon'

export type BreadcrumbItem = {
  label: string
  href?: string
  /** The project this crumb names, for its `ServiceIcon`. */
  service?: ServiceIconProps['service']
}

/**
 * Carries each project crumb's `service` over from the trail being replaced.
 *
 * A project's page sets its crumb with the project's details, for its icon;
 * the pages nested under it (a deployment, Revenue) replace the whole trail
 * with a crumb that names the same project by its slug or path but has no
 * details. Without this the crumb's icon disappears on those pages.
 *
 * A crumb takes the details only from a crumb of the previous trail with the
 * same label or the same link, so another project's crumb never inherits them.
 */
export function keepProjectIcons(
  previous: BreadcrumbItem[],
  next: BreadcrumbItem[]
): BreadcrumbItem[] {
  const described = previous.filter((item) => item.service !== undefined)
  if (described.length === 0) return next
  return next.map((item) => {
    if (item.service !== undefined) return item
    const match = described.find(
      (known) =>
        known.label === item.label ||
        (item.href !== undefined && known.href === item.href)
    )
    return match ? { ...item, service: match.service } : item
  })
}

export type BreadcrumbContextType = {
  breadcrumbs: BreadcrumbItem[]
  setBreadcrumbs: (items: BreadcrumbItem[]) => void
}

export const BreadcrumbContext = createContext<
  BreadcrumbContextType | undefined
>(undefined)

export function useBreadcrumbs() {
  const context = useContext(BreadcrumbContext)
  if (context === undefined) {
    throw new Error('useBreadcrumbs must be used within a BreadcrumbProvider')
  }
  return context
}
