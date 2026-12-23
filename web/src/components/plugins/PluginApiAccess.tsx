// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import { useState } from 'react'
import { Badge } from '@/components/ui/badge'
import { Input } from '@/components/ui/input'
import {
  pluginApiPermissionLabel,
  withPermissionScope,
  type PluginApiPermissionRequest,
  type PluginPermissionScopeValue,
} from '@/lib/plugin-grants'
import { PluginPermissionReach } from './PluginPermissionReach'
import type { PluginServiceList } from './PluginServicePicker'

/** More requests than this are searched rather than scrolled through. */
const SEARCH_FROM = 8

const available = (request: PluginApiPermissionRequest) =>
  request.kind === 'per_project' || request.kind === 'whole_installation'

/**
 * The data a plugin asks to read through the Temps API, each with what it
 * needs it for. Each is off until it is allowed, for every service or for
 * chosen ones; one that cannot be allowed says why.
 */
export function PluginApiAccess({
  requests,
  value,
  onChange,
  disabled,
  choosing,
  onChoosing,
  list,
}: {
  requests: readonly PluginApiPermissionRequest[]
  value: readonly PluginPermissionScopeValue[]
  onChange: (value: PluginPermissionScopeValue[]) => void
  disabled?: boolean
  /** The permission whose services are being chosen. */
  choosing: string | null
  onChoosing: (permission: string | null) => void
  list: PluginServiceList
}) {
  const [search, setSearch] = useState('')
  if (requests.length === 0) return null
  const allowed = requests.filter((request) =>
    value.some((scope) => scope.permission === request.permission)
  ).length
  const term = search.trim().toLowerCase()
  // What cannot be allowed comes last: there is nothing to decide about it.
  const shown = [
    ...requests.filter(available),
    ...requests.filter((request) => !available(request)),
  ].filter((request) =>
    `${request.permission} ${pluginApiPermissionLabel(request.permission)} ${request.reason}`
      .toLowerCase()
      .includes(term)
  )
  return (
    <section aria-label="Data it asks to read" className="space-y-3">
      <div className="flex flex-col gap-2 sm:flex-row sm:items-end sm:justify-between">
        <div>
          <h3 className="text-sm font-medium">Data it asks to read</h3>
          <p className="text-sm text-muted-foreground">
            {allowed} of {requests.length} allowed. It never sees more than the
            signed-in user it works for.
          </p>
        </div>
        {requests.length > SEARCH_FROM && (
          <Input
            type="search"
            aria-label="Search permissions"
            placeholder="Search permissions"
            className="w-full sm:w-48"
            value={search}
            onChange={(event) => setSearch(event.target.value)}
          />
        )}
      </div>
      {shown.length === 0 ? (
        <p className="text-sm text-muted-foreground">
          No permission it asks for has that name.
        </p>
      ) : (
        <div className="divide-y rounded-lg border">
          {shown.map((request) => {
            const label = pluginApiPermissionLabel(request.permission)
            const scope = value.find(
              (entry) => entry.permission === request.permission
            )
            return (
              <div key={request.permission} className="space-y-2 p-3">
                <div className="min-w-0">
                  <div className="flex flex-wrap items-center gap-2">
                    <span className="text-sm font-medium">{label}</span>
                    {!available(request) && (
                      <Badge variant="outline">Not available</Badge>
                    )}
                  </div>
                  <code className="text-xs text-muted-foreground [overflow-wrap:anywhere]">
                    {request.permission}
                  </code>
                  {request.reason.trim() !== '' && (
                    <p className="mt-1 text-sm text-muted-foreground [overflow-wrap:anywhere]">
                      {request.reason}
                    </p>
                  )}
                  {request.kind === 'whole_installation' && (
                    <p className="mt-1 text-sm text-muted-foreground">
                      Covers the whole installation, so it cannot be limited to
                      some services.
                    </p>
                  )}
                  {!available(request) && request.unavailable_reason && (
                    <p className="mt-1 text-sm text-muted-foreground">
                      {request.unavailable_reason}.
                    </p>
                  )}
                </div>
                {available(request) && (
                  <PluginPermissionReach
                    label={label}
                    reach={scope?.project_ids}
                    onChange={(reach) =>
                      onChange(
                        withPermissionScope(value, request.permission, reach)
                      )
                    }
                    canTurnOff
                    canLimit={request.kind === 'per_project'}
                    disabled={disabled}
                    choosing={choosing === request.permission}
                    onChoosing={(open) =>
                      onChoosing(open ? request.permission : null)
                    }
                    list={list}
                  />
                )}
              </div>
            )
          })}
        </div>
      )}
    </section>
  )
}
