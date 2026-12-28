// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ExternalServiceInfo } from '@/api/client'
import { DropdownMenuItem } from '@/components/ui/dropdown-menu'
import { CLUSTER_MAJOR_UPGRADE_REASON } from '@/lib/pg-upgrades'
import { ArrowUpCircle } from 'lucide-react'

interface MajorUpgradeMenuItemProps {
  service: Pick<ExternalServiceInfo, 'service_type' | 'topology' | 'node_id'>
  onSelect: () => void
}

/**
 * The service menu's major upgrade. A cluster shows why it has none, wherever
 * it runs; a standalone service on a worker node is left out, as it is for the
 * other actions that replace its container.
 */
export function MajorUpgradeMenuItem({
  service,
  onSelect,
}: MajorUpgradeMenuItemProps) {
  if (service.service_type !== 'postgres') return null
  if (service.topology === 'cluster') {
    return (
      <DropdownMenuItem
        disabled
        className="max-w-72 items-start data-[disabled]:opacity-100"
      >
        <ArrowUpCircle className="mr-2 mt-0.5 h-4 w-4 text-muted-foreground" />
        <span className="flex flex-col gap-0.5">
          <span className="text-muted-foreground">Major Version Upgrade…</span>
          <span className="text-xs text-muted-foreground">
            {CLUSTER_MAJOR_UPGRADE_REASON}
          </span>
        </span>
      </DropdownMenuItem>
    )
  }
  if (service.node_id != null) return null
  return (
    <DropdownMenuItem className="min-h-12 sm:min-h-8" onClick={onSelect}>
      <ArrowUpCircle className="h-4 w-4 mr-2" />
      Major Version Upgrade…
    </DropdownMenuItem>
  )
}
