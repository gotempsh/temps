// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ProjectResponse, ProjectSecretResponse } from '@/api/client'
import {
  createProjectSecretMutation,
  deleteProjectSecretMutation,
  getEnvironmentsOptions,
  getProjectSecretQueryKey,
  listProjectSecretsOptions,
} from '@/api/client/@tanstack/react-query.gen'
import { Button } from '@/components/ui/button'
import { PageHeader } from '@temps-sdk/ds'
import { EmptyState } from '@/components/ui/empty-state'
import { ConfirmDeleteDialog } from '@/components/ui/confirm-delete-dialog'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { Input } from '@/components/ui/input'
import { Textarea } from '@/components/ui/textarea'
import { Checkbox } from '@/components/ui/checkbox'
import { Label } from '@/components/ui/label'
import { KbdBadge } from '@/components/ui/kbd-badge'
import { Skeleton } from '@/components/ui/skeleton'
import { ResponsivePagination } from '@/components/ui/responsive-pagination'
import {
  keepPreviousData,
  useMutation,
  useQuery,
  useQueryClient,
} from '@tanstack/react-query'
import { FileLock2, Pencil, Plus, Trash2 } from 'lucide-react'
import { useMemo, useState } from 'react'
import { Link, useLocation, useNavigate } from 'react-router'
import { detailReturnState } from '@/lib/detail-return-path'
import { useVariableChangeRedeploy } from '@/hooks/useVariableChangeRedeploy'
import type { VariableChangeScope } from '@/lib/variable-change-redeploy'
import { toast } from 'sonner'
import { useKeyboardShortcut } from '@/hooks/useKeyboardShortcut'
import { usePageInRange } from '@/hooks/usePageInRange'
import {
  EnvironmentVariableChecks,
  type EnvironmentVariableCheck,
} from './EnvironmentVariableChecks'
import { indicatorsBySubject, useHttpChecks } from './http-checks'
import { SecretEditDialog } from './SecretEditDialog'
import { composeServiceNamesFor } from './secret-form'

interface SecretsSettingsProps {
  project: ProjectResponse
}

// Conservative client-side mirror of the server's validation. The server is
// authoritative; this just lets us surface errors before a round-trip.
const MAX_SECRET_BYTES = 1_048_576 // 1 MiB
const KEY_PATTERN = /^[A-Za-z_][A-Za-z0-9_]{0,254}$/
const SECRETS_PER_PAGE = 20

export function SecretsSettings({ project }: SecretsSettingsProps) {
  const queryClient = useQueryClient()
  const navigate = useNavigate()
  const location = useLocation()
  const notifyChange = useVariableChangeRedeploy(project)
  const checksQuery = useHttpChecks(project.id)
  const checksBySecret = useMemo(
    () => indicatorsBySubject(checksQuery.data ?? [], 'secret'),
    [checksQuery.data]
  )
  const secretPath = (id: number) =>
    `/projects/${project.slug}/settings/secrets/${id}`

  const [page, setPage] = useState(1)
  const secretsQuery = useQuery({
    ...listProjectSecretsOptions({
      path: { project_id: project.id },
      query: { page, page_size: SECRETS_PER_PAGE },
    }),
    placeholderData: keepPreviousData,
  })
  const secretsTotal = secretsQuery.data?.total ?? 0
  const totalPages = Math.max(1, Math.ceil(secretsTotal / SECRETS_PER_PAGE))
  // Deleting the last secret of the last page leaves that page empty.
  usePageInRange(
    page,
    secretsQuery.data && !secretsQuery.isPlaceholderData
      ? { rows: secretsQuery.data.items.length, totalPages }
      : undefined,
    setPage
  )

  const environmentsQuery = useQuery({
    ...getEnvironmentsOptions({
      path: { project_id: project.id },
    }),
  })

  const [isCreateOpen, setIsCreateOpen] = useState(false)
  // The id outlives the dialog so its content stays put while it fades out.
  const [editingSecretId, setEditingSecretId] = useState<number | null>(null)
  const [isEditOpen, setIsEditOpen] = useState(false)

  useKeyboardShortcut({
    key: 'n',
    callback: () => setIsCreateOpen(true),
  })

  // Every page of the list: the key without `query` matches them all.
  const refetchSecrets = () => {
    queryClient.invalidateQueries({
      queryKey: listProjectSecretsOptions({
        path: { project_id: project.id },
      }).queryKey,
    })
  }

  const secrets = secretsQuery.data?.items ?? []
  const editingSecret: ProjectSecretResponse | null =
    secrets.find((s) => s.id === editingSecretId) ?? null
  const liveEnvironmentIds = useMemo(
    () =>
      environmentsQuery.data
        ? new Set(environmentsQuery.data.map((environment) => environment.id))
        : undefined,
    [environmentsQuery.data]
  )
  const composeServiceNames = composeServiceNamesFor(project)
  const isComposeProject = project.preset === 'docker-compose'

  return (
    <div className="space-y-6">
      <PageHeader
        title="Secrets"
        description={
          <>
            Mounted read-only at{' '}
            <code className="rounded bg-muted px-1.5 py-0.5 text-xs">
              /run/secrets/&lt;KEY&gt;
            </code>{' '}
            in every container, never as environment variables or in{' '}
            <code className="rounded bg-muted px-1.5 py-0.5 text-xs">
              docker inspect
            </code>
            . Redeploy to apply changes.
          </>
        }
        actions={
          <Button onClick={() => setIsCreateOpen(true)}>
            <Plus className="h-4 w-4 mr-1" />
            New secret
            <KbdBadge keys={['N']} className="ml-2 hidden sm:inline-flex" />
          </Button>
        }
      />

      {secretsQuery.isPending ? (
        <div className="space-y-2">
          <Skeleton className="h-12 w-full" />
          <Skeleton className="h-12 w-full" />
        </div>
      ) : secrets.length === 0 ? (
        <EmptyState
          size="compact"
          icon={FileLock2}
          title="No secrets yet"
          description="Read one in your app as a file, e.g. /run/secrets/DB_PASSWORD."
        />
      ) : (
        <div className="divide-y border-y">
          {secrets.map((s) => (
            <SecretRow
              key={s.id}
              secret={s}
              projectId={project.id}
              detailPath={secretPath(s.id)}
              liveEnvironmentIds={liveEnvironmentIds}
              checks={checksBySecret.get(s.id) ?? []}
              onEdit={() => {
                setEditingSecretId(s.id)
                setIsEditOpen(true)
              }}
              onManageChecks={() =>
                navigate(secretPath(s.id), {
                  state: detailReturnState(location),
                })
              }
              onDeleted={() => {
                refetchSecrets()
                // Its detail page must not show it from the cache.
                queryClient.removeQueries({
                  queryKey: getProjectSecretQueryKey({
                    path: { project_id: project.id, secret_id: s.id },
                  }),
                })
                void notifyChange(
                  `Secret ${s.key} deleted`,
                  secretScope(s.environments)
                )
              }}
            />
          ))}
        </div>
      )}
      {secretsTotal > SECRETS_PER_PAGE && (
        <ResponsivePagination
          page={page}
          pageSize={SECRETS_PER_PAGE}
          total={secretsTotal}
          totalPages={totalPages}
          onPageChange={setPage}
          ariaLabel="Secret list pagination"
        />
      )}

      <SecretEditDialog
        open={isEditOpen && editingSecret !== null}
        onOpenChange={setIsEditOpen}
        project={project}
        secret={editingSecret}
      />

      <CreateSecretDialog
        key={project.id}
        open={isCreateOpen}
        onOpenChange={setIsCreateOpen}
        projectId={project.id}
        environments={environmentsQuery.data}
        environmentsError={environmentsQuery.isError}
        retryEnvironments={() => void environmentsQuery.refetch()}
        composeServiceNames={composeServiceNames}
        isComposeProject={isComposeProject}
        onCreated={(key, environmentIds) => {
          refetchSecrets()
          void notifyChange(
            `Secret ${key} created`,
            secretScope(environmentIds.map((id) => ({ id })))
          )
        }}
      />
    </div>
  )
}

/**
 * Where a secret is mounted, for its list row. Bindings to deleted
 * environments are kept by the server (a restored environment gets its secrets
 * back) but mount nowhere. They still count as a scope: a secret bound only to
 * deleted environments is not "All environments", which is what an empty
 * binding list means.
 */
function secretScopeLabel(
  environments: Array<{ id: number; name: string }>,
  liveIds: ReadonlySet<number> | undefined
): string {
  if (environments.length === 0) return 'All environments'
  const active = liveIds
    ? environments.filter((environment) => liveIds.has(environment.id))
    : environments
  const deletedCount = environments.length - active.length
  const deleted =
    deletedCount === 0
      ? ''
      : `${deletedCount} deleted ${deletedCount === 1 ? 'environment' : 'environments'}`
  if (active.length === 0) return `Only ${deleted} (not mounted anywhere)`
  const names = active.map((environment) => environment.name).join(', ')
  return deleted ? `${names} • ${deleted}` : names
}

/** A secret with no environments is mounted in every environment. */
function secretScope(environments: Array<{ id: number }>): VariableChangeScope {
  return environments.length === 0
    ? 'all'
    : environments.map((environment) => environment.id)
}

interface SecretRowProps {
  secret: {
    id: number
    key: string
    include_in_preview: boolean
    created_at: string
    updated_at: string
    environments: Array<{ id: number; name: string; main_url: string }>
    compose_services?: string[]
  }
  projectId: number
  detailPath: string
  /** Ids of the project's current environments; undefined while not loaded. */
  liveEnvironmentIds: ReadonlySet<number> | undefined
  checks: EnvironmentVariableCheck[]
  onEdit: () => void
  onManageChecks: () => void
  onDeleted: () => void
}

function SecretRow({
  secret,
  projectId,
  detailPath,
  liveEnvironmentIds,
  checks,
  onEdit,
  onManageChecks,
  onDeleted,
}: SecretRowProps) {
  const location = useLocation()
  const [isDeleteOpen, setIsDeleteOpen] = useState(false)
  const deleteMutation = useMutation({
    ...deleteProjectSecretMutation(),
    onSuccess: () => {
      setIsDeleteOpen(false)
      onDeleted()
    },
    onError: (err: Error) => {
      setIsDeleteOpen(false)
      toast.error(
        err instanceof Error ? err.message : 'Failed to delete secret'
      )
    },
  })

  return (
    <div className="flex items-center gap-3 px-4 py-3">
      <FileLock2 className="h-4 w-4 text-muted-foreground shrink-0" />
      <div className="min-w-0 flex-1">
        <Link
          to={detailPath}
          state={detailReturnState(location)}
          className="block font-mono text-sm truncate underline-offset-4 hover:underline focus-visible:outline-2 focus-visible:outline-ring"
        >
          {secret.key}
        </Link>
        <div className="text-xs text-muted-foreground">
          {secretScopeLabel(secret.environments, liveEnvironmentIds)}
          {secret.include_in_preview ? ' • preview enabled' : ''}
          {secret.compose_services && secret.compose_services.length > 0
            ? ` • only ${secret.compose_services.join(', ')}`
            : ''}
        </div>
      </div>
      <span className="hidden text-xs text-muted-foreground font-mono sm:inline">
        ••••••••
      </span>
      <EnvironmentVariableChecks checks={checks} onManage={onManageChecks} />
      <Button
        variant="ghost"
        size="icon"
        className="text-muted-foreground"
        aria-label={`Edit secret ${secret.key}`}
        onClick={onEdit}
      >
        <Pencil className="h-4 w-4" />
      </Button>
      <Button
        variant="ghost"
        size="icon"
        className="text-muted-foreground hover:text-destructive"
        aria-label={`Delete secret ${secret.key}`}
        onClick={() => setIsDeleteOpen(true)}
      >
        <Trash2 className="h-4 w-4" />
      </Button>
      <ConfirmDeleteDialog
        open={isDeleteOpen}
        onOpenChange={setIsDeleteOpen}
        resourceType="secret"
        resourceName={secret.key}
        consequences="Running containers keep their mounted secret file until the next deployment. New deployments will not receive this secret."
        isPending={deleteMutation.isPending}
        onConfirm={() =>
          deleteMutation.mutate({
            path: { project_id: projectId, secret_id: secret.id },
          })
        }
      />
    </div>
  )
}

interface CreateSecretDialogProps {
  open: boolean
  onOpenChange: (open: boolean) => void
  projectId: number
  environments: Array<{ id: number; name: string }> | undefined
  environmentsError: boolean
  retryEnvironments: () => void
  composeServiceNames: string[]
  isComposeProject: boolean
  /** Called with the new secret's key and the environments it was scoped to. */
  onCreated: (key: string, environmentIds: number[]) => void
}

// Default-select environments whose name matches production or preview.
// Matches case-insensitively so "Production", "PROD", "Preview" all hit.
function defaultEnvironmentSelection(
  environments: Array<{ id: number; name: string }>
): number[] {
  return environments
    .filter((e) => {
      const n = e.name.toLowerCase()
      return n.includes('prod') || n.includes('preview')
    })
    .map((e) => e.id)
}

function CreateSecretDialog({
  open,
  onOpenChange,
  projectId,
  environments,
  environmentsError,
  retryEnvironments,
  composeServiceNames,
  isComposeProject,
  onCreated,
}: CreateSecretDialogProps) {
  const [key, setKey] = useState('')
  const [value, setValue] = useState('')
  // A null draft follows the defaults as the query resolves. An explicit
  // empty selection means every environment and must survive refetches.
  const [environmentIds, setEnvironmentIds] = useState<number[] | null>(null)
  const effectiveEnvironmentIds =
    environmentIds ?? defaultEnvironmentSelection(environments ?? [])
  const [includeInPreview, setIncludeInPreview] = useState(false)
  // Empty means every service, matching the API. Restricting is opt-in so an
  // untouched form never withholds a secret from the service that needs it.
  const [composeServices, setComposeServices] = useState<string[]>([])
  const [keyError, setKeyError] = useState<string | null>(null)
  const [valueError, setValueError] = useState<string | null>(null)

  const createMutation = useMutation({
    ...createProjectSecretMutation(),
    onSuccess: (_data, request) => {
      onCreated(request.body.key, request.body.environment_ids ?? [])
      setKey('')
      setValue('')
      setEnvironmentIds(null)
      setIncludeInPreview(false)
      setComposeServices([])
      setKeyError(null)
      setValueError(null)
      onOpenChange(false)
    },
    onError: (err: Error) => {
      toast.error(
        err instanceof Error ? err.message : 'Failed to create secret'
      )
    },
  })

  const validateAndSubmit = () => {
    let ok = true
    if (!KEY_PATTERN.test(key)) {
      setKeyError(
        'Must start with a letter or underscore and contain only A-Z, a-z, 0-9, _'
      )
      ok = false
    } else {
      setKeyError(null)
    }
    if (new TextEncoder().encode(value).length > MAX_SECRET_BYTES) {
      setValueError(`Value exceeds 1 MiB limit`)
      ok = false
    } else {
      setValueError(null)
    }
    if (!ok || !environments || environmentsError) return
    createMutation.mutate({
      path: { project_id: projectId },
      body: {
        key,
        value,
        environment_ids: effectiveEnvironmentIds,
        include_in_preview: includeInPreview,
        compose_services: composeServices,
      },
    })
  }

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="sm:max-w-lg">
        <DialogHeader>
          <DialogTitle>Create secret</DialogTitle>
          <DialogDescription>
            The value is encrypted at rest and cannot be retrieved after save.
            Save it in your password manager if you need a copy.
          </DialogDescription>
        </DialogHeader>
        <div className="space-y-4">
          <div>
            <Label htmlFor="secret-key">Key</Label>
            <Input
              id="secret-key"
              value={key}
              onChange={(e) => setKey(e.target.value)}
              placeholder="DB_PASSWORD"
              className="font-mono"
              autoFocus
            />
            {keyError ? (
              <p className="text-xs text-destructive mt-1">{keyError}</p>
            ) : (
              <p className="text-xs text-muted-foreground mt-1">
                Becomes the filename at /run/secrets/&lt;KEY&gt;
              </p>
            )}
          </div>
          <div>
            <Label htmlFor="secret-value">Value</Label>
            <Textarea
              id="secret-value"
              value={value}
              onChange={(e) => setValue(e.target.value)}
              placeholder="Plaintext value (max 1 MiB)"
              className="font-mono text-xs"
              rows={4}
            />
            {valueError && (
              <p className="text-xs text-destructive mt-1">{valueError}</p>
            )}
          </div>
          <div>
            <Label>Environments</Label>
            <div className="mt-2 space-y-2">
              {environmentsError ? (
                <div role="alert" className="text-sm text-destructive">
                  Could not load environments.{' '}
                  <Button
                    variant="outline"
                    size="sm"
                    onClick={retryEnvironments}
                  >
                    Retry
                  </Button>
                </div>
              ) : !environments ? (
                <Skeleton className="h-8 w-full" />
              ) : environments.length === 0 ? (
                <p className="text-xs text-muted-foreground">
                  No environments yet — secret will apply to all environments
                  once created.
                </p>
              ) : (
                environments.map((env) => (
                  <label
                    key={env.id}
                    className="flex items-center gap-2 text-sm cursor-pointer"
                  >
                    <Checkbox
                      checked={effectiveEnvironmentIds.includes(env.id)}
                      onCheckedChange={(checked) => {
                        setEnvironmentIds((prev) => {
                          const selected = prev ?? effectiveEnvironmentIds
                          return checked
                            ? [...selected, env.id]
                            : selected.filter((id) => id !== env.id)
                        })
                      }}
                    />
                    {env.name}
                  </label>
                ))
              )}
              {environments &&
                environments.length > 0 &&
                !environmentsError && (
                  <p className="text-xs text-muted-foreground">
                    Leave empty to apply to all environments.
                  </p>
                )}
            </div>
          </div>
          {isComposeProject && composeServiceNames.length === 0 && (
            <div>
              <Label>Compose services</Label>
              <p className="text-xs text-muted-foreground mt-2">
                This secret will be mounted in every service. To restrict it to
                specific containers — so a database or sidecar can&apos;t read
                an application&apos;s credentials — sync this service&apos;s
                compose services from Git settings, then edit the secret.
              </p>
            </div>
          )}
          {composeServiceNames.length > 0 && (
            <div>
              <Label>Compose services</Label>
              <div className="mt-2 space-y-2">
                {composeServiceNames.map((name) => (
                  <label
                    key={name}
                    className="flex items-center gap-2 text-sm cursor-pointer"
                  >
                    <Checkbox
                      checked={composeServices.includes(name)}
                      onCheckedChange={(checked) =>
                        setComposeServices((prev) =>
                          checked
                            ? [...prev, name]
                            : prev.filter((s) => s !== name)
                        )
                      }
                    />
                    <span className="font-mono text-xs">{name}</span>
                  </label>
                ))}
                <p className="text-xs text-muted-foreground">
                  Leave empty to mount this secret in every service. Selecting
                  services restricts it to those containers — the others get no
                  file at all, so a database or sidecar can&apos;t read an
                  application&apos;s credentials.
                </p>
              </div>
            </div>
          )}
          <label className="flex items-center gap-2 text-sm cursor-pointer">
            <Checkbox
              checked={includeInPreview}
              onCheckedChange={(checked) => setIncludeInPreview(!!checked)}
            />
            Include in preview environments
          </label>
        </div>
        <DialogFooter>
          <Button variant="outline" onClick={() => onOpenChange(false)}>
            Cancel
          </Button>
          <Button
            onClick={validateAndSubmit}
            disabled={
              !key ||
              !value ||
              !environments ||
              environmentsError ||
              createMutation.isPending
            }
          >
            {createMutation.isPending ? 'Saving…' : 'Create secret'}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
