// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { PageHeader } from '@/components/layout/PageContainer'
import {
  deleteAlertRuleMutation,
  getErrorSourceControlOptions,
  listAlertRulesOptions,
  updateAlertRuleMutation,
  getProjectsOptions,
} from '@/api/client/@tanstack/react-query.gen'
import { AlertRuleResponse } from '@/api/client/types.gen'
import { Button } from '@/components/ui/button'
import { CreateActionButton } from '@/components/ui/create-action-button'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import { EmptyState } from '@/components/ui/empty-state'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Switch } from '@/components/ui/switch'
import { Badge } from '@/components/ui/badge'
import { ConfirmDeleteDialog } from '@/components/ui/confirm-delete-dialog'
import { Skeleton } from '@/components/ui/skeleton'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import {
  AlertTriangle,
  EllipsisVertical,
  Plus,
  ShieldAlert,
} from 'lucide-react'
import { useMemo, useState } from 'react'
import { Link, useNavigate } from 'react-router'
import { toast } from 'sonner'
import { ruleFilterBadges } from '@/components/error-tracking/alert-rule-actions'

const TRIGGER_TYPES = [
  { value: 'new_issue', label: 'New issue' },
  { value: 'regression', label: 'Regression' },
  { value: 'frequency', label: 'Frequency' },
  { value: 'new_user', label: 'New user affected' },
  { value: 'user_count', label: 'User count' },
  { value: 'status_change', label: 'Status change' },
] as const

function triggerTypeLabel(type: string): string {
  return TRIGGER_TYPES.find((t) => t.value === type)?.label ?? type
}

function priorityVariant(
  priority: string
): 'default' | 'secondary' | 'destructive' | 'outline' {
  switch (priority) {
    case 'Critical':
      return 'destructive'
    case 'High':
      return 'default'
    case 'Normal':
      return 'secondary'
    default:
      return 'outline'
  }
}

function renderTriggerConfig(rule: AlertRuleResponse) {
  const config = (rule.trigger_config ?? {}) as Record<string, unknown>
  switch (rule.trigger_type) {
    case 'frequency':
      return (
        <p>
          Threshold: {String(config.count ?? '—')} events /{' '}
          {String(config.window_minutes ?? '—')} min
        </p>
      )
    case 'user_count':
      return <p>User threshold: {String(config.threshold ?? '—')}</p>
    default:
      return null
  }
}

interface AlertRulesManagementProps {
  projectId?: number
}

export function AlertRulesManagement({
  projectId: fixedProjectId,
}: AlertRulesManagementProps = {}) {
  const queryClient = useQueryClient()
  const navigate = useNavigate()
  const [selectedProjectId, setSelectedProjectId] = useState<number | null>(
    null
  )

  const { data: projects, isLoading: projectsLoading } = useQuery({
    ...getProjectsOptions(),
    enabled: !fixedProjectId,
  })

  const projectList = projects?.projects
  const projectId =
    fixedProjectId ?? selectedProjectId ?? projectList?.[0]?.id ?? null
  const selectedProject = projectList?.find(
    (project) => project.id === projectId
  )
  // Rules are per project, so outside a project the picker is always shown,
  // even with a single project, to make that scope explicit.
  const showProjectSelector = !fixedProjectId && (projectList?.length ?? 0) > 0

  const navigateToRule = (suffix: 'new' | `${number}/edit`) => {
    if (fixedProjectId) {
      navigate(suffix)
      return
    }

    if (!selectedProject) return
    navigate(`/projects/${selectedProject.slug}/errors/alert-rules/${suffix}`)
  }

  const { data: rules, isLoading: rulesLoading } = useQuery({
    ...listAlertRulesOptions({
      path: { project_id: projectId! },
    }),
    enabled: !!projectId,
  })

  // Only read when a rule opens issues, to flag the ones that cannot.
  const opensIssues = rules?.some((rule) => rule.open_issue) ?? false
  const sourceControl = useQuery({
    ...getErrorSourceControlOptions({ path: { project_id: projectId! } }),
    enabled: !!projectId && opensIssues,
    staleTime: 60_000,
  })
  const repositoryMissing =
    sourceControl.data !== undefined && !sourceControl.data.configured
      ? (sourceControl.data.reason ?? 'No repository is connected')
      : null

  const updateMutation = useMutation({
    ...updateAlertRuleMutation(),
    meta: { errorTitle: 'Failed to update alert rule' },
    onSuccess: () => {
      queryClient.invalidateQueries({
        predicate: (query) =>
          (query.queryKey[0] as Record<string, unknown>)?._id ===
          'listAlertRules',
      })
    },
  })

  const deleteMutation = useMutation({
    ...deleteAlertRuleMutation(),
    meta: { errorTitle: 'Failed to delete alert rule' },
    onSuccess: () => {
      toast.success('Alert rule deleted')
      queryClient.invalidateQueries({
        predicate: (query) =>
          (query.queryKey[0] as Record<string, unknown>)?._id ===
          'listAlertRules',
      })
    },
  })

  const [ruleToDelete, setRuleToDelete] = useState<AlertRuleResponse | null>(
    null
  )

  // `mutate`, not `mutateAsync`: a failed delete is reported by the mutation's
  // error handler and must not also surface as an unhandled rejection.
  const handleConfirmDelete = () => {
    if (!projectId || !ruleToDelete) return
    deleteMutation.mutate({
      path: { project_id: projectId, rule_id: ruleToDelete.id },
    })
    setRuleToDelete(null)
  }

  const handleToggleEnabled = (rule: AlertRuleResponse) => {
    if (!projectId) return
    updateMutation.mutate({
      path: { project_id: projectId, rule_id: rule.id },
      body: { enabled: !rule.enabled },
    })
  }

  const hasRules = useMemo(() => rules && rules.length > 0, [rules])

  if (!fixedProjectId && projectsLoading) {
    return <RulesSkeleton />
  }

  if (!fixedProjectId && !projectList?.length) {
    return (
      <EmptyState
        icon={ShieldAlert}
        title="No services found"
        description="Error alert rules belong to a service. Create one to configure them."
        action={
          <Button asChild>
            <Link to="/projects/new">
              <Plus className="h-4 w-4 mr-2" />
              Create service
            </Link>
          </Button>
        }
      />
    )
  }

  return (
    <div className="space-y-4">
      {fixedProjectId ? (
        <PageHeader
          title="Error alerts"
          description="Get notified when this service's errors match a rule: a new issue, a regression, a spike."
          actions={
            <CreateActionButton
              onClick={() => navigateToRule('new')}
              label="Add rule"
            />
          }
        />
      ) : (
        <div className="flex flex-col gap-4 sm:flex-row sm:items-center sm:justify-between">
          <div>
            <h3 className="text-lg font-medium">Error alert rules</h3>
            <p className="text-sm text-muted-foreground">
              Configure rules that trigger notifications when errors match
              certain conditions. Rules apply to one project
              {selectedProject && !fixedProjectId ? (
                <>
                  ; showing{' '}
                  <span className="font-medium text-foreground">
                    {selectedProject.name}
                  </span>
                </>
              ) : null}
              .
            </p>
          </div>
          <div className="flex flex-col gap-2 sm:flex-row sm:items-center">
            {showProjectSelector && (
              <Select
                value={String(projectId)}
                onValueChange={(v) => setSelectedProjectId(Number(v))}
              >
                <SelectTrigger
                  className="w-full sm:w-[200px]"
                  aria-label="Service"
                >
                  <SelectValue placeholder="Select service" />
                </SelectTrigger>
                <SelectContent>
                  {projectList!.map((p) => (
                    <SelectItem key={p.id} value={String(p.id)}>
                      {p.name}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            )}
            <CreateActionButton
              onClick={() => navigateToRule('new')}
              disabled={!projectId}
              label="Add rule"
            />
          </div>
        </div>
      )}

      {rulesLoading ? (
        <RulesGridSkeleton />
      ) : !hasRules ? (
        <EmptyState
          icon={AlertTriangle}
          title="No alert rules configured"
          description="Create your first error alert rule to get notified when errors match specific conditions."
          action={
            <Button onClick={() => navigateToRule('new')}>
              <Plus className="h-4 w-4 mr-2" />
              Add rule
            </Button>
          }
        />
      ) : (
        <div className="grid gap-4 md:grid-cols-2 lg:grid-cols-3">
          {rules?.map((rule) => (
            <Card
              key={rule.id}
              className="cursor-pointer hover:border-primary/50 transition-colors"
              onClick={() => navigateToRule(`${rule.id}/edit`)}
            >
              <CardHeader className="flex flex-row items-center justify-between space-y-0 pb-2">
                <div className="space-y-1 min-w-0 flex-1">
                  <CardTitle className="text-base font-medium leading-none truncate">
                    {rule.name}
                  </CardTitle>
                  <p className="text-xs text-muted-foreground">
                    {triggerTypeLabel(rule.trigger_type)}
                  </p>
                </div>
                <div
                  className="flex items-center gap-1 shrink-0"
                  onClick={(e) => e.stopPropagation()}
                >
                  <Switch
                    checked={rule.enabled}
                    onCheckedChange={() => handleToggleEnabled(rule)}
                    disabled={updateMutation.isPending}
                    aria-label={`${rule.enabled ? 'Disable' : 'Enable'} ${rule.name}`}
                  />
                  <DropdownMenu>
                    <DropdownMenuTrigger asChild>
                      <Button
                        variant="ghost"
                        size="icon"
                        className="h-8 w-8"
                        aria-label={`Actions for ${rule.name}`}
                      >
                        <EllipsisVertical className="h-4 w-4" />
                      </Button>
                    </DropdownMenuTrigger>
                    <DropdownMenuContent align="end">
                      <DropdownMenuItem
                        onClick={() => navigateToRule(`${rule.id}/edit`)}
                      >
                        Edit
                      </DropdownMenuItem>
                      <DropdownMenuSeparator />
                      <DropdownMenuItem
                        className="text-destructive"
                        onClick={() => setRuleToDelete(rule)}
                      >
                        Delete
                      </DropdownMenuItem>
                    </DropdownMenuContent>
                  </DropdownMenu>
                </div>
              </CardHeader>
              <CardContent className="space-y-3">
                <div className="flex items-center gap-2 flex-wrap">
                  <Badge variant={priorityVariant(rule.notification_priority)}>
                    {rule.notification_priority}
                  </Badge>
                  <Badge variant="outline">
                    {triggerTypeLabel(rule.trigger_type)}
                  </Badge>
                  {rule.error_level_filter && (
                    <Badge variant="secondary">{rule.error_level_filter}</Badge>
                  )}
                  {ruleFilterBadges(rule).map((label) => (
                    <Badge key={label} variant="secondary">
                      {label}
                    </Badge>
                  ))}
                  {rule.open_issue && (
                    <Badge
                      variant="outline"
                      className="gap-1"
                      title={
                        repositoryMissing
                          ? `Cannot open issues: ${repositoryMissing}`
                          : undefined
                      }
                    >
                      {repositoryMissing && (
                        <AlertTriangle
                          className="h-3 w-3 text-amber-600"
                          aria-label="Cannot open issues"
                        />
                      )}
                      Opens issue
                    </Badge>
                  )}
                </div>
                <div className="space-y-1 text-xs text-muted-foreground">
                  <p>Cooldown: {rule.cooldown_minutes} min</p>
                  {renderTriggerConfig(rule)}
                </div>
              </CardContent>
            </Card>
          ))}
        </div>
      )}
      <ConfirmDeleteDialog
        open={ruleToDelete !== null}
        onOpenChange={(open) => {
          if (!open) setRuleToDelete(null)
        }}
        resourceType="alert rule"
        resourceName={ruleToDelete?.name ?? ''}
        consequences="It will stop sending notifications immediately."
        onConfirm={handleConfirmDelete}
      />
    </div>
  )
}

function RulesGridSkeleton() {
  return (
    <div className="grid gap-4 md:grid-cols-2 lg:grid-cols-3">
      {[0, 1, 2].map((i) => (
        <Skeleton key={i} className="h-32 w-full" />
      ))}
    </div>
  )
}

function RulesSkeleton() {
  return (
    <div className="space-y-4">
      <div className="flex flex-col gap-4 sm:flex-row sm:items-center sm:justify-between">
        <div className="space-y-2">
          <Skeleton className="h-6 w-40" />
          <Skeleton className="h-4 w-72" />
        </div>
        <Skeleton className="h-9 w-[200px]" />
      </div>
      <RulesGridSkeleton />
    </div>
  )
}
