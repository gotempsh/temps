// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { NodeInfoResponse } from '@/api/client/types.gen'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import { Label } from '@/components/ui/label'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Skeleton } from '@/components/ui/skeleton'
import {
  CONTROL_PLANE_PLACEMENT,
  placementFieldView,
  type StandalonePlacement,
  type WorkerListLoad,
} from '@/lib/service-placement'
import { Loader2, Server } from 'lucide-react'
import { Link } from 'react-router'

interface ServicePlacementFieldProps {
  placement: StandalonePlacement
  workers: readonly NodeInfoResponse[]
  /** Where the worker list stands; "no machine" is only said once it loaded. */
  workersLoad: WorkerListLoad
  onRetryWorkers: () => void
  retryingWorkers: boolean
  onChange: (value: string) => void
  disabled?: boolean
}

/**
 * "Runs on" picker for the inline create form. Hidden when the control
 * plane is the only choice (nothing to decide); otherwise always shown, and
 * it explains itself when no machine can run the service.
 */
export function ServicePlacementField({
  placement,
  workers,
  workersLoad,
  onRetryWorkers,
  retryingWorkers,
  onChange,
  disabled,
}: ServicePlacementFieldProps) {
  const view = placementFieldView(placement, workers.length, workersLoad)
  if (view === 'hidden') return null
  if (view === 'loading') {
    return (
      <div className="space-y-2">
        <Skeleton className="h-4 w-16" />
        <Skeleton className="h-9 w-full" />
      </div>
    )
  }
  if (view === 'load-error') {
    return (
      <Alert variant="destructive">
        <AlertTitle>Could not load the worker nodes</AlertTitle>
        <AlertDescription className="space-y-2">
          <p>
            This control plane runs no services itself, so the database needs a
            worker node.
          </p>
          <Button
            type="button"
            variant="outline"
            size="sm"
            onClick={onRetryWorkers}
            disabled={retryingWorkers}
          >
            {retryingWorkers && (
              <Loader2 className="mr-2 h-3 w-3 animate-spin" />
            )}
            Retry
          </Button>
        </AlertDescription>
      </Alert>
    )
  }
  if (view === 'no-target') {
    return (
      <Alert variant="destructive">
        <AlertTitle>No machine can run this database</AlertTitle>
        <AlertDescription>
          This control plane runs no services itself, and no worker node is
          active.{' '}
          <Link to="/settings/nodes" className="underline">
            Join a worker node
          </Link>{' '}
          to create one.
        </AlertDescription>
      </Alert>
    )
  }
  return (
    <div className="space-y-2">
      <Label htmlFor="service-placement">Runs on</Label>
      <Select
        value={placement.value ?? undefined}
        onValueChange={onChange}
        disabled={disabled}
      >
        <SelectTrigger id="service-placement">
          <SelectValue placeholder="Select a machine..." />
        </SelectTrigger>
        <SelectContent>
          {placement.offerControlPlane && (
            <SelectItem value={CONTROL_PLANE_PLACEMENT}>
              <div className="flex items-center gap-2">
                <Server className="h-3 w-3" />
                Control plane
              </div>
            </SelectItem>
          )}
          {workers.map((node) => (
            <SelectItem key={node.id} value={String(node.id)}>
              <div className="flex items-center gap-2">
                <Server className="h-3 w-3" />
                {node.name}
                <span className="text-muted-foreground text-xs">
                  ({node.private_address})
                </span>
              </div>
            </SelectItem>
          ))}
        </SelectContent>
      </Select>
      {placement.chosenUnavailable ? (
        <p className="text-sm text-destructive">
          The machine you chose is no longer available. Choose another one; the
          database is not moved to another machine without your choice.
        </p>
      ) : (
        !placement.offerControlPlane && (
          <p className="text-xs text-muted-foreground">
            This control plane runs no services itself, so the database runs on
            a worker node.
          </p>
        )
      )}
    </div>
  )
}
