// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { PageHeader } from '@/components/layout/PageContainer'
import { useEnvironmentFilter } from '@/components/project-frame/use-environment-filter'
import { InheritedVariablesPanel } from '@/components/project-groups/InheritedVariablesPanel'
import {
  EnvironmentVariableResponse,
  EnvironmentInfo,
  EnvironmentResponse,
  ProjectResponse,
  listRepositoriesByConnection,
} from '@/api/client'
import {
  createEnvironmentVariableMutation,
  deleteEnvironmentVariableMutation,
  detectPublicEnvExampleOptions,
  getEnvironmentsOptions,
  getEnvironmentVariablesOptions,
  getPublicComposeServicesOptions,
  getRepositoryComposeServicesLiveOptions,
  getRepositoryEnvExampleLiveOptions,
  updateEnvironmentVariableMutation,
} from '@/api/client/@tanstack/react-query.gen'
import {
  Table,
  TableHeader,
  TableBody,
  TableRow,
  TableCell,
  TableHead,
} from '@/components/ui/table'
import { Collapsible, CollapsibleContent } from '@/components/ui/collapsible'
import {
  Popover,
  PopoverContent,
  PopoverTrigger,
} from '@/components/ui/popover'
import { Button } from '@/components/ui/button'
import { EnvironmentVariableValue } from './EnvironmentVariableValue'
import {
  RecordLink,
  RecordRow,
  useUrlSearchText,
  useUrlState,
} from '@temps-sdk/ds'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { ConfirmDeleteDialog } from '@/components/ui/confirm-delete-dialog'
import { Input } from '@/components/ui/input'
import { Textarea } from '@/components/ui/textarea'
import { cn } from '@/lib/utils'
import { IDLE_LIST_POLL_MS, refetchOnFocusWhenStale } from '@/lib/live-refetch'
import { useMutation, useQuery } from '@tanstack/react-query'
import {
  ChevronDown,
  Eye,
  EyeOff,
  FileText,
  KeyRound,
  ListFilter,
  MoreHorizontal,
  Plus,
  Settings2,
  Upload,
  Pencil,
  Trash2,
} from 'lucide-react'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import { memo, useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { toast } from 'sonner'
import { Skeleton } from '@/components/ui/skeleton'
import { Checkbox } from '@/components/ui/checkbox'
import { KbdBadge } from '@/components/ui/kbd-badge'
import { ImportEnvDialog } from '@/components/ui/import-env-dialog'
import { useKeyboardShortcut } from '@/hooks/useKeyboardShortcut'
import { Switch } from '@/components/ui/switch'
import { Label } from '@/components/ui/label'
import { ResponsivePagination } from '@/components/ui/responsive-pagination'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import {
  getEnvVarValue,
  getResolvedEnvVars,
  getResolvedEnvVarValue,
  indexResolvedByKey,
  type ResolvedEnvVar,
} from '@/lib/resolved-env-vars'
import {
  createCredentialRevealGuard,
  credentialValueForScope,
  type ScopedCredentialValue,
} from '@/lib/credential-reveal-state'
import { IntegrationBadge } from './IntegrationBadge'
import { RawEnvironmentVariablesEditor } from './RawEnvironmentVariablesEditor'
import { SecretSuggestionBadge } from './SecretSuggestionBadge'
import {
  EnvironmentVariableChecks,
  type EnvironmentVariableCheck,
} from './EnvironmentVariableChecks'
import {
  CHECK_FILTERS,
  checkFilterBucket,
  indicatorsBySubject,
  parseCheckFilter,
  useHttpChecks,
} from './http-checks'
import {
  variableTableColumnCount,
  variableTableLayout,
  type VariableTableLayout,
} from './variable-table-layout'
import {
  VARIABLES_PER_PAGE,
  rowsOnPage,
  useKeptRows,
  variablePage,
} from './variable-pages'
import { useElementWidth } from '@/hooks/useElementWidth'
import { Link, useLocation, useNavigate, useNavigationType } from 'react-router'
import { detailReturnState } from '@/lib/detail-return-path'
import { useVariableChangeRedeploy } from '@/hooks/useVariableChangeRedeploy'
import { combinedScope } from '@/lib/variable-change-redeploy'
import {
  parsePublicRepositoryUrl,
  publicRepositoryProvider,
} from '@/lib/public-repository'
import {
  discoverComposeEnvironmentVariables,
  type DiscoveredEnvironmentVariable,
} from '@/lib/compose-environment-discovery'
import { repositoryFilePath } from '@/lib/repository-file-path'
import { legacyEnvironmentSlug } from '@/lib/project-environment-selection'
import {
  compareEnvironmentVariableKeys,
  groupVariableEnvironments,
  setEnvironmentSelection,
  toggleEnvironmentSelection,
  variableAppliesToEnvironment,
  variablesToList,
  orderEnvironments,
} from '@/lib/environment-variable-comparison'

const VISIBLE_ENVIRONMENT_CHIPS = 2

// One array each, so a row whose checks did not change is not drawn again.
const NO_CHECKS: EnvironmentVariableCheck[] = []
const CHECKS_UNAVAILABLE: EnvironmentVariableCheck[] = [
  {
    id: 'load',
    status: 'unknown',
    label: 'Checks unavailable',
    detail: 'Could not load check results. Open variable details to retry.',
  },
]
const CHECKS_LOADING: EnvironmentVariableCheck[] = [
  {
    id: 'load',
    status: 'pending',
    label: 'Loading checks',
    detail: 'Loading configured checks.',
  },
]
const NO_ENVIRONMENTS: EnvironmentResponse[] = []

/** Above this many bindings the environment popover offers a filter. */
const ENVIRONMENT_FILTER_THRESHOLD = 8

function EnvironmentChip({
  name,
  deleted = false,
}: {
  name: string
  deleted?: boolean
}) {
  return (
    <span
      className={cn(
        'inline-flex max-w-[16rem] items-center truncate rounded-full px-2 py-1 text-xs font-medium',
        deleted
          ? 'border border-dashed text-muted-foreground line-through'
          : 'bg-secondary text-secondary-foreground'
      )}
      title={deleted ? `${name} (deleted)` : name}
    >
      {name}
    </span>
  )
}

function EnvironmentGroup({
  title,
  environments,
  description,
  deleted = false,
}: {
  title: string
  environments: EnvironmentInfo[]
  description?: string
  deleted?: boolean
}) {
  if (environments.length === 0) return null
  return (
    <section className="space-y-1.5">
      <h4 className="text-xs font-medium text-muted-foreground">
        {title} ({environments.length})
      </h4>
      {description && (
        <p className="text-xs text-muted-foreground">{description}</p>
      )}
      <div className="flex flex-wrap gap-1.5">
        {environments.map((env) => (
          <EnvironmentChip key={env.id} name={env.name} deleted={deleted} />
        ))}
      </div>
    </section>
  )
}

/**
 * Lets a long variable name wrap after its underscores
 * (`PASSWORD_MIN_` / `LENGTH`) instead of at arbitrary letters.
 */
function BreakableKey({ name }: { name: string }) {
  const parts = name.split('_')
  return (
    <>
      {parts.map((part, index) => (
        <span key={index}>
          {part}
          {index < parts.length - 1 && (
            <>
              _<wbr />
            </>
          )}
        </span>
      ))}
    </>
  )
}

/**
 * A hidden value is its own reveal control: one click target per row instead
 * of a separate eye button beside every value.
 */
function MaskedValueButton({
  name,
  revealing,
  onReveal,
}: {
  name: string
  revealing: boolean
  onReveal: () => void
}) {
  return (
    <button
      type="button"
      onClick={onReveal}
      disabled={revealing}
      aria-label={`Reveal ${name}`}
      title="Click to reveal (recorded in the audit log)"
      className="group inline-flex max-w-full items-center gap-2 rounded-md font-mono text-sm text-muted-foreground hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring disabled:cursor-wait"
    >
      <span className="truncate">
        {revealing ? 'Revealing…' : '••••••••••••'}
      </span>
      <Eye
        className="h-4 w-4 shrink-0 opacity-0 transition-opacity group-hover:opacity-100 group-focus-visible:opacity-100"
        aria-hidden="true"
      />
    </button>
  )
}

function EnvironmentBadges({
  variableKey,
  environments,
  previewIds,
  liveIds,
  includeInPreview,
}: {
  variableKey: string
  environments: EnvironmentInfo[]
  previewIds: ReadonlySet<number>
  /** The project's current environments; undefined while not loaded. */
  liveIds?: ReadonlySet<number>
  includeInPreview: boolean
}) {
  const [filter, setFilter] = useState('')
  const groups = groupVariableEnvironments(environments, previewIds, liveIds)
  const active = [...groups.stable, ...groups.previews]
  const visible = active.slice(0, VISIBLE_ENVIRONMENT_CHIPS)
  const hiddenCount = active.length - visible.length
  const deletedCount = groups.deleted.length
  const total = active.length + deletedCount
  const needle = filter.trim().toLowerCase()
  const matches = (env: EnvironmentInfo) =>
    !needle || env.name.toLowerCase().includes(needle)
  const triggerLabel = [
    hiddenCount > 0 ? `+${hiddenCount} more` : null,
    deletedCount > 0 ? `${deletedCount} deleted` : null,
  ]
    .filter(Boolean)
    .join(' · ')

  return (
    <div className="flex flex-wrap items-center gap-1.5">
      {visible.map((env) => (
        <EnvironmentChip key={env.id} name={env.name} />
      ))}
      {includeInPreview && (
        <span className="inline-flex items-center rounded-full px-2 py-1 text-xs font-medium bg-blue-500/10 text-blue-700 dark:text-blue-400 border border-blue-500/20">
          Preview
        </span>
      )}
      {triggerLabel && (
        <Popover onOpenChange={(open) => !open && setFilter('')}>
          <PopoverTrigger asChild>
            <Button
              variant="ghost"
              size="sm"
              className="h-7 px-2 text-xs text-muted-foreground"
              aria-label={`Show all ${total} environments of ${variableKey}`}
            >
              {triggerLabel}
            </Button>
          </PopoverTrigger>
          <PopoverContent align="start" className="w-80 space-y-3 p-3">
            <p className="text-sm font-medium">
              {variableKey} is linked to {active.length}{' '}
              {active.length === 1 ? 'environment' : 'environments'}
            </p>
            {includeInPreview && (
              <p className="text-xs text-muted-foreground">
                Also applied to every preview environment, current and future,
                through Include in Preview Environments.
              </p>
            )}
            {total > ENVIRONMENT_FILTER_THRESHOLD && (
              <Input
                value={filter}
                onChange={(event) => setFilter(event.target.value)}
                placeholder="Filter environments"
                aria-label="Filter environments"
                className="h-8"
              />
            )}
            <div className="max-h-72 space-y-3 overflow-y-auto pr-1">
              <EnvironmentGroup
                title="Environments"
                environments={groups.stable.filter(matches)}
              />
              <EnvironmentGroup
                title="Preview environments"
                environments={groups.previews.filter(matches)}
              />
              <EnvironmentGroup
                title="Deleted"
                deleted
                description="These links are not used by any deployment. They are kept so the variable comes back if the environment is restored."
                environments={groups.deleted.filter(matches)}
              />
              {needle && ![...active, ...groups.deleted].some(matches) && (
                <p className="text-xs text-muted-foreground">
                  No environment matches &ldquo;{filter.trim()}&rdquo;.
                </p>
              )}
            </div>
          </PopoverContent>
        </Popover>
      )}
    </div>
  )
}

/**
 * Toggle chips for choosing a variable's environments, grouped into stable
 * and preview environments. Projects with many branch previews get a filter,
 * a scroll area and batch select/clear for what the filter shows.
 */
function EnvironmentPicker({
  environments,
  selectedIds,
  onChange,
  disabled = false,
}: {
  environments: EnvironmentResponse[]
  selectedIds: number[]
  onChange: (ids: number[]) => void
  disabled?: boolean
}) {
  const [filter, setFilter] = useState('')
  const needle = filter.trim().toLowerCase()
  const shown = orderEnvironments(environments).filter(
    (env) => !needle || env.name.toLowerCase().includes(needle)
  )
  const shownIds = shown.map((env) => env.id)
  const allShownSelected =
    shownIds.length > 0 && shownIds.every((id) => selectedIds.includes(id))
  const selectedCount = environments.filter((env) =>
    selectedIds.includes(env.id)
  ).length
  const groups = [
    {
      title: 'Environments',
      items: shown.filter((env) => !env.is_preview),
    },
    {
      title: 'Preview environments',
      items: shown.filter((env) => env.is_preview),
    },
  ]

  if (environments.length === 0) {
    return (
      <p className="text-xs text-muted-foreground">
        This project has no environments yet.
      </p>
    )
  }

  return (
    <div className="space-y-2 rounded-lg border p-3">
      <div className="flex flex-wrap items-center gap-2">
        <span className="text-xs text-muted-foreground" role="status">
          {selectedCount} of {environments.length} selected
        </span>
        <div className="ml-auto flex items-center gap-1">
          <Button
            type="button"
            variant="ghost"
            size="sm"
            className="h-7 px-2 text-xs"
            disabled={disabled || shownIds.length === 0 || allShownSelected}
            onClick={() =>
              onChange(setEnvironmentSelection(selectedIds, shownIds, true))
            }
          >
            {needle ? `Select ${shownIds.length} shown` : 'Select all'}
          </Button>
          <Button
            type="button"
            variant="ghost"
            size="sm"
            className="h-7 px-2 text-xs"
            disabled={
              disabled || !shownIds.some((id) => selectedIds.includes(id))
            }
            onClick={() =>
              onChange(setEnvironmentSelection(selectedIds, shownIds, false))
            }
          >
            {needle ? 'Clear shown' : 'Clear'}
          </Button>
        </div>
      </div>
      {environments.length > ENVIRONMENT_FILTER_THRESHOLD && (
        <Input
          value={filter}
          onChange={(event) => setFilter(event.target.value)}
          placeholder="Filter environments"
          aria-label="Filter environments"
          className="h-8"
        />
      )}
      <div className="max-h-60 space-y-3 overflow-y-auto pr-1">
        {groups.map(
          (group) =>
            group.items.length > 0 && (
              <section key={group.title} className="space-y-1.5">
                <h4 className="text-xs font-medium text-muted-foreground">
                  {group.title} ({group.items.length})
                </h4>
                <div className="flex flex-wrap gap-2">
                  {group.items.map((env) => {
                    const selected = selectedIds.includes(env.id)
                    return (
                      <Button
                        type="button"
                        key={env.id}
                        disabled={disabled}
                        variant={selected ? 'default' : 'outline'}
                        size="sm"
                        aria-pressed={selected}
                        className="max-w-full"
                        onClick={() =>
                          onChange(
                            toggleEnvironmentSelection(selectedIds, env.id)
                          )
                        }
                      >
                        <span className="truncate">{env.name}</span>
                      </Button>
                    )
                  })}
                </div>
              </section>
            )
        )}
        {shown.length === 0 && (
          <p className="text-xs text-muted-foreground">
            No environment matches &ldquo;{filter.trim()}&rdquo;.
          </p>
        )}
      </div>
    </div>
  )
}

interface EnvironmentVariableRowProps {
  variable: EnvironmentVariableResponse
  project: ProjectResponse
  refetchEnvVariables: () => void
  isSelected: boolean
  onSelect: (id: number) => void
  showAllValues: boolean
  resolved?: ResolvedEnvVar
  checks: EnvironmentVariableCheck[]
  /**
   * No longer on the page shown, or outside the checks filter. The row stays
   * mounted: the list and the check results refresh on their own, and a change
   * there must not close an edit being typed.
   */
  hidden?: boolean
  layout: VariableTableLayout
  previewIds: ReadonlySet<number>
  /** Ids of the project's current environments; undefined while not loaded. */
  liveEnvironmentIds: ReadonlySet<number> | undefined
  allEnvironments: EnvironmentResponse[]
  environmentChoicesAvailable: boolean
}

/** What deleting a variable affects, naming the environments it is active on. */
function deleteConsequences(environments: { name: string }[]): string {
  const where =
    environments.length > 0
      ? `It is active on ${environments.map((env) => env.name).join(', ')}. `
      : ''
  return `${where}Running deployments keep the old value until they are redeployed.`
}

/** The first few keys of a bulk selection, so the user can verify it. */
function summarizeKeys(keys: string[], shown = 3): string {
  if (keys.length <= shown) return keys.join(', ')
  return `${keys.slice(0, shown).join(', ')} and ${keys.length - shown} more`
}

// Ticking one variable, or a refresh that changed nothing, must not draw every
// row again.
const EnvironmentVariableRow = memo(function EnvironmentVariableRow({
  variable,
  project,
  refetchEnvVariables,
  isSelected,
  onSelect,
  showAllValues,
  resolved,
  checks,
  hidden = false,
  layout,
  previewIds,
  liveEnvironmentIds,
  allEnvironments,
  environmentChoicesAvailable,
}: EnvironmentVariableRowProps) {
  const location = useLocation()
  const navigate = useNavigate()
  const detailsPath = `/projects/${project.slug}/environment-variables/${variable.id}`
  const notifyChange = useVariableChangeRedeploy(project)
  const overridesService =
    resolved?.source.type === 'manual'
      ? (resolved.source.overrides_service ?? undefined)
      : undefined
  const [isVisible, setIsVisible] = useState(false)
  const [editValue, setEditValue] = useState('')
  const [isEditMultiline, setIsEditMultiline] = useState(false)
  const [revealedValue, setRevealedValue] = useState<
    ScopedCredentialValue | undefined
  >()
  const [isRevealing, setIsRevealing] = useState(false)
  const revealScope = `${project.id}:${variable.id}:${variable.updated_at}`
  const revealGuard = useRef(createCredentialRevealGuard())
  // Secret values remain write-only. Regular values can be revealed on demand.
  const isSecret = variable.is_secret ?? false
  // A row kept off the page follows the bulk toggle, so "Hide all values"
  // masks it too, but asks for its value only once it is back on the page.
  const fetchForShowAll = showAllValues && !hidden

  useEffect(() => {
    const guard = createCredentialRevealGuard()
    revealGuard.current = guard
    // Drop revealed plaintext whenever this row changes project, identity, or
    // version. The edit draft is deliberately left alone: the list polls, so
    // `updated_at` can change while the editor is open, and clearing the draft
    // there would leave `valueLoaded` true with an empty box that Save sends
    // as an explicit empty value. The editor clears its own draft when it
    // closes or saves.
    // eslint-disable-next-line react-hooks/set-state-in-effect
    setRevealedValue(undefined)
    return () => guard.invalidate()
  }, [revealScope])

  const revealValue = async (): Promise<string | undefined> => {
    if (isSecret) return undefined
    // Capture the guard instance once: revealGuard.current gets swapped to a
    // fresh guard (new, empty request map) whenever revealScope changes, which
    // happens as soon as this row's own edit is saved and the list refetches.
    // Re-reading revealGuard.current after the await would compare against
    // that new, unrelated guard and always report the request as stale.
    const guard = revealGuard.current
    const request = guard.begin('value')
    setIsRevealing(true)
    try {
      const value = await getEnvVarValue(project.id, variable.key, variable.id)
      if (!guard.isCurrent('value', request)) return undefined
      setRevealedValue({ value, scope: revealScope })
      return value
    } catch {
      if (guard.isCurrent('value', request)) {
        toast.error(`Failed to reveal ${variable.key}`)
      }
      return undefined
    } finally {
      if (guard.finish('value', request)) {
        setIsRevealing(false)
      }
    }
  }

  useEffect(() => {
    revealGuard.current.cancel('value')
    // Bulk reveal excludes secrets, including a row promoted since the last
    // list refresh.
    if (isSecret) {
      // eslint-disable-next-line react-hooks/set-state-in-effect
      setIsVisible(false)
      setRevealedValue(undefined)
      return
    }

    // This synchronizes non-secret rows with the explicit bulk toggle.
    setIsVisible(showAllValues)
    if (fetchForShowAll) {
      void revealValue()
    } else {
      setRevealedValue(undefined)
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [showAllValues, fetchForShowAll, isSecret, revealScope])

  const dataValue = credentialValueForScope(revealedValue, revealScope) ?? ''

  const toggleVisibility = async () => {
    if (isSecret) return
    if (isVisible) {
      revealGuard.current.cancel('value')
      setIsVisible(false)
      setRevealedValue(undefined)
      setEditValue('')
      setIsEditMultiline(false)
      return
    }
    setIsVisible(true)
    await revealValue()
  }

  const deleteMutation = useMutation({
    ...deleteEnvironmentVariableMutation(),
    meta: {
      errorTitle: 'Failed to delete environment variable',
    },
    onSuccess: () => {
      refetchEnvVariables()
      void notifyChange(
        `${variable.key} deleted`,
        variable.environments.map((env) => env.id)
      )
    },
  })

  const updateMutation = useMutation({
    ...updateEnvironmentVariableMutation(),
    meta: {
      errorTitle: 'Failed to update environment variable',
    },
    onSuccess: (_data, request) => {
      revealGuard.current.cancel('value')
      setRevealedValue(undefined)
      setEditValue('')
      setIsEditMultiline(false)
      refetchEnvVariables()
      // Environments removed from the scope are affected as much as the
      // ones that stay: their running app still has the old value.
      void notifyChange(
        `${variable.key} updated`,
        combinedScope([
          variable.environments.map((env) => env.id),
          request.body.environment_ids ?? [],
        ])
      )
    },
  })

  const [isDeleteOpen, setIsDeleteOpen] = useState(false)

  const handleDelete = () => {
    deleteMutation.mutate(
      {
        path: {
          project_id: project.id,
          var_id: variable.id,
        },
      },
      { onSettled: () => setIsDeleteOpen(false) }
    )
  }

  const activeEnvironments = liveEnvironmentIds
    ? variable.environments.filter((env) => liveEnvironmentIds.has(env.id))
    : variable.environments
  const deletedEnvironments = liveEnvironmentIds
    ? variable.environments.filter((env) => !liveEnvironmentIds.has(env.id))
    : []

  const [isEditModalOpen, setIsEditModalOpen] = useState(false)
  const [selectedEditEnvironments, setSelectedEditEnvironments] = useState<
    number[]
  >(variable.environments.map((env) => env.id))
  const [editIncludeInPreview, setEditIncludeInPreview] = useState(
    variable.include_in_preview ?? false
  )
  // Whether the edit box actually holds the variable's current value. False
  // when it has not been explicitly revealed, or when reveal was denied or
  // failed. This distinguishes "cleared on purpose" from "never loaded".
  const [valueLoaded, setValueLoaded] = useState(false)
  // Opt-in conversion of an existing plain variable into a masked secret.
  // The classification stays one-way so a later list response cannot
  // accidentally expose it as a regular value.
  const [convertToSecret, setConvertToSecret] = useState(false)

  // Keep the editor's environment and preview choices in step with the stored
  // variable, but never while the editor is open: the list polls, so a refetch
  // (even one returning the same values in a fresh array) would otherwise wipe
  // what the user just picked and Save would send the reset choices. Closing
  // the editor re-syncs, which also discards an abandoned draft. Keyed on the
  // ids rather than the array identity for the same reason.
  const storedEnvironmentIds = variable.environments
    .map((env) => env.id)
    .join(',')
  const storedIncludeInPreview = variable.include_in_preview ?? false
  useEffect(() => {
    if (isEditModalOpen) return
    // eslint-disable-next-line react-hooks/set-state-in-effect
    setSelectedEditEnvironments(
      storedEnvironmentIds ? storedEnvironmentIds.split(',').map(Number) : []
    )
    setEditIncludeInPreview(storedIncludeInPreview)
  }, [storedEnvironmentIds, storedIncludeInPreview, isEditModalOpen])

  const openEditDialog = async () => {
    setIsEditModalOpen(true)
    if (!isSecret) {
      const value = dataValue || (await revealValue())
      if (value !== undefined) {
        setEditValue(value)
        setIsEditMultiline(value.includes('\n'))
        setValueLoaded(true)
      }
    }
  }

  const handleEditDialogOpenChange = (open: boolean) => {
    setIsEditModalOpen(open)
    if (!open) {
      setEditValue('')
      setIsEditMultiline(false)
      setConvertToSecret(false)
      setValueLoaded(false)
      if (!isVisible && !showAllValues) {
        revealGuard.current.cancel('value')
        setRevealedValue(undefined)
      }
    }
  }

  // Both the secret case and the failed-reveal case mean "blank keeps what is
  // already stored" — say so, so an empty box is never mistaken for an empty value.
  const valuePlaceholder =
    isSecret || !valueLoaded ? 'Leave blank to keep current value' : undefined

  const submitEdit = async () => {
    // An empty box means "keep the existing ciphertext" whenever we never had
    // the value to begin with: always for secrets (never preloaded), and for a
    // regular variable whose reveal was denied or failed. Sending "" in that
    // case would overwrite the credential with an empty string — and if the
    // same save also promotes the variable, that loss is unrecoverable.
    // A cleared box after a *successful* reveal is a deliberate edit and is
    // still sent as-is.
    const valueField =
      editValue.length === 0 && (isSecret || !valueLoaded)
        ? undefined
        : editValue
    await updateMutation.mutateAsync({
      path: {
        project_id: project.id,
        var_id: variable.id,
      },
      body: {
        value: valueField,
        // Send every link the variable already has unless the operator
        // removed it in the picker. The picker only offers environments this
        // page believes exist, so links it does not show (deleted ones) stay
        // in the selection untouched. Stripping them here would be unsafe:
        // an environment restored since this page loaded is live again on
        // the server, so leaving its id out deletes the link, and a variable
        // that loses its last link applies to every environment. The server
        // accepts ids of deleted environments the variable is linked to.
        environment_ids: environmentChoicesAvailable
          ? selectedEditEnvironments
          : variable.environments.map((env) => env.id),
        key: variable.key,
        include_in_preview: environmentChoicesAvailable
          ? editIncludeInPreview
          : variable.include_in_preview,
        // Only sent when the operator asked for the conversion. Omitting the
        // field leaves the existing flag untouched; sending `false` against an
        // already-secret variable is rejected by the API as a demotion.
        ...(convertToSecret ? { is_secret: true } : {}),
      },
    })
    setIsEditModalOpen(false)
    setEditValue('')
    setConvertToSecret(false)
    setValueLoaded(false)
  }

  const secretSuggestion = isSecret ? null : variable.secret_suggestion

  const valueContent =
    isVisible &&
    !isSecret &&
    credentialValueForScope(revealedValue, revealScope) !== undefined ? (
      // A revealed value is for selecting and copying: a click on it
      // (the first half of a double-click, say) must not open the row.
      <div data-row-ignore="" className="flex min-w-0 items-center gap-1">
        <EnvironmentVariableValue name={variable.key} value={dataValue} />
        <Button
          variant="ghost"
          size="sm"
          className="shrink-0 px-2"
          onClick={() => void toggleVisibility()}
          aria-label={`Hide ${variable.key}`}
          title="Hide value"
        >
          <EyeOff className="h-4 w-4" />
        </Button>
      </div>
    ) : isSecret ? (
      <span
        className="font-mono text-sm text-muted-foreground"
        title="Write-only: a secret's value is never shown"
      >
        ••••••••••••
      </span>
    ) : (
      <MaskedValueButton
        name={variable.key}
        revealing={isVisible && isRevealing}
        onReveal={() => void (isVisible ? revealValue() : toggleVisibility())}
      />
    )
  const environmentBadges = (
    <EnvironmentBadges
      variableKey={variable.key}
      environments={variable.environments}
      previewIds={previewIds}
      liveIds={liveEnvironmentIds}
      includeInPreview={variable.include_in_preview}
    />
  )

  return (
    <>
      <RecordRow
        className={cn('border-b border-border/60', hidden && 'hidden')}
        data-state={isSelected ? 'selected' : undefined}
      >
        <TableCell>
          <Checkbox
            checked={isSelected}
            onCheckedChange={() => onSelect(variable.id)}
            aria-label={`Select ${variable.key}`}
          />
        </TableCell>
        <TableCell>
          <div className="space-y-1 min-w-0">
            <div className="flex flex-wrap items-center gap-2">
              {overridesService && (
                <IntegrationBadge service={overridesService} overridden />
              )}
              <RecordLink
                to={detailsPath}
                state={detailReturnState(location)}
                className="font-mono [overflow-wrap:anywhere] [&>span]:[word-break:normal]"
                aria-label={`View ${variable.key} details`}
              >
                <BreakableKey name={variable.key} />
              </RecordLink>
              {isSecret && (
                <span
                  title="Sensitive value — write-only"
                  className="inline-flex items-center rounded-full px-2 py-0.5 text-[10px] font-medium uppercase tracking-wide bg-amber-500/10 text-amber-700 dark:text-amber-400 border border-amber-500/20"
                >
                  Secret
                </span>
              )}
              {overridesService && (
                <Link
                  to={`/storage/${overridesService.service_id}`}
                  className="inline-flex items-center rounded-full px-2 py-0.5 text-[10px] font-medium uppercase tracking-wide bg-muted text-muted-foreground border hover:bg-secondary hover:text-foreground"
                >
                  Overrides {overridesService.service_name}
                </Link>
              )}
            </div>
            {!layout.valueColumn && valueContent}
            {!layout.environmentsColumn && environmentBadges}
          </div>
        </TableCell>
        {layout.valueColumn && <TableCell>{valueContent}</TableCell>}
        {layout.environmentsColumn && (
          <TableCell>{environmentBadges}</TableCell>
        )}
        <TableCell>
          {/* A credential stored in plain text is this row's finding; "No
              issues" next to it would contradict it. */}
          <div className="flex items-center gap-3">
            <SecretSuggestionBadge
              compact
              projectId={project.id}
              variableId={variable.id}
              variableKey={variable.key}
              suggestion={secretSuggestion}
              environmentIds={variable.environments.map((env) => env.id)}
              includeInPreview={variable.include_in_preview}
              onConverted={() => {
                refetchEnvVariables()
                void notifyChange(
                  `${variable.key} is now a secret`,
                  variable.environments.map((env) => env.id)
                )
              }}
              onDismissed={refetchEnvVariables}
            />
            {(!secretSuggestion || checks.length > 0) && (
              <EnvironmentVariableChecks
                compact
                checks={checks}
                onManage={() =>
                  navigate(detailsPath, { state: detailReturnState(location) })
                }
              />
            )}
          </div>
        </TableCell>
        <TableCell className="text-right">
          <div className="flex items-center justify-end gap-2">
            <DropdownMenu>
              <DropdownMenuTrigger asChild>
                <Button
                  variant="ghost"
                  size="sm"
                  aria-label={`Actions for ${variable.key}`}
                  disabled={
                    deleteMutation.isPending || updateMutation.isPending
                  }
                >
                  <MoreHorizontal className="h-4 w-4" />
                </Button>
              </DropdownMenuTrigger>
              <DropdownMenuContent align="end">
                <DropdownMenuItem onClick={() => void openEditDialog()}>
                  <Pencil className="mr-2 h-4 w-4" aria-hidden="true" />
                  Edit
                </DropdownMenuItem>
                <DropdownMenuSeparator />
                <DropdownMenuItem
                  className="text-destructive focus:text-destructive"
                  onClick={() => setIsDeleteOpen(true)}
                >
                  <Trash2 className="mr-2 h-4 w-4" aria-hidden="true" />
                  Delete
                </DropdownMenuItem>
              </DropdownMenuContent>
            </DropdownMenu>
            <ConfirmDeleteDialog
              open={isDeleteOpen}
              onOpenChange={setIsDeleteOpen}
              resourceType="environment variable"
              resourceName={variable.key}
              consequences={deleteConsequences(activeEnvironments)}
              isPending={deleteMutation.isPending}
              onConfirm={handleDelete}
            />
          </div>
        </TableCell>
      </RecordRow>

      <Dialog open={isEditModalOpen} onOpenChange={handleEditDialogOpenChange}>
        <DialogContent>
          <DialogHeader>
            <DialogTitle>Edit Environment Variable: {variable.key}</DialogTitle>
          </DialogHeader>
          <form
            onSubmit={(e) => {
              e.preventDefault()
              submitEdit()
            }}
          >
            <div className="space-y-4 py-4">
              <div className="space-y-2">
                <div className="flex items-center justify-between">
                  <label className="text-sm font-medium">Value</label>
                  <label className="flex items-center gap-2 text-xs text-muted-foreground">
                    <Checkbox
                      checked={isEditMultiline}
                      onCheckedChange={(checked) =>
                        setIsEditMultiline(checked === true)
                      }
                    />
                    Multiline (e.g. .npmrc)
                  </label>
                </div>
                {isEditMultiline ? (
                  <Textarea
                    value={editValue}
                    onChange={(e) => setEditValue(e.target.value)}
                    className="font-mono resize-y"
                    rows={6}
                    placeholder={valuePlaceholder}
                  />
                ) : (
                  <Input
                    value={editValue}
                    onChange={(e) => setEditValue(e.target.value)}
                    className="font-mono"
                    placeholder={valuePlaceholder}
                  />
                )}
                {isSecret && (
                  <p className="text-xs text-muted-foreground">
                    Stored secret values cannot be revealed. Enter a replacement
                    value to rotate it, or leave this blank to keep it.
                  </p>
                )}
              </div>
              <div className="space-y-2">
                <label className="text-sm font-medium">Environments</label>
                {!environmentChoicesAvailable && (
                  <p className="text-xs text-muted-foreground">
                    Environment choices are unavailable. Saving keeps the
                    current assignments.
                  </p>
                )}
                <EnvironmentPicker
                  environments={allEnvironments ?? []}
                  selectedIds={selectedEditEnvironments}
                  onChange={setSelectedEditEnvironments}
                  disabled={!environmentChoicesAvailable}
                />
                {deletedEnvironments.length > 0 && (
                  <p className="text-xs text-muted-foreground">
                    Also linked to{' '}
                    {deletedEnvironments.length === 1
                      ? 'a deleted environment'
                      : `${deletedEnvironments.length} deleted environments`}{' '}
                    ({deletedEnvironments.map((env) => env.name).join(', ')}).
                    Those links are kept unchanged so the variable comes back if
                    the environment is restored; no deployment uses them.
                  </p>
                )}
              </div>
              <div className="flex items-center justify-between space-x-2 rounded-lg border p-4">
                <div className="flex-1 space-y-1">
                  <Label
                    htmlFor="edit-include-preview"
                    className="text-sm font-medium"
                  >
                    Include in preview environments
                  </Label>
                  <p className="text-sm text-muted-foreground">
                    Automatically add this variable to preview environments
                  </p>
                </div>
                <Switch
                  id="edit-include-preview"
                  disabled={!environmentChoicesAvailable}
                  checked={editIncludeInPreview}
                  onCheckedChange={setEditIncludeInPreview}
                />
              </div>
              {!isSecret && (
                <div
                  className={`flex items-center justify-between space-x-2 rounded-lg border p-4 ${
                    convertToSecret ? 'border-amber-500/40 bg-amber-500/5' : ''
                  }`}
                >
                  <div className="flex-1 space-y-1">
                    <Label
                      htmlFor="edit-convert-secret"
                      className="text-sm font-medium"
                    >
                      Convert to secret
                    </Label>
                    <p className="text-sm text-muted-foreground">
                      {convertToSecret
                        ? `On save, ${variable.key} becomes write-only. To make it a regular variable again you must delete it and create it anew.`
                        : 'Make this value write-only. Converting back requires deleting and recreating the variable.'}
                    </p>
                  </div>
                  <Switch
                    id="edit-convert-secret"
                    checked={convertToSecret}
                    onCheckedChange={setConvertToSecret}
                  />
                </div>
              )}
            </div>
            <DialogFooter>
              <Button
                type="button"
                variant="outline"
                onClick={() => handleEditDialogOpenChange(false)}
              >
                Cancel
              </Button>
              <Button type="submit">Save</Button>
            </DialogFooter>
          </form>
        </DialogContent>
      </Dialog>
    </>
  )
})

interface IntegrationEnvVarRowProps {
  layout: VariableTableLayout
  projectId: number
  resolved: ResolvedEnvVar
  showAllValues: boolean
  environmentId: number | null
  previewIds: ReadonlySet<number>
}

function IntegrationEnvVarRow({
  projectId,
  resolved,
  layout,
  showAllValues,
  environmentId,
  previewIds,
}: IntegrationEnvVarRowProps) {
  const [isVisible, setIsVisible] = useState(false)
  const [revealedValue, setRevealedValue] = useState<
    ScopedCredentialValue | undefined
  >()
  const [isFetching, setIsFetching] = useState(false)
  const revealGuard = useRef(createCredentialRevealGuard())
  const isIntegration = resolved.source.type === 'integration'
  const serviceId =
    resolved.source.type === 'integration'
      ? resolved.source.service.service_id
      : 'manual'
  const serviceUpdatedAt =
    resolved.source.type === 'integration'
      ? resolved.source.service.service_updated_at
      : 'manual'
  const revealScope = `${projectId}:${serviceId}:${serviceUpdatedAt}:${resolved.key}:${environmentId ?? 'all'}`
  const currentValue = credentialValueForScope(revealedValue, revealScope)

  useEffect(() => {
    const guard = createCredentialRevealGuard()
    revealGuard.current = guard
    // eslint-disable-next-line react-hooks/set-state-in-effect
    setRevealedValue(undefined)
    return () => guard.invalidate()
  }, [revealScope])

  const revealValue = async () => {
    if (!isIntegration) return
    const guard = revealGuard.current
    const request = guard.begin('value')
    setIsFetching(true)
    try {
      const value = await getResolvedEnvVarValue(
        projectId,
        resolved.key,
        environmentId ?? undefined,
        serviceId === 'manual' ? undefined : serviceId
      )
      if (!guard.isCurrent('value', request)) return
      setRevealedValue({ value, scope: revealScope })
    } catch {
      if (guard.isCurrent('value', request)) {
        toast.error(`Failed to reveal ${resolved.key}`)
      }
    } finally {
      if (guard.finish('value', request)) {
        setIsFetching(false)
      }
    }
  }

  useEffect(() => {
    revealGuard.current.cancel('value')
    // This synchronizes the per-row reveal state with the explicit bulk toggle.
    // eslint-disable-next-line react-hooks/set-state-in-effect
    setIsVisible(showAllValues)
    if (showAllValues) {
      void revealValue()
    } else {
      setRevealedValue(undefined)
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [showAllValues, revealScope])

  if (resolved.source.type !== 'integration') return null
  const service = resolved.source.service

  const toggleVisibility = async () => {
    if (isVisible) {
      revealGuard.current.cancel('value')
      setIsVisible(false)
      setRevealedValue(undefined)
      return
    }
    setIsVisible(true)
    await revealValue()
  }

  const valueContent =
    isVisible && currentValue !== undefined ? (
      <div className="flex min-w-0 items-center gap-1">
        <EnvironmentVariableValue name={resolved.key} value={currentValue} />
        <Button
          variant="ghost"
          size="sm"
          className="shrink-0 px-2"
          onClick={() => void toggleVisibility()}
          aria-label={`Hide ${resolved.key}`}
          title="Hide value"
        >
          <EyeOff className="h-4 w-4" />
        </Button>
      </div>
    ) : (
      <MaskedValueButton
        name={resolved.key}
        revealing={isVisible && isFetching}
        onReveal={() => void (isVisible ? revealValue() : toggleVisibility())}
      />
    )
  const environmentBadges = (
    <EnvironmentBadges
      variableKey={resolved.key}
      environments={resolved.environments}
      previewIds={previewIds}
      includeInPreview={resolved.include_in_preview}
    />
  )

  return (
    <TableRow className="border-b border-border/60">
      <TableCell />
      <TableCell>
        <div className="space-y-1 flex-1 min-w-0">
          <div className="flex flex-wrap items-center gap-2">
            <IntegrationBadge service={service} />
            <p className="font-mono text-sm [overflow-wrap:anywhere]">
              <BreakableKey name={resolved.key} />
            </p>
            <span className="text-xs text-muted-foreground">
              from{' '}
              <Link
                to={`/storage/${service.service_id}`}
                className="underline-offset-2 hover:underline hover:text-foreground"
              >
                {service.service_name}
              </Link>
            </span>
          </div>
          {!layout.valueColumn && valueContent}
          {!layout.environmentsColumn && environmentBadges}
        </div>
      </TableCell>
      {layout.valueColumn && <TableCell>{valueContent}</TableCell>}
      {layout.environmentsColumn && <TableCell>{environmentBadges}</TableCell>}
      <TableCell>
        <EnvironmentVariableChecks compact />
      </TableCell>
      <TableCell className="text-right">
        {/* Icon only: the last column is sized for the row's menu button. */}
        <Button variant="ghost" size="sm" asChild>
          <Link
            to={`/storage/${service.service_id}`}
            aria-label={`Manage ${service.service_name}`}
            title={`Manage ${service.service_name}`}
          >
            <Settings2 className="h-4 w-4" aria-hidden="true" />
          </Link>
        </Button>
      </TableCell>
    </TableRow>
  )
}

interface EnvironmentVariablesSettingsProps {
  project: ProjectResponse
}

interface AddEnvironmentVariableDialogProps {
  isOpen: boolean
  onOpenChange: (open: boolean) => void
  onSubmit: (values: {
    key: string
    value: string
    environments: number[]
    includeInPreview: boolean
    isSecret: boolean
  }) => Promise<void>
  allEnvironments: EnvironmentResponse[]
  disabledReason?: string
}

function AddEnvironmentVariableDialog({
  isOpen,
  onOpenChange,
  onSubmit,
  allEnvironments,
  disabledReason,
}: AddEnvironmentVariableDialogProps) {
  const [key, setKey] = useState('')
  const [value, setValue] = useState('')
  const [isMultiline, setIsMultiline] = useState(false)
  const [selectedEnvironments, setSelectedEnvironments] = useState<number[]>([])
  const [includeInPreview, setIncludeInPreview] = useState(false)
  const [isSecret, setIsSecret] = useState(false)
  const [hasInitialized, setHasInitialized] = useState(false)

  // Default-select all environments when the dialog first opens
  // But allow deselecting when includeInPreview is true
  useEffect(() => {
    if (isOpen && allEnvironments.length > 0) {
      if (!hasInitialized) {
        // Only auto-select on first open
        // eslint-disable-next-line react-hooks/set-state-in-effect
        setSelectedEnvironments(allEnvironments.map((env) => env.id))
        setHasInitialized(true)
      }
    } else if (!isOpen) {
      // Reset initialization flag when dialog closes
      setHasInitialized(false)
    }
  }, [isOpen, allEnvironments, hasInitialized])

  const handleSubmit = async () => {
    if (disabledReason) {
      toast.error(disabledReason)
      return
    }
    // Validate key and value are filled
    if (!key || !value) {
      toast.error('Please fill in all fields')
      return
    }

    // Require at least one environment ONLY if includeInPreview is false
    if (!includeInPreview && selectedEnvironments.length === 0) {
      toast.error('Please select at least one environment')
      return
    }

    await onSubmit({
      key,
      value,
      environments: selectedEnvironments,
      includeInPreview,
      isSecret,
    })
    setKey('')
    setValue('')
    setIsMultiline(false)
    setSelectedEnvironments([])
    setIncludeInPreview(false)
    setIsSecret(false)
  }

  return (
    <Dialog open={isOpen} onOpenChange={onOpenChange}>
      <DialogContent>
        <DialogHeader>
          <DialogTitle>Add environment variable</DialogTitle>
          <DialogDescription>
            Add a new environment variable to your service.
          </DialogDescription>
        </DialogHeader>
        <form
          onSubmit={(e) => {
            e.preventDefault()
            handleSubmit()
          }}
        >
          <div className="space-y-4 py-4">
            <div className="space-y-2">
              <label className="text-sm font-medium">Name</label>
              <Input
                placeholder="DATABASE_URL"
                value={key}
                onChange={(e) => setKey(e.target.value)}
                autoFocus
              />
            </div>
            <div className="space-y-2">
              <div className="flex items-center justify-between">
                <label className="text-sm font-medium">Value</label>
                <label className="flex items-center gap-2 text-xs text-muted-foreground">
                  <Checkbox
                    checked={isMultiline}
                    onCheckedChange={(checked) =>
                      setIsMultiline(checked === true)
                    }
                  />
                  Multiline (e.g. .npmrc)
                </label>
              </div>
              {isMultiline ? (
                <Textarea
                  placeholder="Enter multiline value"
                  value={value}
                  onChange={(e) => setValue(e.target.value)}
                  className="font-mono resize-y"
                  rows={6}
                />
              ) : (
                <Input
                  placeholder="Enter value"
                  value={value}
                  onChange={(e) => setValue(e.target.value)}
                  className="font-mono"
                />
              )}
            </div>
            <div className="space-y-2">
              <div className="flex items-center gap-2">
                <label className="text-sm font-medium">Environments</label>
                {includeInPreview && (
                  <span className="text-xs text-muted-foreground">
                    (Optional when including in preview)
                  </span>
                )}
              </div>
              <EnvironmentPicker
                environments={allEnvironments}
                selectedIds={selectedEnvironments}
                onChange={setSelectedEnvironments}
                disabled={Boolean(disabledReason)}
              />
            </div>
            <div className="flex items-center justify-between space-x-2 rounded-lg border p-4">
              <div className="flex-1 space-y-1">
                <Label
                  htmlFor="include-preview"
                  className="text-sm font-medium"
                >
                  Include in preview environments
                </Label>
                <p className="text-sm text-muted-foreground">
                  Also apply this variable to current and future preview
                  environments. Leave off to limit it to the selected
                  environments.
                </p>
              </div>
              <Switch
                id="include-preview"
                disabled={Boolean(disabledReason)}
                checked={includeInPreview}
                onCheckedChange={setIncludeInPreview}
              />
            </div>
            <p className="text-sm text-muted-foreground" role="status">
              {selectedEnvironments.length === 0
                ? 'No existing environments selected.'
                : `Selected existing environments: ${allEnvironments
                    .filter((env) => selectedEnvironments.includes(env.id))
                    .map((env) => env.name)
                    .join(', ')}.`}{' '}
              {includeInPreview
                ? 'Current and future preview environments are also included.'
                : 'Other and future preview environments are excluded.'}
            </p>
            <div className="flex items-center justify-between space-x-2 rounded-lg border p-4">
              <div className="flex-1 space-y-1">
                <Label htmlFor="is-secret" className="text-sm font-medium">
                  Secret
                </Label>
                <p className="text-sm text-muted-foreground">
                  Stored secret values cannot be viewed after saving. This
                  classification cannot be reverted; the value can still be
                  rotated.
                </p>
              </div>
              <Switch
                id="is-secret"
                checked={isSecret}
                onCheckedChange={setIsSecret}
              />
            </div>
          </div>
          <DialogFooter>
            <Button
              type="button"
              variant="outline"
              onClick={() => {
                onOpenChange(false)
                setKey('')
                setValue('')
                setIsMultiline(false)
                setSelectedEnvironments([])
                setIncludeInPreview(false)
                setIsSecret(false)
              }}
            >
              Cancel
            </Button>
            {disabledReason && (
              <p role="alert" className="text-sm text-muted-foreground">
                {disabledReason}
              </p>
            )}
            <Button type="submit" disabled={Boolean(disabledReason)}>
              Save variable
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  )
}

interface EmptyPlaceholderProps extends React.HTMLAttributes<HTMLDivElement> {
  children: React.ReactNode
}

function EmptyPlaceholder({
  className,
  children,
  ...props
}: EmptyPlaceholderProps) {
  return (
    <div
      className={cn(
        'flex min-h-[400px] flex-col items-center justify-center rounded-md border border-dashed p-8 text-center animate-in fade-in-50',
        className
      )}
      {...props}
    >
      <div className="mx-auto flex max-w-[420px] flex-col items-center justify-center text-center">
        {children}
      </div>
    </div>
  )
}

EmptyPlaceholder.Icon = function EmptyPlaceholderIcon({
  className,
  children,
  ...props
}: React.HTMLAttributes<HTMLDivElement>) {
  return (
    <div
      className={cn(
        'flex h-20 w-20 items-center justify-center rounded-full bg-muted',
        className
      )}
      {...props}
    >
      {children}
    </div>
  )
}

EmptyPlaceholder.Title = function EmptyPlaceholderTitle({
  className,
  children,
  ...props
}: React.HTMLAttributes<HTMLHeadingElement>) {
  return (
    <h2 className={cn('mt-6 text-xl font-semibold', className)} {...props}>
      {children}
    </h2>
  )
}

EmptyPlaceholder.Description = function EmptyPlaceholderDescription({
  className,
  children,
  ...props
}: React.HTMLAttributes<HTMLParagraphElement>) {
  return (
    <p
      className={cn(
        'mb-8 mt-2 text-center text-sm font-normal leading-6 text-muted-foreground',
        className
      )}
      {...props}
    >
      {children}
    </p>
  )
}

function EnvironmentVariablesLoadingState() {
  return (
    <div
      className="space-y-6"
      role="status"
      aria-label="Loading environment variables"
    >
      <div>
        <div className="flex flex-row items-center justify-between mb-6">
          <div className="space-y-1.5">
            <Skeleton className="h-8 w-[230px]" />
            <Skeleton className="h-5 w-[450px]" />
          </div>
        </div>

        <div className="mt-6 space-y-6">
          {[...Array(3)].map((_, i) => (
            <div key={i} className="flex items-center justify-between py-4">
              <div className="space-y-2">
                <Skeleton className="h-5 w-[180px]" />
                <div className="flex gap-2">
                  <Skeleton className="h-6 w-20 rounded-full" />
                  <Skeleton className="h-6 w-20 rounded-full" />
                </div>
              </div>
              <div className="flex items-center gap-2">
                <Skeleton className="h-4 w-[120px]" />
                <div className="flex gap-2">
                  <Skeleton className="h-9 w-16" />
                  <Skeleton className="h-9 w-16" />
                  <Skeleton className="h-9 w-16" />
                </div>
              </div>
            </div>
          ))}
        </div>
      </div>
    </div>
  )
}

function DiscoveredEnvironmentVariableRow({
  variable,
  layout,
}: {
  variable: DiscoveredEnvironmentVariable
  layout: VariableTableLayout
}) {
  return (
    <TableRow className="border-b border-border/60">
      <TableCell />
      <TableCell>
        <p className="font-mono text-sm [overflow-wrap:anywhere]">
          <BreakableKey name={variable.key} />
        </p>
        {variable.description && (
          <p className="mt-1 text-sm text-muted-foreground max-w-xs">
            {variable.description}
          </p>
        )}
        <p className="mt-1 text-xs text-muted-foreground">
          {variable.sources.join(', ')}
        </p>
        {!layout.valueColumn && (
          <p className="mt-1 text-sm text-muted-foreground">Not configured</p>
        )}
      </TableCell>
      {layout.valueColumn && (
        <TableCell className="text-sm text-muted-foreground">
          Not configured
        </TableCell>
      )}
      {layout.environmentsColumn && (
        <TableCell className="text-sm text-muted-foreground">—</TableCell>
      )}
      <TableCell>
        <EnvironmentVariableChecks
          compact
          checks={[
            {
              id: 'configuration',
              status: 'warning',
              label: 'Value missing',
              detail:
                'Declared in your repository but not configured in Temps.',
            },
          ]}
        />
      </TableCell>
      <TableCell className="text-right">
        {/* The value column or stack already says "Not configured". */}
        <span className="sr-only">Not added</span>
      </TableCell>
    </TableRow>
  )
}

export function EnvironmentVariablesSettings({
  project,
}: EnvironmentVariablesSettingsProps) {
  const checksQuery = useHttpChecks(project.id)
  const notifyChange = useVariableChangeRedeploy(project)
  const checksByVariable = useMemo(
    () => indicatorsBySubject(checksQuery.data ?? [], 'env_var'),
    [checksQuery.data]
  )
  const [isAddDialogOpen, setIsAddDialogOpen] = useState(false)
  const [isImportDialogOpen, setIsImportDialogOpen] = useState(false)
  const [isRawEditorOpen, setIsRawEditorOpen] = useState(false)

  const [selectedVariables, setSelectedVariables] = useState<Set<number>>(
    new Set()
  )
  const [isBulkDeleteDialogOpen, setIsBulkDeleteDialogOpen] = useState(false)
  const urlState = useUrlState<'env' | 'environment' | 'q' | 'check' | 'page'>()
  const { get, patch } = urlState
  // The box keeps what was typed locally; `search` is the committed URL value
  // the list is filtered by.
  const [searchText, setSearchText, search] = useUrlSearchText('q', {
    urlState,
    resetKeys: ['page'],
  })
  const [barEnvironmentId] = useEnvironmentFilter()
  const checkFilter = parseCheckFilter(get('check'))
  // A variable's bucket is only known once results have loaded; until then, or
  // when they fail, every variable stays listed rather than the list emptying.
  const checkFilterApplied = checkFilter !== 'all' && checksQuery.isSuccess
  const hasListFilter = search.trim() !== '' || checkFilter !== 'all'
  const [revealAllScope, setRevealAllScope] = useState<string | null>(null)
  const [showComparison, setShowComparison] = useState(false)
  const [filtersOpen, setFiltersOpen] = useState(false)
  const [tableWidthRef, tableWidth] = useElementWidth<HTMLDivElement>()
  const layout = useMemo(() => variableTableLayout(tableWidth), [tableWidth])
  const [comparisonFirstId, setComparisonFirstId] = useState<number | null>(
    null
  )
  const [comparisonSecondId, setComparisonSecondId] = useState<number | null>(
    null
  )

  const {
    data: projectEnvironments,
    isError: environmentsFailed,
    isPending: environmentsPending,
    refetch: refetchEnvironments,
  } = useQuery({
    ...getEnvironmentsOptions({
      path: { project_id: project.id },
    }),
    retry: false,
  })
  useKeyboardShortcut({
    key: 'n',
    callback: () => {
      if (projectEnvironments && !environmentsFailed) setIsAddDialogOpen(true)
    },
  })
  const orderedEnvironments = useMemo(
    () => orderEnvironments(projectEnvironments ?? []),
    [projectEnvironments]
  )
  const liveEnvironmentIds = useMemo(
    () =>
      projectEnvironments && !environmentsFailed
        ? new Set(projectEnvironments.map((environment) => environment.id))
        : undefined,
    [projectEnvironments, environmentsFailed]
  )
  const previewIds = useMemo(
    () =>
      new Set(
        orderedEnvironments
          .filter((environment) => environment.is_preview)
          .map((environment) => environment.id)
      ),
    [orderedEnvironments]
  )
  const comparisonFirst =
    orderedEnvironments.find((env) => env.id === comparisonFirstId) ??
    orderedEnvironments[0]
  const comparisonSecond =
    orderedEnvironments.find(
      (env) => env.id === comparisonSecondId && env.id !== comparisonFirst?.id
    ) ?? orderedEnvironments.find((env) => env.id !== comparisonFirst?.id)

  // The project bar picks the environment, so the list shows the variables a
  // deployment there receives. Undefined while there are no environments to pick.
  const selectedEnvironment = orderedEnvironments.find(
    (env) => env.id === barEnvironmentId
  )
  // Links saved from this page's former picker carry `?environment=<id>` next to
  // the bar's `?env=`, and the table followed the former.
  const linkedSlug = legacyEnvironmentSlug(
    orderedEnvironments,
    get('environment')
  )
  useEffect(() => {
    if (linkedSlug) patch({ env: linkedSlug, environment: null })
  }, [linkedSlug, patch])
  const selectedEnvId = selectedEnvironment?.id ?? null
  const filterScope = `${project.id}:${selectedEnvId ?? 'all'}:${search}:${checkFilter}`
  const showAllValues = revealAllScope === filterScope
  const requestedPage = get('page')

  const {
    data: envVariables,
    refetch,
    isLoading,
    isError: variablesFailed,
  } = useQuery({
    ...getEnvironmentVariablesOptions({
      path: {
        project_id: project.id,
      },
    }),
    // Variables are also written through the API and CLI; keep the list in
    // step with them while it is on screen (paused when the tab is hidden).
    refetchOnWindowFocus: refetchOnFocusWhenStale,
    refetchInterval: IDLE_LIST_POLL_MS,
  })
  const refetchEnvVariables = useCallback(() => void refetch(), [refetch])

  const {
    data: resolvedEnvVars,
    isError: resolvedFailed,
    isPending: resolvedPending,
    refetch: refetchResolved,
  } = useQuery({
    queryKey: ['resolved-env-vars', project.id, selectedEnvId],
    queryFn: () => getResolvedEnvVars(project.id, selectedEnvId ?? undefined),
    staleTime: 15_000,
    refetchOnWindowFocus: refetchOnFocusWhenStale,
    refetchInterval: IDLE_LIST_POLL_MS,
    enabled: Boolean(projectEnvironments) && !environmentsFailed,
  })

  const resolvedByKey = useMemo(
    () => indexResolvedByKey(resolvedEnvVars),
    [resolvedEnvVars]
  )

  const isDockerCompose = project.preset === 'docker-compose'
  const isPublicRepository = project.is_public_repo
  const publicProvider = publicRepositoryProvider(project.git_url)
  const publicRepository = parsePublicRepositoryUrl(project.git_url)
  const composeConfig =
    (project.preset_config as Record<string, unknown> | null) ?? {}
  const composePath =
    (composeConfig.composePath as string | undefined) ??
    (composeConfig.compose_path as string | undefined) ??
    'docker-compose.yml'
  const composeRepositoryPath = repositoryFilePath(
    project.directory,
    composePath
  )

  const { data: repositoryData } = useQuery({
    queryKey: [
      'environment-variable-repository',
      project.repo_owner,
      project.repo_name,
      project.git_provider_connection_id,
    ],
    queryFn: async () => {
      if (
        !project.repo_owner ||
        !project.repo_name ||
        !project.git_provider_connection_id
      ) {
        return null
      }
      const response = await listRepositoriesByConnection({
        path: { connection_id: project.git_provider_connection_id },
        query: { search: project.repo_name, per_page: 100 },
        throwOnError: true,
      })
      return (
        response.data?.repositories?.find(
          (repository) =>
            repository.owner === project.repo_owner &&
            repository.name === project.repo_name
        ) ?? null
      )
    },
    enabled:
      isDockerCompose &&
      !isPublicRepository &&
      !!project.repo_owner &&
      !!project.repo_name,
  })

  const connectedEnvExample = useQuery({
    ...getRepositoryEnvExampleLiveOptions({
      path: { repository_id: repositoryData?.id ?? 0 },
      query: {
        branch: project.main_branch,
        root_directory: project.directory || './',
      },
    }),
    enabled: isDockerCompose && !!repositoryData?.id,
  })
  const publicEnvExample = useQuery({
    ...detectPublicEnvExampleOptions({
      path: {
        provider: publicProvider,
        owner: project.repo_owner ?? '',
        repo: project.repo_name ?? '',
      },
      query: {
        branch: project.main_branch,
        root_directory: project.directory || './',
        base_url: publicRepository?.instanceUrl,
      },
    }),
    enabled:
      isDockerCompose &&
      isPublicRepository &&
      !!project.repo_owner &&
      !!project.repo_name,
  })
  const connectedComposeServices = useQuery({
    ...getRepositoryComposeServicesLiveOptions({
      path: { repository_id: repositoryData?.id ?? 0 },
      query: { branch: project.main_branch, path: composeRepositoryPath },
    }),
    enabled: isDockerCompose && !!repositoryData?.id,
  })
  const publicComposeServices = useQuery({
    ...getPublicComposeServicesOptions({
      path: {
        provider: publicProvider,
        owner: project.repo_owner ?? '',
        repo: project.repo_name ?? '',
      },
      query: {
        branch: project.main_branch,
        path: composeRepositoryPath,
        base_url: publicRepository?.instanceUrl,
      },
    }),
    enabled:
      isDockerCompose &&
      isPublicRepository &&
      !!project.repo_owner &&
      !!project.repo_name,
  })

  const integrationOnlyResolved = useMemo(() => {
    if (!resolvedEnvVars) return [] as ResolvedEnvVar[]
    const manualKeys = new Set(
      (envVariables ?? [])
        .filter((v) => variableAppliesToEnvironment(v, selectedEnvironment))
        .map((v) => v.key)
    )
    return resolvedEnvVars
      .filter(
        (entry) =>
          entry.source.type === 'integration' && !manualKeys.has(entry.key)
      )
      .sort((a, b) => a.key.localeCompare(b.key))
  }, [resolvedEnvVars, envVariables, selectedEnvironment])

  const createMutation = useMutation({
    ...createEnvironmentVariableMutation(),
    meta: {
      errorTitle: 'Failed to create environment variable',
    },
    onSuccess: () => {
      setIsAddDialogOpen(false)
      refetch()
    },
  })

  const handleCreateVariable = async (values: {
    key: string
    value: string
    environments: number[]
    includeInPreview: boolean
    isSecret: boolean
  }) => {
    const created = await createMutation.mutateAsync({
      path: {
        project_id: project.id,
      },
      body: {
        key: values.key,
        value: values.value,
        environment_ids: values.environments,
        include_in_preview: values.includeInPreview,
        is_secret: values.isSecret,
      },
    })
    void notifyChange(`${values.key} created`, values.environments)
    if (created.secret_suggestion) {
      toast.warning(`${created.secret_suggestion.message}.`, {
        description:
          'It is flagged in the list: store it as a secret, or dismiss the flag if it is not one.',
      })
    }
  }

  const handleImportVariables = async (
    variables: { key: string; value: string; environments?: number[] }[]
  ) => {
    let successCount = 0
    let errorCount = 0
    const importedScopes: number[][] = []

    for (const variable of variables) {
      try {
        await createMutation.mutateAsync({
          path: {
            project_id: project.id,
          },
          body: {
            key: variable.key,
            value: variable.value,
            environment_ids: variable.environments || [],
            include_in_preview: false,
          },
        })
        successCount++
        importedScopes.push(variable.environments || [])
      } catch {
        errorCount++
      }
    }

    if (successCount > 0) {
      void notifyChange(
        `Successfully imported ${successCount} variable${successCount !== 1 ? 's' : ''}`,
        combinedScope(importedScopes)
      )
    }
    if (errorCount > 0) {
      toast.error(
        `Failed to import ${errorCount} variable${errorCount !== 1 ? 's' : ''}`
      )
    }

    refetch()
  }

  const existingKeys = useMemo(() => {
    return new Set((envVariables ?? []).map((v) => v.key))
  }, [envVariables])

  const discoveredMissingVariables = (() => {
    if (!isDockerCompose) return [] as DiscoveredEnvironmentVariable[]

    const configuredKeys = new Set(
      (envVariables ?? [])
        .filter((variable) =>
          variableAppliesToEnvironment(variable, selectedEnvironment)
        )
        .map((variable) => variable.key)
    )
    for (const resolved of environmentsFailed ? [] : (resolvedEnvVars ?? []))
      configuredKeys.add(resolved.key)

    const envExample = isPublicRepository
      ? publicEnvExample.data
      : connectedEnvExample.data
    const envExamplePath = envExample?.path ?? '.env.example'
    const envExampleVariables = (envExample?.variables ?? []).map(
      (variable) => {
        const raw = variable as {
          key: string
          description?: string | null
        }
        return {
          key: raw.key,
          description: raw.description,
        }
      }
    )

    const composeServices = isPublicRepository
      ? publicComposeServices.data?.services
      : connectedComposeServices.data?.services
    const serviceVariables = (composeServices ?? []).map((service) => {
      const raw = service as {
        name: string
        environmentVariables?: string[]
        environment_variables?: string[]
      }
      return {
        name: raw.name,
        environmentVariables:
          raw.environmentVariables ?? raw.environment_variables ?? [],
      }
    })

    return discoverComposeEnvironmentVariables({
      configuredKeys,
      envExamplePath,
      envExampleVariables,
      composePath: composeRepositoryPath,
      composeServices: serviceVariables,
    })
  })()

  const deleteMutation = useMutation({
    ...deleteEnvironmentVariableMutation(),
    meta: {
      errorTitle: 'Failed to delete environment variable',
    },
  })

  const matchesName = (variable: { key: string }) =>
    variable.key.toLowerCase().includes(search.trim().toLowerCase())
  // Alphabetical, so saving a variable never moves it in the list.
  const listedVariables = variablesToList(
    envVariables ?? [],
    orderedEnvironments,
    selectedEnvironment
  )
    .filter(matchesName)
    .sort((a, b) => a.key.localeCompare(b.key) || a.id - b.id)
  const matchesCheckFilter = (variableId: number) =>
    !checkFilterApplied ||
    checkFilterBucket(checksByVariable.get(variableId) ?? []) === checkFilter
  const visibleVariables = listedVariables.filter((variable) =>
    matchesCheckFilter(variable.id)
  )
  // Integration values have no checks; a discovered variable's only finding is
  // its missing value, which its row shows as a warning.
  const visibleIntegrations =
    environmentsFailed || (checkFilterApplied && checkFilter !== 'unchecked')
      ? []
      : integrationOnlyResolved.filter(matchesName)
  const visibleDiscovered =
    checkFilterApplied && checkFilter !== 'warning'
      ? []
      : discoveredMissingVariables.filter(matchesName)
  const visibleCount =
    visibleVariables.length +
    visibleIntegrations.length +
    visibleDiscovered.length
  // The three kinds are one list to page through.
  const { page, totalPages } = variablePage(requestedPage, visibleCount)
  const pageVariableIds = rowsOnPage(visibleVariables, page).map((v) => v.id)
  const shownIds = new Set(pageVariableIds)
  const keptIds = useKeptRows(
    `${filterScope}:${requestedPage ?? 1}`,
    pageVariableIds
  )
  const mountedVariables = listedVariables.filter((v) => keptIds.has(v.id))
  const visibleSelectedIds = new Set(
    visibleVariables.filter((v) => selectedVariables.has(v.id)).map((v) => v.id)
  )

  // Reset before rendering a different filter scope, so stale selection or
  // plaintext cannot briefly appear in the newly filtered list.
  const [previousFilterScope, setPreviousFilterScope] = useState(filterScope)
  if (previousFilterScope !== filterScope) {
    setPreviousFilterScope(filterScope)
    setSelectedVariables(new Set())
    setIsBulkDeleteDialogOpen(false)
    setRevealAllScope(null)
  }

  // Another environment's list starts at its first page. Not before the
  // environment is known, or the page in a link would be dropped on arrival,
  // and not on Back or Forward, which return to the page they left.
  const navigationType = useNavigationType()
  const environmentKnown = !environmentsPending && !linkedSlug
  const pagedEnvironment = useRef<number | null | undefined>(undefined)
  useEffect(() => {
    if (!environmentKnown) return
    const previous = pagedEnvironment.current
    pagedEnvironment.current = selectedEnvId
    if (previous === undefined || previous === selectedEnvId) return
    if (navigationType !== 'POP') patch({ page: null })
  }, [environmentKnown, selectedEnvId, navigationType, patch])

  const handleSelectVariable = useCallback((id: number) => {
    setSelectedVariables((prev) => {
      const newSet = new Set(prev)
      if (newSet.has(id)) {
        newSet.delete(id)
      } else {
        newSet.add(id)
      }
      return newSet
    })
  }, [])

  const handleSelectAll = () => {
    if (visibleSelectedIds.size === visibleVariables.length) {
      setSelectedVariables(new Set())
    } else {
      setSelectedVariables(new Set(visibleVariables.map((v) => v.id)))
    }
  }

  const selectedRows = (envVariables ?? []).filter((v) =>
    visibleSelectedIds.has(v.id)
  )
  const selectedKeys = selectedRows.map((v) => v.key)

  const handleBulkDelete = async () => {
    let successCount = 0
    let errorCount = 0
    const deletedScopes: number[][] = []

    for (const varId of visibleSelectedIds) {
      try {
        await deleteMutation.mutateAsync({
          path: {
            project_id: project.id,
            var_id: varId,
          },
        })
        successCount++
        deletedScopes.push(
          (envVariables ?? [])
            .find((variable) => variable.id === varId)
            ?.environments.map((env) => env.id) ?? []
        )
      } catch {
        errorCount++
      }
    }

    if (successCount > 0) {
      void notifyChange(
        `Successfully deleted ${successCount} variable${successCount !== 1 ? 's' : ''}`,
        combinedScope(deletedScopes)
      )
    }
    if (errorCount > 0) {
      toast.error(
        `Failed to delete ${errorCount} variable${errorCount !== 1 ? 's' : ''}`
      )
    }

    setSelectedVariables(new Set())
    setIsBulkDeleteDialogOpen(false)
    refetch()
  }

  // Until the environment is known, the list would mix in the others' variables.
  if (isLoading || environmentsPending || linkedSlug) {
    return <EnvironmentVariablesLoadingState />
  }

  // A failed background refresh keeps the rows already loaded: replacing the
  // table with this error view would unmount an open editor and its draft.
  if (variablesFailed && envVariables === undefined)
    return (
      <div role="alert" className="space-y-3">
        <p>Could not load environment variables for {project.name}.</p>
        <Button onClick={() => void refetch()}>Retry variables</Button>
      </div>
    )

  const hasManualVariables = (envVariables?.length ?? 0) > 0
  // Whether any exist, not whether the filters show them: narrowing a list to
  // nothing is not the same as the project having no variables.
  const hasIntegrationVariables =
    !environmentsFailed && integrationOnlyResolved.length > 0
  const hasDiscoveredVariables = discoveredMissingVariables.length > 0
  const hasVariables =
    hasManualVariables || hasIntegrationVariables || hasDiscoveredVariables
  const hasRevealableVariables =
    visibleVariables.some((variable) => !variable.is_secret) ||
    visibleIntegrations.length > 0
  const revealAllButton = hasRevealableVariables && (
    <Button
      variant="ghost"
      size="sm"
      onClick={() => setRevealAllScope(showAllValues ? null : filterScope)}
      aria-label={showAllValues ? 'Hide all values' : 'Show all values'}
      title={showAllValues ? 'Hide all values' : 'Show all values'}
    >
      {showAllValues ? (
        <EyeOff className="h-4 w-4" />
      ) : (
        <Eye className="h-4 w-4" />
      )}
    </Button>
  )
  const selectedCount = visibleSelectedIds.size
  const selectedElsewhere =
    selectedCount -
    pageVariableIds.filter((id) => visibleSelectedIds.has(id)).length
  const allSelected =
    selectedCount === visibleVariables.length && visibleVariables.length > 0
  const { missingInFirst, missingInSecond } =
    comparisonFirst && comparisonSecond
      ? compareEnvironmentVariableKeys(
          envVariables ?? [],
          comparisonFirst,
          comparisonSecond
        )
      : { missingInFirst: [], missingInSecond: [] }

  return (
    <div className="space-y-6">
      <div>
        <div className="flex flex-col gap-4 mb-5 sm:flex-row sm:items-start sm:justify-between">
          <PageHeader
            title="Environment variables"
            description="Values and automatic credential checks across environments."
          />
          {(hasVariables ||
            orderedEnvironments.length > 0 ||
            Boolean(search)) && (
            <div className="flex flex-wrap items-center gap-2">
              {/* Icon-only. A dot flags a filter that is narrowing the list
                  while the row is collapsed. */}
              <Button
                variant={filtersOpen ? 'secondary' : 'outline'}
                size="icon"
                className="relative shrink-0"
                onClick={() => setFiltersOpen((open) => !open)}
                aria-expanded={filtersOpen}
                aria-controls="variable-filters"
                title={filtersOpen ? 'Hide filters' : 'Show filters'}
              >
                <ListFilter className="h-4 w-4" aria-hidden="true" />
                {/* Named by content, not aria-label (WCAG 2.5.3). */}
                <span className="sr-only">Filters</span>
                {!filtersOpen && hasListFilter && (
                  <span
                    className="absolute right-1.5 top-1.5 h-2 w-2 rounded-full bg-primary"
                    aria-hidden="true"
                  />
                )}
              </Button>
              {/* One control for every way of adding: a variable, or many as .env. */}
              <div className="flex flex-1 sm:flex-initial">
                {/* The attached .env menu already widens this control, so
                    the N shortcut lives in the tooltip and accessible
                    shortcut instead of an inline badge. */}
                <Button
                  disabled={environmentsFailed || environmentsPending}
                  onClick={() => setIsAddDialogOpen(true)}
                  className="flex-1 rounded-r-none px-3 sm:flex-initial"
                  title="Add a variable (N)"
                  aria-keyshortcuts="N"
                >
                  <Plus className="h-4 w-4 sm:mr-1.5" />
                  <span className="max-sm:sr-only">Add variable</span>
                </Button>
                <DropdownMenu>
                  <DropdownMenuTrigger asChild>
                    <Button
                      disabled={environmentsFailed || environmentsPending}
                      aria-label="Import or edit as .env"
                      className="rounded-l-none border-l border-primary-foreground/20 px-2"
                    >
                      <ChevronDown className="h-4 w-4" />
                    </Button>
                  </DropdownMenuTrigger>
                  <DropdownMenuContent align="end" className="w-72">
                    <DropdownMenuItem
                      className="flex-col items-start gap-0.5"
                      onClick={() => setIsImportDialogOpen(true)}
                    >
                      <span className="flex items-center gap-2 font-medium">
                        <Upload className="h-4 w-4" />
                        Import .env
                      </span>
                      <span className="text-xs text-muted-foreground">
                        Add new variables from a file or pasted text. Existing
                        ones are left alone.
                      </span>
                    </DropdownMenuItem>
                    <DropdownMenuItem
                      className="flex-col items-start gap-0.5"
                      disabled={orderedEnvironments.length === 0}
                      onClick={() => setIsRawEditorOpen(true)}
                    >
                      <span className="flex items-center gap-2 font-medium">
                        <FileText className="h-4 w-4" />
                        Edit as .env
                      </span>
                      <span className="text-xs text-muted-foreground">
                        View, copy or edit one environment as text. Removing a
                        line removes the variable.
                      </span>
                    </DropdownMenuItem>
                  </DropdownMenuContent>
                </DropdownMenu>
              </div>
            </div>
          )}
        </div>
        <div className="mb-5">
          <InheritedVariablesPanel project={project} />
        </div>
        {(hasVariables ||
          orderedEnvironments.length > 0 ||
          Boolean(search)) && (
          <Collapsible open={filtersOpen} onOpenChange={setFiltersOpen}>
            <CollapsibleContent id="variable-filters">
              <div className="flex flex-wrap items-center gap-3 border-b pb-3">
                <Input
                  aria-label="Filter environment variables by name"
                  placeholder="Filter by variable name…"
                  value={searchText}
                  onChange={(event) => setSearchText(event.target.value)}
                  className="w-full sm:w-72"
                />
                <div className="flex flex-wrap items-center gap-2">
                  <Label
                    htmlFor="variable-check-select"
                    className="text-xs text-muted-foreground"
                  >
                    Checks
                  </Label>
                  <Select
                    // A filter from a link stays clearable while results are
                    // missing, or it would apply by surprise once they load.
                    disabled={!checksQuery.isSuccess && checkFilter === 'all'}
                    value={checkFilter}
                    onValueChange={(check) =>
                      patch(
                        { check: check === 'all' ? null : check, page: null },
                        { replace: false }
                      )
                    }
                  >
                    <SelectTrigger
                      id="variable-check-select"
                      className="h-8 w-[160px] text-sm"
                    >
                      <SelectValue />
                    </SelectTrigger>
                    <SelectContent>
                      <SelectItem value="all">All checks</SelectItem>
                      {CHECK_FILTERS.map((option) => (
                        <SelectItem
                          key={option.value}
                          value={option.value}
                          disabled={!checksQuery.isSuccess}
                        >
                          {option.label}
                        </SelectItem>
                      ))}
                    </SelectContent>
                  </Select>
                </div>
              </div>
            </CollapsibleContent>
          </Collapsible>
        )}

        {/* Outside the collapsible: a link can arrive with the filter already
            on and the row closed, and the list must not look filtered. */}
        {checksQuery.isError && (filtersOpen || checkFilter !== 'all') && (
          <p role="status" className="py-2 text-sm text-muted-foreground">
            Check results could not be loaded, so variables cannot be filtered
            by check right now.
          </p>
        )}

        {environmentsFailed && (
          <div
            role="alert"
            className="flex flex-wrap items-center gap-2 py-3 text-sm"
          >
            <p>
              Could not load environments for {project.name}. You can still
              view, edit values, and delete saved variables. Retry to add
              variables or change environments.
              {!selectedEnvironment &&
                ' Until then, variables from every environment are listed.'}
            </p>
            <Button
              variant="outline"
              size="sm"
              onClick={() => void refetchEnvironments()}
            >
              Retry environments
            </Button>
          </div>
        )}
        {resolvedFailed && !environmentsFailed && (
          <div role="alert" className="py-3 text-sm">
            Could not load service variables for this environment.{' '}
            <Button variant="link" onClick={() => void refetchResolved()}>
              Retry service variables
            </Button>
          </div>
        )}
        <div className="mt-2">
          {!hasVariables &&
          !environmentsFailed &&
          (environmentsPending || resolvedPending) ? (
            <p role="status">Loading service variables…</p>
          ) : !hasVariables && resolvedFailed ? null : !hasVariables ? (
            <EmptyPlaceholder>
              <EmptyPlaceholder.Icon>
                <KeyRound className="h-6 w-6" />
              </EmptyPlaceholder.Icon>
              <EmptyPlaceholder.Title>
                No environment variables
              </EmptyPlaceholder.Title>
              <EmptyPlaceholder.Description>
                Add environment variables to configure your service across
                different environments.
              </EmptyPlaceholder.Description>
              <div className="flex gap-2">
                <Button
                  variant="outline"
                  disabled={environmentsFailed || environmentsPending}
                  onClick={() => setIsImportDialogOpen(true)}
                >
                  <Upload className="h-4 w-4 mr-2" />
                  Import .env File
                </Button>
                <Button
                  disabled={environmentsFailed || environmentsPending}
                  onClick={() => setIsAddDialogOpen(true)}
                >
                  <Plus className="h-4 w-4 mr-2" />
                  Add variable
                  <KbdBadge keys={['N']} className="ml-2" />
                </Button>
              </div>
            </EmptyPlaceholder>
          ) : (
            <>
              {selectedCount > 0 && (
                <div className="mb-2 flex flex-wrap items-center gap-2 text-sm">
                  <span className="text-muted-foreground">
                    {selectedCount} selected
                    {selectedElsewhere > 0 &&
                      `, ${selectedElsewhere} on other pages`}
                  </span>
                  <Button
                    variant="ghost"
                    size="sm"
                    className="text-destructive"
                    onClick={() => setIsBulkDeleteDialogOpen(true)}
                  >
                    Delete {selectedCount} selected
                  </Button>
                </div>
              )}
              <div ref={tableWidthRef} className="w-full min-w-0">
                <Table
                  className="w-full table-fixed text-sm [&_td]:px-3 [&_td]:py-2 [&_th]:px-3"
                  aria-label="Environment variables"
                >
                  <TableHeader>
                    <TableRow className="text-left">
                      <TableHead scope="col" className="w-10">
                        <Checkbox
                          checked={
                            allSelected
                              ? true
                              : selectedCount > 0
                                ? 'indeterminate'
                                : false
                          }
                          disabled={visibleVariables.length === 0}
                          onCheckedChange={handleSelectAll}
                          aria-label={
                            allSelected
                              ? 'Deselect all environment variables'
                              : 'Select all environment variables'
                          }
                        />
                      </TableHead>
                      <TableHead scope="col">
                        <div className="flex items-center gap-2">
                          Variable
                          {!layout.valueColumn && revealAllButton}
                        </div>
                      </TableHead>
                      {layout.valueColumn && (
                        <TableHead scope="col" className="w-[22%]">
                          <div className="flex items-center gap-2">
                            Value
                            {revealAllButton}
                          </div>
                        </TableHead>
                      )}
                      {layout.environmentsColumn && (
                        <TableHead scope="col" className="w-44">
                          Environments
                        </TableHead>
                      )}
                      <TableHead scope="col" className="w-20">
                        Checks
                      </TableHead>
                      <TableHead scope="col" className="w-14 text-right">
                        <span className="sr-only">Actions</span>
                      </TableHead>
                    </TableRow>
                  </TableHeader>
                  <TableBody>
                    {visibleCount === 0 && (
                      <TableRow>
                        <TableCell
                          colSpan={variableTableColumnCount(layout)}
                          className="py-8! text-center text-muted-foreground"
                        >
                          {resolvedPending
                            ? 'Loading service variables…'
                            : hasListFilter
                              ? 'No variables match these filters.'
                              : `No variables apply to ${selectedEnvironment?.name ?? 'this environment'}.`}
                          {hasListFilter && (
                            <Button
                              variant="link"
                              onClick={() =>
                                patch({ q: null, check: null, page: null })
                              }
                            >
                              Clear filters
                            </Button>
                          )}
                        </TableCell>
                      </TableRow>
                    )}
                    {mountedVariables.map((variable) => {
                      const hidden = !shownIds.has(variable.id)
                      return (
                        <EnvironmentVariableRow
                          key={`${filterScope}:${variable.id}`}
                          variable={variable}
                          project={project}
                          refetchEnvVariables={refetchEnvVariables}
                          isSelected={selectedVariables.has(variable.id)}
                          onSelect={handleSelectVariable}
                          showAllValues={showAllValues}
                          hidden={hidden}
                          layout={layout}
                          resolved={resolvedByKey.get(variable.key)}
                          checks={
                            checksQuery.isError
                              ? CHECKS_UNAVAILABLE
                              : checksQuery.isPending
                                ? CHECKS_LOADING
                                : (checksByVariable.get(variable.id) ??
                                  NO_CHECKS)
                          }
                          previewIds={previewIds}
                          liveEnvironmentIds={liveEnvironmentIds}
                          allEnvironments={
                            projectEnvironments ?? NO_ENVIRONMENTS
                          }
                          environmentChoicesAvailable={
                            !environmentsFailed && !environmentsPending
                          }
                        />
                      )
                    })}
                    {rowsOnPage(
                      visibleIntegrations,
                      page,
                      visibleVariables.length
                    ).map((entry) => (
                      <IntegrationEnvVarRow
                        key={`${filterScope}:integration-${entry.key}`}
                        projectId={project.id}
                        resolved={entry}
                        layout={layout}
                        showAllValues={showAllValues}
                        environmentId={selectedEnvId}
                        previewIds={previewIds}
                      />
                    ))}
                    {rowsOnPage(
                      visibleDiscovered,
                      page,
                      visibleVariables.length + visibleIntegrations.length
                    ).map((variable) => (
                      <DiscoveredEnvironmentVariableRow
                        key={`discovered-${variable.key}`}
                        variable={variable}
                        layout={layout}
                      />
                    ))}
                  </TableBody>
                </Table>
                {totalPages > 1 && (
                  <ResponsivePagination
                    className="pt-3"
                    ariaLabel="Environment variable pages"
                    page={page}
                    pageSize={VARIABLES_PER_PAGE}
                    total={visibleCount}
                    totalPages={totalPages}
                    onPageChange={(next) =>
                      patch(
                        { page: next === 1 ? null : next },
                        { replace: false }
                      )
                    }
                  />
                )}
              </div>
              {hasManualVariables && comparisonFirst && comparisonSecond && (
                <section
                  className="mt-4 rounded-lg border border-border/70 bg-card"
                  aria-label="Compare environment variables"
                >
                  <button
                    type="button"
                    className="flex w-full items-center justify-between gap-3 px-4 py-3 text-left text-sm font-medium hover:bg-muted/40"
                    onClick={() => setShowComparison((current) => !current)}
                    aria-expanded={showComparison}
                    aria-controls="environment-variable-comparison"
                  >
                    <span>Compare environments</span>
                    <ChevronDown
                      className={cn(
                        'size-4 shrink-0 text-muted-foreground transition-transform',
                        showComparison && 'rotate-180'
                      )}
                    />
                  </button>
                  <div
                    id="environment-variable-comparison"
                    hidden={!showComparison}
                    className="border-t p-4"
                  >
                    <div className="flex flex-col gap-3 sm:flex-row sm:items-start sm:justify-between">
                      <div>
                        <p className="mt-1 text-xs text-muted-foreground">
                          Keys present in one environment but missing from the
                          other. Preview inheritance is included.
                        </p>
                      </div>
                      <div className="flex flex-col gap-2 sm:flex-row">
                        <Select
                          value={String(comparisonFirst.id)}
                          onValueChange={(value) =>
                            setComparisonFirstId(Number(value))
                          }
                        >
                          <SelectTrigger
                            className="w-full sm:w-[180px]"
                            aria-label="First comparison environment"
                          >
                            <SelectValue />
                          </SelectTrigger>
                          <SelectContent>
                            {orderedEnvironments.map((env) => (
                              <SelectItem key={env.id} value={String(env.id)}>
                                {env.name}
                              </SelectItem>
                            ))}
                          </SelectContent>
                        </Select>
                        <Select
                          value={String(comparisonSecond.id)}
                          onValueChange={(value) =>
                            setComparisonSecondId(Number(value))
                          }
                        >
                          <SelectTrigger
                            className="w-full sm:w-[180px]"
                            aria-label="Second comparison environment"
                          >
                            <SelectValue />
                          </SelectTrigger>
                          <SelectContent>
                            {orderedEnvironments.map((env) => (
                              <SelectItem key={env.id} value={String(env.id)}>
                                {env.name}
                              </SelectItem>
                            ))}
                          </SelectContent>
                        </Select>
                      </div>
                    </div>
                    <div className="mt-4 grid gap-3 sm:grid-cols-2">
                      {[
                        { environment: comparisonFirst, keys: missingInFirst },
                        {
                          environment: comparisonSecond,
                          keys: missingInSecond,
                        },
                      ].map(({ environment, keys }) => (
                        <div
                          key={environment.id}
                          className="rounded-md border p-3"
                        >
                          <div className="flex items-center justify-between gap-2">
                            <h4 className="text-sm font-medium truncate">
                              {environment.name}
                            </h4>
                            <span className="shrink-0 text-xs text-muted-foreground">
                              {keys.length} missing
                            </span>
                          </div>
                          {keys.length === 0 ? (
                            <p className="mt-2 text-xs text-emerald-700 dark:text-emerald-400">
                              No keys missing relative to{' '}
                              {environment.id === comparisonFirst.id
                                ? comparisonSecond.name
                                : comparisonFirst.name}
                            </p>
                          ) : (
                            <ul
                              tabIndex={0}
                              className="mt-2 max-h-32 space-y-1 overflow-y-auto text-xs font-mono"
                            >
                              {keys.map((key) => (
                                <li key={key} className="break-all">
                                  {key}
                                </li>
                              ))}
                            </ul>
                          )}
                        </div>
                      ))}
                    </div>
                  </div>
                </section>
              )}
            </>
          )}
        </div>
      </div>

      <AddEnvironmentVariableDialog
        isOpen={isAddDialogOpen}
        onOpenChange={setIsAddDialogOpen}
        onSubmit={handleCreateVariable}
        allEnvironments={projectEnvironments ?? []}
        disabledReason={
          environmentsFailed || environmentsPending
            ? 'Environment choices are unavailable. Retry environments before adding variables.'
            : undefined
        }
      />
      <ImportEnvDialog
        isOpen={isImportDialogOpen}
        onOpenChange={setIsImportDialogOpen}
        onImport={handleImportVariables}
        allEnvironments={projectEnvironments ?? []}
        existingKeys={existingKeys}
        disabledReason={
          environmentsFailed || environmentsPending
            ? 'Environment choices are unavailable. Retry environments before importing variables.'
            : undefined
        }
      />

      <RawEnvironmentVariablesEditor
        open={isRawEditorOpen}
        onOpenChange={setIsRawEditorOpen}
        projectId={project.id}
        variables={envVariables ?? []}
        environments={orderedEnvironments}
        initialEnvironmentId={selectedEnvId}
        onApplied={(title, scope) => {
          void notifyChange(title, scope)
          void refetch()
          void refetchResolved()
        }}
      />

      <ConfirmDeleteDialog
        open={isBulkDeleteDialogOpen}
        onOpenChange={setIsBulkDeleteDialogOpen}
        resourceType="environment variables"
        resourceName={summarizeKeys(selectedKeys)}
        consequences={
          <>
            <p>
              Removed from every environment they apply to. Running deployments
              keep the old values until they are redeployed.
            </p>
            <ul className="mt-2 space-y-1">
              {selectedRows.map((variable) => (
                <li key={variable.id}>
                  <span className="font-mono text-foreground">
                    {variable.key}
                  </span>
                  {' · '}
                  {variable.environments.map((env) => env.name).join(', ') ||
                    'no environments'}
                </li>
              ))}
            </ul>
          </>
        }
        onConfirm={() => void handleBulkDelete()}
      />
    </div>
  )
}
