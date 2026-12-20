// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { ReactNode, useCallback, useMemo, useState } from 'react'
import {
  type BreadcrumbItem,
  BreadcrumbContext,
  keepProjectIcons,
} from './BreadcrumbContext-shared'

export function BreadcrumbProvider({ children }: { children: ReactNode }) {
  const [breadcrumbs, setTrail] = useState<BreadcrumbItem[]>([])
  // Stable, as pages list it in their effects' dependencies.
  const setBreadcrumbs = useCallback(
    (items: BreadcrumbItem[]) =>
      setTrail((previous) => keepProjectIcons(previous, items)),
    []
  )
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
