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
 * Gives each crumb without project details the details of a known project
 * crumb with the same label or the same link.
 *
 * A project's page sets its crumb with the project's details, for its icon;
 * the pages nested under it (a deployment, Revenue) replace the whole trail
 * with a crumb that names the same project by its slug or path but has no
 * details. Without this the crumb's icon disappears on those pages.
 * `known` holds the crumbs of the last trail that carried details, so they
 * survive a page in between whose trail names no project at all.
 *
 * Another project's crumb never matches, so it never inherits them.
 */
export function keepProjectIcons(
  known: BreadcrumbItem[],
  next: BreadcrumbItem[]
): BreadcrumbItem[] {
  const described = known.filter((item) => item.service !== undefined)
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

/**
 * The project crumbs to remember after a page sets `trail`: the crumbs it
 * gave the project's details itself when it has any, else the ones
 * remembered before. Pass the trail as the page set it, before
 * `keepProjectIcons`, so inherited details are never remembered.
 */
export function rememberProjectCrumbs(
  known: BreadcrumbItem[],
  trail: BreadcrumbItem[]
): BreadcrumbItem[] {
  const described = trail.filter((item) => item.service !== undefined)
  return described.length > 0 ? described : known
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
