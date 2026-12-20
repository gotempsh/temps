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
  // The project crumbs of the last trail that had any. Only the latest set
  // is kept: the pages that rely on it are nested under that project's page.
  const projectCrumbs = useRef<BreadcrumbItem[]>([])
  // Stable, as pages list it in their effects' dependencies.
  const setBreadcrumbs = useCallback((items: BreadcrumbItem[]) => {
    const trail = keepProjectIcons(projectCrumbs.current, items)
    projectCrumbs.current = rememberProjectCrumbs(projectCrumbs.current, trail)
    setTrail(trail)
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
