// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { ReactNode, useCallback, useMemo, useRef, useState } from 'react'
import {
  type BreadcrumbItem,
  BreadcrumbContext,
  keepProjectIcons,
  rememberProjectCrumbs,
} from './BreadcrumbContext-shared'

export function BreadcrumbProvider({ children }: { children: ReactNode }) {
  const [breadcrumbs, setTrail] = useState<BreadcrumbItem[]>([])
  // The project crumbs of the last trail that a page set with the project's
  // details itself. Only the latest set is kept: the pages that rely on it are
  // nested under that project's page. A crumb that only inherited the details
  // is never remembered, so a nested page's own label (the project's name
  // rather than its slug, a placeholder while loading) never replaces the
  // project page's.
  const projectCrumbs = useRef<BreadcrumbItem[]>([])
  // Stable, as pages list it in their effects' dependencies.
  const setBreadcrumbs = useCallback((items: BreadcrumbItem[]) => {
    projectCrumbs.current = rememberProjectCrumbs(projectCrumbs.current, items)
    setTrail(keepProjectIcons(projectCrumbs.current, items))
  }, [])
  const value = useMemo(
    () => ({ breadcrumbs, setBreadcrumbs }),
    [breadcrumbs, setBreadcrumbs]
  )

  return (
    <BreadcrumbContext.Provider value={value}>
      {children}
    </BreadcrumbContext.Provider>
  )
}
