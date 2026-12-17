import { SettingsSection } from '@/components/ui/settings-section'
import {
  DEFAULT_STOP_TIMEOUT_SECONDS,
  MAX_STOP_TIMEOUT_SECONDS,
  MIN_STOP_TIMEOUT_SECONDS,
  stopTimeoutProblem,
  stopTimeoutSeconds,
} from '@/lib/deployment-stop-timeout'
// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  EnvironmentResponse,
  ProjectResponse,
  type LoadBalancingConfig,
} from '@/api/client'
import {
  updateEnvironmentSettingsMutation,
  adminListNodesOptions,
} from '@/api/client/@tanstack/react-query.gen'
import type { NodeInfoResponse } from '@/api/client/types.gen'
import { BranchSelector } from '@/components/deployments/BranchSelector'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Checkbox } from '@/components/ui/checkbox'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { Switch } from '@/components/ui/switch'
import { Textarea } from '@/components/ui/textarea'
import {
  targetLabelsToPayload,
  targetNodesToPayload,
} from '@/lib/environment-placement'
import { ComposePlacementPanel } from './ComposePlacementPanel'
import { FeatureSwitchControl } from '../FeatureSwitchControl'
import {
  latestStored,
  needsRateLimitChoice,
  rebaseSecurityDraft,
  securityToForm,
  securityToPayload,
  type SecurityFormValues,
} from '@/lib/security-features'
import { projectHasGitRepo } from '@/lib/project-git'
import {
  environmentShieldModeToPayload,
  environmentShieldModeToSelect,
  exemptPathsToText,
  parseExemptPathsText,
  SHIELD_MODES,
  shieldModeDescription,
  shieldModeLabel,
  validateExemptPaths,
  type EnvironmentShieldModeSelect,
} from '@/lib/shield'
import { nodeSchedulingRole, targetNodesHint } from '@/lib/node-role'
import { NodeRoleBadge } from '@/components/nodes/NodeRoleBadge'
import {
  BUILD_LOCATION_LABELS,
  buildLocationToPayload,
  buildLocationToSelect,
  type BuildLocationSelect,
} from '@/lib/build-location'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { useMutation, useQuery } from '@tanstack/react-query'
import {
  AlertTriangle,
  Clock,
  Cpu,
  Gauge,
  GitBranch,
  Hammer,
  KeyRound,
  Loader2,
  Moon,
  Network,
  Plus,
  Shield,
  X,
} from 'lucide-react'
import { useEffect, useRef, useState } from 'react'
import { useForm, type UseFormReturn } from 'react-hook-form'
import { zodResolver } from '@hookform/resolvers/zod'
import { z } from 'zod'
import { Link } from 'react-router'
import { toast } from 'sonner'

interface EnvironmentConfigurationCardProps {
  project: ProjectResponse
  environment: EnvironmentResponse
  onUpdate: () => void
}

/** Select value for the tri-state environment HTTP→HTTPS redirect override. */
type ForceHttpsSelect = 'inherit' | 'always' | 'never'

/**
 * Map the environment's nullable `force_https` to the select value.
 * `null`/`undefined` → "inherit", which is NOT the same as "never": the proxy
 * default still redirects any host that has an active TLS certificate.
 */
function forceHttpsToSelect(
  value: boolean | null | undefined
): ForceHttpsSelect {
  if (value === true) return 'always'
  if (value === false) return 'never'
  return 'inherit'
}

/**
 * Map the select value back to the API payload. "inherit" sends `null` to clear
 * the override; "always"/"never" send the explicit boolean.
 */
function forceHttpsToPayload(value: ForceHttpsSelect): boolean | null {
  if (value === 'always') return true
  if (value === 'never') return false
  return null
}

const healthNumberDraft = (max: number) =>
  z
    .string()
    .refine(
      (value) =>
        value.trim() !== '' &&
        Number.isInteger(Number(value)) &&
        Number(value) >= 1 &&
        Number(value) <= max,
      `Enter a whole number from 1 to ${max}`
    )
const probePathDraft = z
  .string()
  .refine(
    (path) =>
      path === '' ||
      (path.startsWith('/') &&
        !path.startsWith('//') &&
        !path.includes('\\') &&
        !path.includes('#') &&
        new TextEncoder().encode(path).length <= 2048 &&
        !Array.from(path).some(
          (char) =>
            char.charCodeAt(0) < 32 ||
            (char.charCodeAt(0) >= 127 && char.charCodeAt(0) <= 159)
        )),
    'Use a path starting with /, without fragments or backslashes (maximum 2048 bytes)'
  )
const healthDraftSchema = z.object({
  path: probePathDraft,
  maxInFlightPerReplica: z.union([
    z.literal(''),
    healthNumberDraft(4294967295),
  ]),
  intervalSeconds: healthNumberDraft(3600),
  timeoutSeconds: healthNumberDraft(60),
  unhealthyThreshold: healthNumberDraft(100),
  healthyThreshold: healthNumberDraft(100),
})
type HealthDrafts = z.infer<typeof healthDraftSchema>

function healthDraftValues(policy?: LoadBalancingConfig | null): HealthDrafts {
  const health = policy?.healthCheck
  return {
    path: health?.path ?? '',
    maxInFlightPerReplica: policy?.maxInFlightPerReplica?.toString() ?? '',
    intervalSeconds: String(health?.intervalSeconds ?? 2),
    timeoutSeconds: String(health?.timeoutSeconds ?? 2),
    unhealthyThreshold: String(health?.unhealthyThreshold ?? 3),
    healthyThreshold: String(health?.healthyThreshold ?? 2),
  }
}

export function EnvironmentConfigurationCard({
  project,
  environment,
  onUpdate,
}: EnvironmentConfigurationCardProps) {
  const healthForm = useForm<HealthDrafts>({
    resolver: zodResolver(healthDraftSchema),
    mode: 'onChange',
    defaultValues: healthDraftValues(
      environment.deployment_config?.loadBalancing
    ),
  })
  const nodesQuery = useQuery({
    ...adminListNodesOptions(),
  })
  const activeNodes: NodeInfoResponse[] =
    nodesQuery.data?.nodes?.filter((n) => n.status === 'active') ?? []

  // CPU is stored as microcores in the API/DB (1_000_000 = 1 core).
  // Convert to cores for display so users can type "1", "0.5", "2".
  const microToCores = (u?: number | null): string =>
    u != null ? (u / 1_000_000).toString() : ''

  const [formData, setFormData] = useState({
    loadBalancing: (environment.deployment_config?.loadBalancing ??
      null) as LoadBalancingConfig | null,
    preferredNodeIds:
      environment.deployment_config?.loadBalancing?.preferredNodeIds?.join(
        ', '
      ) ?? '',
    branch: environment.branch ?? '',
    cpu_request: microToCores(environment.deployment_config?.cpuRequest),
    cpu_limit: microToCores(environment.deployment_config?.cpuLimit),
    memory_request:
      environment.deployment_config?.memoryRequest?.toString() ?? '',
    memory_limit: environment.deployment_config?.memoryLimit?.toString() ?? '',
    replicas: environment.deployment_config?.replicas?.toString() ?? '1',
    // Shield mode: 'inherit' (null → the project's mode) or a mode of its
    // own. The API still writes the legacy attack_mode column to match.
    shield_mode: environmentShieldModeToSelect(environment.shield_mode),
    shield_exempt_paths: exemptPathsToText(environment.shield_exempt_paths),
    force_https: forceHttpsToSelect(environment.force_https),
    protected: environment.protected ?? false,
    anti_affinity: environment.deployment_config?.antiAffinity ?? true,
    build_location: buildLocationToSelect(
      environment.deployment_config?.buildLocation
    ),
    target_nodes: (environment.deployment_config?.targetNodes ??
      []) as number[],
    target_labels: (environment.deployment_config?.targetLabels ??
      {}) as Record<string, string>,
    automatic_deploy: environment.deployment_config?.automaticDeploy ?? true,
    on_demand: environment.deployment_config?.onDemand ?? false,
    idle_timeout_seconds:
      environment.deployment_config?.idleTimeoutSeconds?.toString() ?? '300',
    wake_timeout_seconds:
      environment.deployment_config?.wakeTimeoutSeconds?.toString() ?? '30',
    request_timeout_seconds:
      environment.deployment_config?.requestTimeoutSeconds?.toString() ?? '',
    stop_timeout_seconds:
      environment.deployment_config?.stopTimeoutSeconds?.toString() ?? '',
    sse_idle_timeout_seconds:
      environment.deployment_config?.sseIdleTimeoutSeconds?.toString() ?? '',
    websocket_idle_timeout_seconds:
      environment.deployment_config?.websocketIdleTimeoutSeconds?.toString() ??
      '',
    max_concurrent_connections:
      environment.deployment_config?.maxConcurrentConnections?.toString() ?? '',
    password_enabled:
      environment.deployment_config?.security?.passwordProtection?.enabled ??
      false,
    password: '',
    // What the form changed, or null while it changed neither feature.
    security: null as SecurityFormValues | null,
    // What `security` was made from. A feature it still holds as it was
    // there follows what is stored now, so a change of the service's
    // settings meanwhile is neither taken for an edit made here nor missed.
    securityBaseline: null as SecurityFormValues | null,
  })

  // What the server holds, which a save builds on: the last save's answer
  // until a newer environment arrives, so a second save made before that is
  // compared with the first one and not with what came before it.
  const [saved, setSaved] = useState<{
    over: EnvironmentResponse
    updated: EnvironmentResponse
  }>()
  const storedSecurity = latestStored(environment, saved).deployment_config
    ?.security
  const storedSecurityForm = securityToForm(
    storedSecurity,
    project.deployment_config?.security
  )
  const draftSecurity = (draft: typeof formData) =>
    draft.security
      ? rebaseSecurityDraft(
          draft.security,
          draft.securityBaseline ?? storedSecurityForm,
          storedSecurityForm
        )
      : storedSecurityForm
  const security = draftSecurity(formData)
  const setHeaders = (change: Partial<SecurityFormValues['headers']>) =>
    setFormData((prev) => {
      const current = draftSecurity(prev)
      return {
        ...prev,
        security: { ...current, headers: { ...current.headers, ...change } },
        securityBaseline: storedSecurityForm,
      }
    })
  const setRateLimiting = (
    change: Partial<SecurityFormValues['rateLimiting']>
  ) =>
    setFormData((prev) => {
      const current = draftSecurity(prev)
      return {
        ...prev,
        security: {
          ...current,
          rateLimiting: { ...current.rateLimiting, ...change },
        },
        securityBaseline: storedSecurityForm,
      }
    })

  const routingDirty = useRef({ policy: false, nodes: false })
  const routingRevision = useRef({ policy: 0, nodes: 0 })
  const environmentId = useRef(environment.id)
  const { loadBalancing, preferredNodeIds } = formData
  const setLoadBalancing = (value: LoadBalancingConfig | null) => {
    routingRevision.current.policy += 1
    routingDirty.current.policy = true
    setFormData((previous) => ({ ...previous, loadBalancing: value }))
  }
  const setPreferredNodeIds = (value: string) => {
    routingRevision.current.nodes += 1
    routingDirty.current.nodes = true
    setFormData((previous) => ({ ...previous, preferredNodeIds: value }))
  }

  // Label editing state
  const [newLabelKey, setNewLabelKey] = useState('')
  const [newLabelValue, setNewLabelValue] = useState('')

  // Sync form data when environment changes
  useEffect(() => {
    const changedIdentity = environmentId.current !== environment.id
    if (changedIdentity) {
      environmentId.current = environment.id
      routingDirty.current = { policy: false, nodes: false }
    }
    healthForm.reset(
      healthDraftValues(environment.deployment_config?.loadBalancing),
      {
        keepDirtyValues: !changedIdentity,
      }
    )
    const dirty = { ...routingDirty.current }

    setFormData((previous) => ({
      loadBalancing: dirty.policy
        ? previous.loadBalancing
        : ((environment.deployment_config?.loadBalancing ??
            null) as LoadBalancingConfig | null),
      preferredNodeIds: dirty.nodes
        ? previous.preferredNodeIds
        : (environment.deployment_config?.loadBalancing?.preferredNodeIds?.join(
            ', '
          ) ?? ''),
      branch: environment.branch ?? '',
      cpu_request: microToCores(environment.deployment_config?.cpuRequest),
      cpu_limit: microToCores(environment.deployment_config?.cpuLimit),
      memory_request:
        environment.deployment_config?.memoryRequest?.toString() ?? '',
      memory_limit:
        environment.deployment_config?.memoryLimit?.toString() ?? '',
      replicas: environment.deployment_config?.replicas?.toString() ?? '1',
      shield_mode: environmentShieldModeToSelect(environment.shield_mode),
      shield_exempt_paths: exemptPathsToText(environment.shield_exempt_paths),
      force_https: forceHttpsToSelect(environment.force_https),
      protected: environment.protected ?? false,
      anti_affinity: environment.deployment_config?.antiAffinity ?? true,
      build_location: buildLocationToSelect(
        environment.deployment_config?.buildLocation
      ),
      target_nodes: (environment.deployment_config?.targetNodes ??
        []) as number[],
      target_labels: (environment.deployment_config?.targetLabels ??
        {}) as Record<string, string>,
      automatic_deploy: environment.deployment_config?.automaticDeploy ?? true,
      on_demand: environment.deployment_config?.onDemand ?? false,
      idle_timeout_seconds:
        environment.deployment_config?.idleTimeoutSeconds?.toString() ?? '300',
      wake_timeout_seconds:
        environment.deployment_config?.wakeTimeoutSeconds?.toString() ?? '30',
      request_timeout_seconds:
        environment.deployment_config?.requestTimeoutSeconds?.toString() ?? '',
      stop_timeout_seconds:
        environment.deployment_config?.stopTimeoutSeconds?.toString() ?? '',
      sse_idle_timeout_seconds:
        environment.deployment_config?.sseIdleTimeoutSeconds?.toString() ?? '',
      websocket_idle_timeout_seconds:
        environment.deployment_config?.websocketIdleTimeoutSeconds?.toString() ??
        '',
      max_concurrent_connections:
        environment.deployment_config?.maxConcurrentConnections?.toString() ??
        '',
      password_enabled:
        environment.deployment_config?.security?.passwordProtection?.enabled ??
        false,
      password: '',
      security: null,
      securityBaseline: null,
    }))
  }, [environment, healthForm])

  const updateEnvironmentSettings = useMutation({
    ...updateEnvironmentSettingsMutation(),
    meta: {
      errorTitle: 'Failed to update environment configuration',
    },
    onMutate: () => ({
      environmentId: environmentId.current,
      revision: { ...routingRevision.current },
      healthDrafts: healthForm.getValues(),
      security: formData.security,
    }),
    onSuccess: (updated, _variables, submitted) => {
      if (submitted?.environmentId === environmentId.current) {
        for (const field of ['policy', 'nodes'] as const) {
          if (routingRevision.current[field] === submitted.revision[field]) {
            routingDirty.current[field] = false
          }
        }
        const current = healthForm.getValues()
        for (const field of Object.keys(current) as Array<keyof HealthDrafts>) {
          // The successful write is the new baseline, even if a pending edit
          // returned to the previous default (which RHF considered clean).
          healthForm.resetField(field, {
            defaultValue: submitted.healthDrafts[field],
          })
          if (current[field] !== submitted.healthDrafts[field]) {
            healthForm.setValue(field, current[field], { shouldDirty: true })
          }
        }
        setSaved({ over: environment, updated })
        // Saved, so no longer a change, unless it was edited again meanwhile:
        // then that edit is compared with what was just saved.
        setFormData((previous) =>
          previous.security === submitted.security
            ? { ...previous, security: null, securityBaseline: null }
            : {
                ...previous,
                securityBaseline: securityToForm(
                  updated.deployment_config?.security,
                  project.deployment_config?.security
                ),
              }
        )
      }
      toast.success('Environment configuration updated successfully')
      if (updated.placement_warning) {
        toast.warning(updated.placement_warning)
      }
      onUpdate()
    },
  })

  const [exemptPathsError, setExemptPathsError] = useState<string | null>(null)
  const [stopTimeoutError, setStopTimeoutError] = useState<string | null>(null)

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault()

    let routing = loadBalancing
    if (routing) {
      if (!(await healthForm.trigger())) return
      const drafts = healthForm.getValues()
      routing = {
        ...routing,
        maxInFlightPerReplica:
          drafts.maxInFlightPerReplica === ''
            ? null
            : Number(drafts.maxInFlightPerReplica),
        healthCheck: {
          ...defaultLoadBalancing.healthCheck!,
          ...routing.healthCheck,
          path: drafts.path || null,
          intervalSeconds: Number(drafts.intervalSeconds),
          timeoutSeconds: Number(drafts.timeoutSeconds),
          unhealthyThreshold: Number(drafts.unhealthyThreshold),
          healthyThreshold: Number(drafts.healthyThreshold),
        },
      }
    }
    if (routing?.strategy === 'preferred_nodes') {
      const ids = preferredNodeIds
        .split(',')
        .map((s) => s.trim())
        .filter(Boolean)
        .map(Number)
      if (
        ids.length > 100 ||
        new Set(ids).size !== ids.length ||
        !ids.every((n) => Number.isInteger(n) && n >= 0 && n <= 2147483647)
      ) {
        toast.error(
          'Enter up to 100 distinct nonnegative node IDs separated by commas'
        )
        return
      }
      routing = { ...routing, preferredNodeIds: ids }
    }

    const exemptPaths = parseExemptPathsText(formData.shield_exempt_paths)
    const exemptProblem = validateExemptPaths(exemptPaths)
    setExemptPathsError(exemptProblem)
    if (exemptProblem) return
    const stopTimeoutError = stopTimeoutProblem(formData.stop_timeout_seconds)
    setStopTimeoutError(stopTimeoutError)
    if (stopTimeoutError) {
      toast.error('Check the stop timeout', { description: stopTimeoutError })
      return
    }

    if (needsRateLimitChoice(security)) {
      toast.error('Choose Inherit, Off or On for rate limiting', {
        description:
          'Security headers can only go back to inheriting once rate limiting has a setting of its own.',
      })
      return
    }

    updateEnvironmentSettings.mutateAsync({
      path: {
        project_id: project.id,
        env_id: environment.id,
      },
      body: {
        branch: formData.branch.trim() !== '' ? formData.branch : null,
        cpu_request: formData.cpu_request
          ? Math.round(parseFloat(formData.cpu_request) * 1_000_000)
          : null,
        cpu_limit: formData.cpu_limit
          ? Math.round(parseFloat(formData.cpu_limit) * 1_000_000)
          : null,
        memory_request: formData.memory_request
          ? parseInt(formData.memory_request)
          : null,
        memory_limit: formData.memory_limit
          ? parseInt(formData.memory_limit)
          : null,
        load_balancing: routing,
        replicas: formData.replicas ? parseInt(formData.replicas) : null,
        // Exposed port is managed by EnvironmentPortOverrideCard under
        // Build & Deploy → Deploy, not this form — omit it so submitting
        // the rest of this form never clobbers that override.
        protected: formData.protected,
        automatic_deploy: formData.automatic_deploy,
        // null clears the override so the environment follows the project.
        shield_mode: environmentShieldModeToPayload(formData.shield_mode),
        shield_exempt_paths: exemptPaths,
        // Tri-state: null clears the override (inherit the proxy's
        // certificate-driven default), true/false force it.
        force_https: forceHttpsToPayload(formData.force_https),
        anti_affinity: formData.anti_affinity,
        // Tri-state: null clears the override (follow the project).
        build_location: buildLocationToPayload(formData.build_location),
        target_nodes: targetNodesToPayload(formData.target_nodes),
        target_labels: targetLabelsToPayload(formData.target_labels),
        on_demand: formData.on_demand,
        idle_timeout_seconds: formData.idle_timeout_seconds
          ? parseInt(formData.idle_timeout_seconds)
          : null,
        wake_timeout_seconds: formData.wake_timeout_seconds
          ? parseInt(formData.wake_timeout_seconds)
          : null,
        // Empty string clears the override (inherit the project/global
        // default, which itself defaults to "no timeout"). "0" is a valid,
        // distinct override meaning "explicitly no timeout for this
        // environment." Any nonzero value is clamped server-side to the
        // operator's global hard ceiling regardless of what's set here.
        request_timeout_seconds: formData.request_timeout_seconds
          ? parseInt(formData.request_timeout_seconds)
          : null,
        sse_idle_timeout_seconds: formData.sse_idle_timeout_seconds
          ? parseInt(formData.sse_idle_timeout_seconds)
          : null,
        websocket_idle_timeout_seconds: formData.websocket_idle_timeout_seconds
          ? parseInt(formData.websocket_idle_timeout_seconds)
          : null,
        // Same semantics as the timeout overrides above: empty string clears
        // the override (inherit service/global default, itself unlimited by
        // default), "0" is a valid, distinct override meaning "explicitly
        // unlimited for this environment."
        // Blank sends null, which clears the override so the environment
        // follows the project (or the 10-second default).
        stop_timeout_seconds: stopTimeoutSeconds(formData.stop_timeout_seconds),
        max_concurrent_connections: formData.max_concurrent_connections
          ? parseInt(formData.max_concurrent_connections)
          : null,
        // Left out unless the form changed it, so saving anything else leaves
        // both features as they are. The password has its own field below; the
        // server keeps the stored one when it is absent here.
        security: securityToPayload(
          storedSecurity
            ? { ...storedSecurity, passwordProtection: undefined }
            : undefined,
          storedSecurityForm,
          security,
          'environment'
        ),
        password: formData.password_enabled
          ? formData.password || null
          : formData.password_enabled === false &&
              environment.deployment_config?.security?.passwordProtection
                ?.enabled
            ? ''
            : null,
      },
    })
  }

  const hasGitRepo = projectHasGitRepo(project)
  const isComposeProject = project.preset === 'docker-compose'
  const composePlacementPanel = (
    <ComposePlacementPanel
      projectId={project.id}
      environmentId={environment.id}
      nodes={activeNodes}
      nodesLoaded={nodesQuery.isSuccess}
      nodesError={nodesQuery.error}
      onRetryNodes={() => void nodesQuery.refetch()}
    />
  )

  return (
    <form onSubmit={handleSubmit}>
      <div className="space-y-3">
        {/* Git Configuration Section — only for projects that deploy from
                Git. A static-files, uploaded-source or Docker-image service has
                no branch to deploy from and no repository to push to, so both
                controls here are inapplicable rather than unconfigured. */}
        {hasGitRepo && (
          <SettingsSection
            id="setting-environment-git"
            title="Git & deployments"
            icon={GitBranch}
          >
            <div>
              <Label>Branch name</Label>
              <div className="mt-2">
                <BranchSelector
                  repoOwner={project.repo_owner || ''}
                  repoName={project.repo_name || ''}
                  connectionId={project.git_provider_connection_id || 0}
                  defaultBranch={project.main_branch}
                  value={formData.branch}
                  onChange={(branch) =>
                    setFormData((prev) => ({ ...prev, branch }))
                  }
                />
              </div>
              <p className="text-xs text-muted-foreground mt-2">
                Deployments will be triggered from this branch
              </p>
            </div>

            {/* Deploy on push toggle */}
            <div className="flex items-start sm:items-center gap-3 p-3 border rounded-lg mt-4">
              <div className="flex-1 min-w-0">
                <Label
                  htmlFor="env-automatic-deploy"
                  className="text-sm font-medium"
                >
                  Deploy on push
                </Label>
                <p className="text-xs text-muted-foreground">
                  Automatically deploy when a commit is pushed to this branch.
                  Disable to deploy on demand only.
                </p>
              </div>
              <Switch
                id="env-automatic-deploy"
                checked={formData.automatic_deploy}
                onCheckedChange={(checked) =>
                  setFormData((prev) => ({
                    ...prev,
                    automatic_deploy: checked,
                  }))
                }
              />
            </div>
          </SettingsSection>
        )}

        {/* CPU Resources */}
        <SettingsSection
          id="setting-environment-resources"
          title="Compute resources"
          icon={Cpu}
        >
          <div className="grid grid-cols-1 md:grid-cols-2 gap-6">
            <div className="space-y-4">
              <h3 className="text-sm font-medium">CPU resources</h3>
              <div className="space-y-4">
                <div>
                  <Label>CPU Request (cores)</Label>
                  <Input
                    type="number"
                    step="any"
                    min="0.01"
                    value={formData.cpu_request}
                    onChange={(e) =>
                      setFormData((prev) => ({
                        ...prev,
                        cpu_request: e.target.value,
                      }))
                    }
                    placeholder="e.g., 0.1"
                  />
                  <p className="text-xs text-muted-foreground mt-1">
                    Minimum CPU cores (e.g., 0.25, 0.5, 1, 2)
                  </p>
                </div>
                <div>
                  <div className="flex items-center justify-between">
                    <Label>CPU Limit (cores)</Label>
                    <Button
                      type="button"
                      variant="ghost"
                      size="sm"
                      className="h-auto px-1 py-0 text-xs text-muted-foreground"
                      disabled={formData.cpu_limit === ''}
                      onClick={() =>
                        setFormData((prev) => ({ ...prev, cpu_limit: '' }))
                      }
                    >
                      No limit
                    </Button>
                  </div>
                  <Input
                    type="number"
                    step="any"
                    min="0.01"
                    value={formData.cpu_limit}
                    onChange={(e) =>
                      setFormData((prev) => ({
                        ...prev,
                        cpu_limit: e.target.value,
                      }))
                    }
                    placeholder="No limit"
                  />
                  <p className="text-xs text-muted-foreground mt-1">
                    Maximum CPU cores (e.g., 0.5, 1, 2). Leave empty for no
                    limit.
                  </p>
                </div>
              </div>
            </div>

            {/* Memory Resources */}
            <div className="space-y-4">
              <h3 className="text-sm font-medium">Memory resources</h3>
              <div className="space-y-4">
                <div>
                  <Label>Memory Request (MB)</Label>
                  <Input
                    type="number"
                    value={formData.memory_request}
                    onChange={(e) =>
                      setFormData((prev) => ({
                        ...prev,
                        memory_request: e.target.value,
                      }))
                    }
                    placeholder="e.g., 128"
                  />
                  <p className="text-xs text-muted-foreground mt-1">
                    Minimum memory allocation
                  </p>
                </div>
                <div>
                  <div className="flex items-center justify-between">
                    <Label>Memory Limit (MB)</Label>
                    <div className="flex items-center gap-1">
                      <Button
                        type="button"
                        variant="ghost"
                        size="sm"
                        className="h-auto px-1 py-0 text-xs text-muted-foreground"
                        disabled={formData.memory_limit === ''}
                        onClick={() =>
                          setFormData((prev) => ({
                            ...prev,
                            memory_limit: '',
                          }))
                        }
                      >
                        Use default
                      </Button>
                      <Button
                        type="button"
                        variant="ghost"
                        size="sm"
                        className="h-auto px-1 py-0 text-xs text-muted-foreground"
                        disabled={formData.memory_limit === '0'}
                        onClick={() =>
                          setFormData((prev) => ({
                            ...prev,
                            memory_limit: '0',
                          }))
                        }
                      >
                        Uncapped
                      </Button>
                    </div>
                  </div>
                  <Input
                    type="number"
                    min={0}
                    value={formData.memory_limit}
                    onChange={(e) =>
                      setFormData((prev) => ({
                        ...prev,
                        memory_limit: e.target.value,
                      }))
                    }
                    placeholder="Use default"
                  />
                  <p className="text-xs text-muted-foreground mt-1">
                    Maximum memory allocation. Leave empty to inherit the
                    service/default limit, or set <code>0</code> (
                    <strong>Uncapped</strong>) to run with no memory limit.
                  </p>
                </div>
              </div>
            </div>
          </div>
        </SettingsSection>

        {/* Scaling & Network */}
        <SettingsSection
          id="setting-environment-scaling"
          title="Scaling"
          icon={Network}
        >
          <LoadBalancingFields
            value={loadBalancing}
            healthForm={healthForm}
            onChange={setLoadBalancing}
            preferredNodeIds={preferredNodeIds}
            onPreferredNodeIdsChange={setPreferredNodeIds}
            id={String(environment.id)}
          />
          <div className="grid grid-cols-1 md:grid-cols-2 gap-6">
            <div>
              <Label>Replicas</Label>
              <Input
                type="number"
                min="1"
                value={formData.replicas}
                onChange={(e) =>
                  setFormData((prev) => ({
                    ...prev,
                    replicas: e.target.value,
                  }))
                }
                placeholder="e.g., 1"
              />
              <p className="text-xs text-muted-foreground mt-1">
                Number of container instances
              </p>
            </div>
          </div>
          <p className="text-xs text-muted-foreground mt-4">
            Exposed port for this environment is configured under{' '}
            <strong>Build &amp; Deploy → Deploy</strong>.
          </p>
        </SettingsSection>

        {/* On-Demand (Scale-to-Zero) */}
        <SettingsSection
          id="setting-environment-scale-to-zero"
          title="Scale to zero"
          icon={Moon}
        >
          <div className="space-y-4">
            <div className="flex items-start sm:items-center gap-3 p-3 border rounded-lg">
              <div className="flex-1 min-w-0">
                <Label htmlFor="env-on-demand" className="text-sm font-medium">
                  Enable On-Demand
                </Label>
                <p className="text-xs text-muted-foreground">
                  Automatically stop containers after idle timeout and restart
                  on the next request.
                </p>
              </div>
              <Switch
                id="env-on-demand"
                checked={formData.on_demand}
                onCheckedChange={(checked) =>
                  setFormData((prev) => ({
                    ...prev,
                    on_demand: checked,
                  }))
                }
              />
            </div>

            {formData.on_demand && (
              <div className="space-y-4 p-4 border rounded-lg bg-muted/30">
                <div>
                  <Label>Idle Timeout (seconds)</Label>
                  <Input
                    type="number"
                    min="60"
                    max="86400"
                    value={formData.idle_timeout_seconds}
                    onChange={(e) =>
                      setFormData((prev) => ({
                        ...prev,
                        idle_timeout_seconds: e.target.value,
                      }))
                    }
                    placeholder="300"
                  />
                  <p className="text-xs text-muted-foreground mt-1">
                    Seconds of inactivity before containers are stopped
                    (60–86400). Default: 300 (5 minutes).
                  </p>
                </div>
                <div>
                  <Label>Wake Timeout (seconds)</Label>
                  <Input
                    type="number"
                    min="5"
                    max="120"
                    value={formData.wake_timeout_seconds}
                    onChange={(e) =>
                      setFormData((prev) => ({
                        ...prev,
                        wake_timeout_seconds: e.target.value,
                      }))
                    }
                    placeholder="30"
                  />
                  <p className="text-xs text-muted-foreground mt-1">
                    Maximum seconds to wait for containers to start when waking
                    (5–120). Default: 30.
                  </p>
                </div>
                {environment.sleeping && (
                  <div className="flex items-center gap-2 p-2 rounded-md bg-yellow-500/10 border border-yellow-500/20 text-yellow-700 dark:text-yellow-400 text-xs">
                    <Moon className="h-3.5 w-3.5" />
                    This environment is currently sleeping. It will wake on the
                    next request.
                  </div>
                )}
              </div>
            )}
          </div>
        </SettingsSection>

        {/* Request Timeouts */}
        <SettingsSection
          id="setting-environment-timeouts"
          title="Request timeouts"
          icon={Clock}
        >
          <p className="text-xs text-muted-foreground mb-4">
            Override the global request timeout defaults for this environment.
            Leave blank to inherit the service/global default (no timeout,
            unless an operator configured one). Enter 0 to explicitly force no
            timeout for this environment. Nonzero values are always clamped
            server-side to the operator&apos;s global hard ceiling.
          </p>
          <div className="grid grid-cols-1 sm:grid-cols-3 gap-4">
            <div>
              <Label>Regular HTTP (seconds)</Label>
              <Input
                type="number"
                min="0"
                max="86400"
                value={formData.request_timeout_seconds}
                onChange={(e) =>
                  setFormData((prev) => ({
                    ...prev,
                    request_timeout_seconds: e.target.value,
                  }))
                }
                placeholder="Inherit"
              />
            </div>
            <div>
              <Label>SSE Idle (seconds)</Label>
              <Input
                type="number"
                min="0"
                max="86400"
                value={formData.sse_idle_timeout_seconds}
                onChange={(e) =>
                  setFormData((prev) => ({
                    ...prev,
                    sse_idle_timeout_seconds: e.target.value,
                  }))
                }
                placeholder="Inherit"
              />
            </div>
            <div>
              <Label>WebSocket Idle (seconds)</Label>
              <Input
                type="number"
                min="0"
                max="86400"
                value={formData.websocket_idle_timeout_seconds}
                onChange={(e) =>
                  setFormData((prev) => ({
                    ...prev,
                    websocket_idle_timeout_seconds: e.target.value,
                  }))
                }
                placeholder="Inherit"
              />
            </div>
          </div>
        </SettingsSection>

        <SettingsSection
          id="setting-environment-stop-timeout"
          title="Stop timeout"
          icon={Clock}
        >
          <p className="text-xs text-muted-foreground mb-4">
            How long this environment&apos;s deployment gets to finish in-flight
            work after its stop signal (SIGTERM unless the image sets
            STOPSIGNAL), before it is killed: when a new deployment or a
            rollback replaces it, and when you stop, restart, pause or tear it
            down. Idle sleep keeps the default. Leave blank to follow the
            project (default {DEFAULT_STOP_TIMEOUT_SECONDS} seconds).
          </p>
          <div className="w-full sm:w-[200px]">
            <Label htmlFor="environment-stop-timeout">Seconds</Label>
            <Input
              id="environment-stop-timeout"
              type="number"
              min={MIN_STOP_TIMEOUT_SECONDS}
              max={MAX_STOP_TIMEOUT_SECONDS}
              value={formData.stop_timeout_seconds}
              aria-invalid={stopTimeoutError !== null}
              onChange={(e) => {
                setStopTimeoutError(null)
                setFormData((prev) => ({
                  ...prev,
                  stop_timeout_seconds: e.target.value,
                }))
              }}
              placeholder="Inherit"
            />
            {stopTimeoutError && (
              <p className="mt-1 text-xs text-destructive">
                {stopTimeoutError}
              </p>
            )}
          </div>
        </SettingsSection>

        {/* Concurrent Connection Limit */}
        <SettingsSection
          id="setting-environment-connection-limits"
          title="Connection limits"
          icon={Gauge}
        >
          <p className="text-xs text-muted-foreground mb-4">
            Cap on concurrent in-flight requests to this environment&apos;s
            upstream. Protects the proxy&apos;s own connection budget from a
            stalled or malicious app — mainly relevant when this environment
            shares a node with other tenants. Leave blank to inherit the
            service/global default (unlimited, unless an operator configured
            one). Enter 0 to explicitly force unlimited for this environment.
            Requests over the limit get an immediate 503 instead of queuing.
          </p>
          <div className="max-w-xs">
            <Label>Max concurrent connections</Label>
            <Input
              type="number"
              min="0"
              value={formData.max_concurrent_connections}
              onChange={(e) =>
                setFormData((prev) => ({
                  ...prev,
                  max_concurrent_connections: e.target.value,
                }))
              }
              placeholder="Inherit"
            />
          </div>
        </SettingsSection>

        {/* Build location: always visible so operators learn builds can
            move off the control plane, even before a worker has joined. */}
        <SettingsSection
          id="setting-environment-builds"
          title="Builds"
          icon={Hammer}
        >
          <div className="space-y-2">
            <div className="flex flex-col gap-3 sm:flex-row sm:items-center">
              <div className="flex-1 min-w-0">
                <Label className="text-sm font-medium">Build location</Label>
                <p className="text-xs text-muted-foreground">
                  Where this environment&apos;s images are built. Building on a
                  worker node keeps the CPU and memory of a build away from the
                  proxy and running apps on the control plane.
                </p>
              </div>
              <Select
                value={formData.build_location}
                onValueChange={(value) =>
                  setFormData((prev) => ({
                    ...prev,
                    build_location: value as BuildLocationSelect,
                  }))
                }
              >
                <SelectTrigger className="w-full sm:w-[220px]">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="inherit">
                    Inherit from project (
                    {
                      BUILD_LOCATION_LABELS[
                        project.deployment_config?.buildLocation ??
                          'control_plane'
                      ]
                    }
                    )
                  </SelectItem>
                  <SelectItem value="control_plane">
                    {BUILD_LOCATION_LABELS.control_plane}
                  </SelectItem>
                  <SelectItem value="node">
                    {BUILD_LOCATION_LABELS.node}
                  </SelectItem>
                  <SelectItem value="ci">{BUILD_LOCATION_LABELS.ci}</SelectItem>
                </SelectContent>
              </Select>
            </div>
            <p className="text-xs text-muted-foreground">
              A node labelled <code>temps.sh/role=builder</code> is preferred. A{' '}
              <code>temps.sh/role=dedicated</code> node builds only for
              environments that select it in Target nodes. When no worker can
              take a build, it runs on the control plane when local builds are
              enabled, and the build log says why. CI uses the configured GitHub
              Actions runner and never falls back locally.{' '}
              <Link
                to="/settings/build-limits#ci-builder"
                className="underline"
              >
                Configure CI builder
              </Link>
              .
            </p>
            {nodesQuery.isSuccess &&
              activeNodes.length === 0 &&
              (formData.build_location === 'inherit'
                ? project.deployment_config?.buildLocation
                : formData.build_location) !== 'ci' && (
                <p className="text-xs text-muted-foreground">
                  No worker node is active yet. Node builds use the control
                  plane when local builds are enabled; otherwise they need a
                  worker.{' '}
                  <Link
                    to="/settings/nodes"
                    className="underline underline-offset-2"
                  >
                    Add a worker node
                  </Link>
                </p>
              )}
          </div>
        </SettingsSection>

        {/* A Compose stack's placement stays visible when no worker is
            active, or the node list failed to load: the stack still lives
            somewhere, possibly on a node that just went offline. */}
        {isComposeProject && activeNodes.length === 0 && (
          <SettingsSection title="Compose stack placement" icon={Network}>
            {composePlacementPanel}
          </SettingsSection>
        )}

        {/* Outside node scheduling, which is hidden with no active worker: a
            single-node install, or a failed node list, still needs this. */}
        {environment.placement_warning && (
          <Alert>
            <AlertTriangle className="h-4 w-4" aria-hidden="true" />
            <AlertTitle>Replicas can&apos;t spread as configured</AlertTitle>
            <AlertDescription>{environment.placement_warning}</AlertDescription>
          </Alert>
        )}

        {/* Node Scheduling */}
        {activeNodes.length > 0 && (
          <SettingsSection
            id="setting-environment-node-scheduling"
            title="Node scheduling"
            icon={Network}
          >
            <div className="space-y-4">
              {/* Protected environment toggle */}
              <div className="flex items-start sm:items-center gap-3 p-3 border rounded-lg">
                <div className="flex-1 min-w-0">
                  <Label
                    htmlFor="env-protected"
                    className="text-sm font-medium flex items-center gap-1.5"
                  >
                    <Shield className="h-4 w-4 shrink-0" />
                    Protected
                  </Label>
                  <p className="text-xs text-muted-foreground">
                    Git pushes will not auto-deploy. Deployments must be
                    promoted from another environment.
                  </p>
                </div>
                <Switch
                  id="env-protected"
                  checked={formData.protected}
                  onCheckedChange={(checked) =>
                    setFormData((prev) => ({
                      ...prev,
                      protected: checked,
                    }))
                  }
                />
              </div>

              {/* Anti-affinity toggle */}
              <div className="flex items-start sm:items-center gap-3 p-3 border rounded-lg">
                <div className="flex-1 min-w-0">
                  <Label
                    htmlFor="env-anti-affinity"
                    className="text-sm font-medium"
                  >
                    Anti-affinity
                  </Label>
                  <p className="text-xs text-muted-foreground">
                    Spread replicas across different nodes (best-effort).
                  </p>
                </div>
                <Switch
                  id="env-anti-affinity"
                  checked={formData.anti_affinity}
                  onCheckedChange={(checked) =>
                    setFormData((prev) => ({
                      ...prev,
                      anti_affinity: checked,
                    }))
                  }
                />
              </div>

              {/* Target nodes */}
              <div>
                <Label className="text-sm font-medium">Target nodes</Label>
                <p className="text-xs text-muted-foreground mb-2">
                  {isComposeProject
                    ? 'Choose where this Compose stack first runs. After its first deployment it stays on that node, because its volumes live there.'
                    : targetNodesHint(activeNodes)}
                </p>
                {isComposeProject && (
                  <div className="mb-2">{composePlacementPanel}</div>
                )}
                <div className="space-y-2">
                  {activeNodes.map((node) => {
                    const isSelected = formData.target_nodes.includes(node.id)
                    return (
                      <label
                        key={node.id}
                        className="flex items-center gap-3 p-2 border rounded-lg cursor-pointer hover:bg-muted/50"
                      >
                        <Checkbox
                          checked={isSelected}
                          onCheckedChange={(checked) => {
                            setFormData((prev) => ({
                              ...prev,
                              target_nodes: checked
                                ? [...prev.target_nodes, node.id]
                                : prev.target_nodes.filter(
                                    (id) => id !== node.id
                                  ),
                            }))
                          }}
                        />
                        <div className="flex-1 min-w-0">
                          <span className="text-sm font-medium">
                            {node.name}
                          </span>
                          <span className="text-xs text-muted-foreground ml-2">
                            {node.private_address}
                          </span>
                          {nodeSchedulingRole(node.labels) === 'dedicated' && (
                            <p className="text-xs text-muted-foreground">
                              Dedicated: only runs environments that select it
                              here.
                            </p>
                          )}
                        </div>
                        <NodeRoleBadge
                          labels={node.labels}
                          className="text-[10px] shrink-0"
                        />
                        <Badge
                          variant="secondary"
                          className="text-[10px] shrink-0"
                        >
                          {node.role}
                        </Badge>
                      </label>
                    )
                  })}
                </div>
                {formData.target_nodes.length > 0 && (
                  <Button
                    type="button"
                    variant="ghost"
                    size="sm"
                    className="mt-1 text-xs"
                    onClick={() =>
                      setFormData((prev) => ({
                        ...prev,
                        target_nodes: [],
                      }))
                    }
                  >
                    Clear selection
                  </Button>
                )}
              </div>

              {/* Target Labels */}
              <div>
                <Label className="text-sm font-medium">Label selectors</Label>
                <p className="text-xs text-muted-foreground mb-2">
                  Only deploy to nodes matching these labels. All keys must
                  match (AND logic). Labels never select a dedicated node; pick
                  it in Target nodes instead.
                </p>

                {/* Existing labels */}
                {Object.entries(formData.target_labels).length > 0 && (
                  <div className="flex flex-wrap gap-2 mb-2">
                    {Object.entries(formData.target_labels).map(
                      ([key, value]) => (
                        <Badge
                          key={key}
                          variant="secondary"
                          className="gap-1 pr-1"
                        >
                          {key}={value}
                          <button
                            aria-label="Remove label"
                            type="button"
                            className="ml-1 hover:text-destructive"
                            onClick={() => {
                              setFormData((prev) => {
                                const labels = { ...prev.target_labels }
                                delete labels[key]
                                return { ...prev, target_labels: labels }
                              })
                            }}
                          >
                            <X className="h-3 w-3" />
                          </button>
                        </Badge>
                      )
                    )}
                  </div>
                )}

                {/* Add label */}
                <div className="flex flex-col sm:flex-row gap-2">
                  <Input
                    placeholder="Key (e.g., region)"
                    value={newLabelKey}
                    onChange={(e) => setNewLabelKey(e.target.value)}
                    className="flex-1"
                  />
                  <Input
                    placeholder="Value (e.g., us)"
                    value={newLabelValue}
                    onChange={(e) => setNewLabelValue(e.target.value)}
                    className="flex-1"
                  />
                  <Button
                    aria-label="Add label"
                    type="button"
                    variant="outline"
                    size="icon"
                    className="shrink-0 self-end sm:self-auto"
                    disabled={!newLabelKey.trim() || !newLabelValue.trim()}
                    onClick={() => {
                      if (newLabelKey.trim() && newLabelValue.trim()) {
                        setFormData((prev) => ({
                          ...prev,
                          target_labels: {
                            ...prev.target_labels,
                            [newLabelKey.trim()]: newLabelValue.trim(),
                          },
                        }))
                        setNewLabelKey('')
                        setNewLabelValue('')
                      }
                    }}
                  >
                    <Plus className="h-4 w-4" />
                  </Button>
                </div>
              </div>
            </div>
          </SettingsSection>
        )}

        {/* Security Configuration */}
        <SettingsSection
          id="setting-environment-security"
          title="Security"
          icon={Shield}
        >
          <div className="space-y-4">
            <div className="space-y-3 p-3 border rounded-lg">
              <div className="flex items-start sm:items-center gap-3">
                <div className="flex-1 min-w-0">
                  <Label
                    htmlFor="env-shield-mode"
                    className="text-sm font-medium"
                  >
                    Shield mode
                  </Label>
                  <p className="text-xs text-muted-foreground">
                    {formData.shield_mode === 'inherit'
                      ? `Follows the service, currently ${shieldModeLabel(project.shield_mode).toLowerCase()}: ${shieldModeDescription(project.shield_mode)}`
                      : shieldModeDescription(formData.shield_mode)}
                  </p>
                </div>
                <Select
                  value={formData.shield_mode}
                  onValueChange={(value) =>
                    setFormData((prev) => ({
                      ...prev,
                      shield_mode: value as EnvironmentShieldModeSelect,
                    }))
                  }
                >
                  <SelectTrigger
                    id="env-shield-mode"
                    className="w-full sm:w-[180px]"
                  >
                    <SelectValue />
                  </SelectTrigger>
                  <SelectContent>
                    <SelectItem value="inherit">
                      Inherit ({shieldModeLabel(project.shield_mode)})
                    </SelectItem>
                    {SHIELD_MODES.map((mode) => (
                      <SelectItem key={mode.value} value={mode.value}>
                        {mode.label}
                      </SelectItem>
                    ))}
                  </SelectContent>
                </Select>
              </div>
              <div className="space-y-1.5">
                <Label
                  htmlFor="env-shield-exempt-paths"
                  className="text-sm font-medium"
                >
                  Paths never challenged
                </Label>
                <Textarea
                  id="env-shield-exempt-paths"
                  value={formData.shield_exempt_paths}
                  onChange={(e) =>
                    setFormData((prev) => ({
                      ...prev,
                      shield_exempt_paths: e.target.value,
                    }))
                  }
                  rows={3}
                  spellCheck={false}
                  className="font-mono text-xs"
                  placeholder={'/api/*\n/webhooks/incoming'}
                  aria-invalid={exemptPathsError ? 'true' : undefined}
                  aria-describedby="env-shield-exempt-paths-help"
                />
                <p
                  id="env-shield-exempt-paths-help"
                  className={
                    exemptPathsError
                      ? 'text-xs text-destructive'
                      : 'text-xs text-muted-foreground'
                  }
                >
                  {exemptPathsError ??
                    'One path per line; a trailing /* covers everything below it. Requests to these paths are never challenged.'}
                </p>
              </div>
            </div>

            <div className="flex items-start sm:items-center gap-3 p-3 border rounded-lg">
              <div className="flex-1 min-w-0">
                <Label className="text-sm font-medium">Force HTTPS</Label>
                <p className="text-xs text-muted-foreground">
                  Redirect plain HTTP requests to HTTPS with a 301. Inherit
                  redirects only when this environment&apos;s host has a
                  certificate issued here — choose Always when TLS is terminated
                  upstream (CDN or external load balancer), since there is no
                  local certificate to trigger the default. Let&apos;s Encrypt
                  HTTP-01 challenges are never redirected.
                </p>
              </div>
              <Select
                value={formData.force_https}
                onValueChange={(value) =>
                  setFormData((prev) => ({
                    ...prev,
                    force_https: value as ForceHttpsSelect,
                  }))
                }
              >
                <SelectTrigger className="w-full sm:w-[180px]">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="inherit">
                    Inherit (when certified)
                  </SelectItem>
                  <SelectItem value="always">Always</SelectItem>
                  <SelectItem value="never">Never</SelectItem>
                </SelectContent>
              </Select>
            </div>

            <div className="p-3 border rounded-lg">
              <FeatureSwitchControl
                label="Security headers"
                description="Apply security headers to HTTP responses"
                value={security.headers.state}
                onChange={(state) => setHeaders({ state })}
                inheritLabel="Inherit from service"
              />
            </div>

            {security.headers.state === 'on' && (
              <div className="space-y-4 p-4 border rounded-lg bg-muted/30">
                <div>
                  <Label htmlFor="env-security-preset">Header preset</Label>
                  <Select
                    value={security.headers.preset}
                    onValueChange={(preset) => setHeaders({ preset })}
                  >
                    <SelectTrigger id="env-security-preset">
                      <SelectValue placeholder="Inherit" />
                    </SelectTrigger>
                    <SelectContent>
                      <SelectItem value="strict">Strict</SelectItem>
                      <SelectItem value="moderate">Moderate</SelectItem>
                      <SelectItem value="permissive">Permissive</SelectItem>
                      {security.headers.preset === 'custom' && (
                        <SelectItem value="custom">Custom</SelectItem>
                      )}
                    </SelectContent>
                  </Select>
                </div>
              </div>
            )}

            {/* Password Protection */}
            <div className="flex items-start sm:items-center gap-3 p-3 border rounded-lg">
              <div className="flex-1 min-w-0">
                <Label
                  htmlFor="env-password-protection"
                  className="text-sm font-medium flex items-center gap-1.5"
                >
                  <KeyRound className="h-4 w-4 shrink-0" />
                  Password protection
                </Label>
                <p className="text-xs text-muted-foreground">
                  Require a password to access this environment.
                </p>
              </div>
              <Switch
                id="env-password-protection"
                checked={formData.password_enabled}
                onCheckedChange={(checked) =>
                  setFormData((prev) => ({
                    ...prev,
                    password_enabled: checked,
                    password: checked ? prev.password : '',
                  }))
                }
              />
            </div>

            {formData.password_enabled && (
              <div className="space-y-3 p-4 border rounded-lg bg-muted/30">
                <div>
                  <Label>Password</Label>
                  <Input
                    type="password"
                    value={formData.password}
                    onChange={(e) =>
                      setFormData((prev) => ({
                        ...prev,
                        password: e.target.value,
                      }))
                    }
                    placeholder={
                      environment.deployment_config?.security
                        ?.passwordProtection?.enabled
                        ? 'Leave empty to keep current password'
                        : 'Enter a password'
                    }
                  />
                  <p className="text-xs text-muted-foreground mt-1">
                    {environment.deployment_config?.security?.passwordProtection
                      ?.enabled
                      ? 'A password is currently set. Enter a new one to change it, or leave empty to keep the current password.'
                      : 'Set a password that visitors must enter to access this environment. The password is securely hashed.'}
                  </p>
                </div>
              </div>
            )}

            <div className="p-3 border rounded-lg">
              <FeatureSwitchControl
                label="Rate limiting"
                description={
                  security.rateLimiting.state === 'instance'
                    ? "The service's limits are not applied here, only the global ones"
                    : 'Limit requests per IP address'
                }
                value={security.rateLimiting.state}
                onChange={(state) => setRateLimiting({ state })}
                inheritLabel="Inherit from service"
              />
            </div>

            {security.rateLimiting.state === 'on' && (
              <div className="grid grid-cols-1 gap-4 p-4 border rounded-lg bg-muted/30 md:grid-cols-2">
                <div>
                  <Label htmlFor="env-max-requests-per-minute">
                    Max requests per minute
                  </Label>
                  <Input
                    id="env-max-requests-per-minute"
                    type="number"
                    value={security.rateLimiting.maxRequestsPerMinute ?? ''}
                    onChange={(e) =>
                      setRateLimiting({
                        maxRequestsPerMinute: e.target.value
                          ? parseInt(e.target.value)
                          : undefined,
                      })
                    }
                    placeholder="Inherit"
                  />
                </div>
                <div>
                  <Label htmlFor="env-max-requests-per-hour">
                    Max requests per hour
                  </Label>
                  <Input
                    id="env-max-requests-per-hour"
                    type="number"
                    value={security.rateLimiting.maxRequestsPerHour ?? ''}
                    onChange={(e) =>
                      setRateLimiting({
                        maxRequestsPerHour: e.target.value
                          ? parseInt(e.target.value)
                          : undefined,
                      })
                    }
                    placeholder="Inherit"
                  />
                </div>
              </div>
            )}
          </div>
        </SettingsSection>

        <Button
          type="submit"
          size="sm"
          className="w-full sm:w-auto"
          disabled={updateEnvironmentSettings.isPending}
        >
          {updateEnvironmentSettings.isPending && (
            <Loader2 className="mr-2 h-4 w-4 animate-spin" />
          )}
          Save changes
        </Button>
      </div>
    </form>
  )
}

const defaultLoadBalancing: LoadBalancingConfig = {
  strategy: 'round_robin',
  preferredNodeIds: [],
  maxInFlightPerReplica: null,
  healthCheck: {
    enabled: false,
    path: null,
    intervalSeconds: 2,
    timeoutSeconds: 2,
    unhealthyThreshold: 3,
    healthyThreshold: 2,
  },
}

function LoadBalancingFields({
  healthForm,
  value,
  onChange,
  preferredNodeIds,
  onPreferredNodeIdsChange,
  id,
}: {
  healthForm: UseFormReturn<HealthDrafts>
  value: LoadBalancingConfig | null
  onChange: (value: LoadBalancingConfig | null) => void
  preferredNodeIds: string
  onPreferredNodeIdsChange: (value: string) => void
  id: string
}) {
  const policy = value ?? defaultLoadBalancing
  const health = policy.healthCheck ?? defaultLoadBalancing.healthCheck!
  const invalidPath = !probePathDraft.safeParse(healthForm.watch('path'))
    .success
  const limitDraft = healthForm.watch('maxInFlightPerReplica')
  const invalidLimit =
    !healthDraftSchema.shape.maxInFlightPerReplica.safeParse(limitDraft).success
  return (
    <div className="space-y-4">
      <div className="space-y-2">
        <Label htmlFor={`lb-${id}`}>Request routing</Label>
        <Select
          value={value ? policy.strategy : 'inherit'}
          onValueChange={(v) =>
            onChange(
              v === 'inherit'
                ? null
                : { ...policy, strategy: v as LoadBalancingConfig['strategy'] }
            )
          }
        >
          <SelectTrigger id={`lb-${id}`}>
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            <SelectItem value="inherit">Use project default</SelectItem>
            <SelectItem value="round_robin">Round robin</SelectItem>
            <SelectItem value="preferred_nodes">Preferred nodes</SelectItem>
          </SelectContent>
        </Select>
        <p className="text-sm text-muted-foreground">
          Prefer replicas near your database, with overflow and failover to
          other nodes. Project defaults use round robin unless configured.
        </p>
      </div>
      {value && (
        <>
          {policy.strategy === 'preferred_nodes' && (
            <>
              <Label htmlFor={`lb-nodes-${id}`}>
                Preferred node IDs, in priority order
              </Label>
              <Input
                id={`lb-nodes-${id}`}
                value={preferredNodeIds}
                placeholder="3, 5"
                onChange={(e) => onPreferredNodeIdsChange(e.target.value)}
              />
              <p className="text-sm text-muted-foreground">
                Use 0 for the control plane. Unlisted nodes form the final
                fallback tier.
              </p>
            </>
          )}
          {(policy.strategy === 'preferred_nodes' || invalidLimit) && (
            <>
              <Label htmlFor={`lb-limit-${id}`}>
                In-flight requests per replica before overflow
              </Label>
              <Input
                id={`lb-limit-${id}`}
                type="number"
                min={1}
                placeholder="Unlimited"
                aria-invalid={
                  !!healthForm.formState.errors.maxInFlightPerReplica
                }
                {...healthForm.register('maxInFlightPerReplica')}
              />
              {healthForm.formState.errors.maxInFlightPerReplica && (
                <p role="alert" className="text-sm text-destructive">
                  {healthForm.formState.errors.maxInFlightPerReplica.message}
                </p>
              )}
              {policy.strategy !== 'preferred_nodes' && (
                <p className="text-sm text-muted-foreground">
                  Overflow limits apply only to preferred-node routing. Clear or
                  correct this invalid saved value to continue.
                </p>
              )}
            </>
          )}
          <div className="flex items-center gap-2">
            <Switch
              id={`lb-health-${id}`}
              checked={health.enabled}
              onCheckedChange={(enabled) =>
                onChange({ ...policy, healthCheck: { ...health, enabled } })
              }
            />
            <Label htmlFor={`lb-health-${id}`}>Active health checks</Label>
          </div>
          <p className="text-sm text-muted-foreground">
            Stop routing to replicas that fail HTTP probes. If every replica is
            unhealthy, traffic fails open to all replicas.
          </p>
          {(health.enabled ||
            invalidPath ||
            Object.keys(healthForm.formState.errors).length > 0) && (
            <div className="grid gap-4 sm:grid-cols-2">
              <div className="space-y-2">
                <Label htmlFor={`lb-path-${id}`}>Probe path</Label>
                <Input
                  id={`lb-path-${id}`}
                  placeholder="Deployment health path"
                  {...healthForm.register('path')}
                  aria-invalid={!!healthForm.formState.errors.path}
                  aria-describedby={`lb-path-${id}-error`}
                />
                {healthForm.formState.errors.path && (
                  <p
                    id={`lb-path-${id}-error`}
                    role="alert"
                    className="text-sm text-destructive"
                  >
                    {healthForm.formState.errors.path.message}
                  </p>
                )}
              </div>
              {(
                [
                  ['intervalSeconds', 'Interval (seconds)', 3600],
                  ['timeoutSeconds', 'Timeout (seconds)', 60],
                  ['unhealthyThreshold', 'Failures before removal', 100],
                  ['healthyThreshold', 'Passes before recovery', 100],
                ] as const
              ).map(([key, label, max]) => (
                <div key={key} className="space-y-2">
                  <Label htmlFor={`lb-${key}-${id}`}>{label}</Label>
                  <Input
                    id={`lb-${key}-${id}`}
                    type="number"
                    min={1}
                    max={max}
                    {...healthForm.register(key)}
                    aria-invalid={!!healthForm.formState.errors[key]}
                    aria-describedby={`lb-${key}-${id}-error`}
                  />
                  {healthForm.formState.errors[key] && (
                    <p
                      id={`lb-${key}-${id}-error`}
                      role="alert"
                      className="text-sm text-destructive"
                    >
                      {healthForm.formState.errors[key]?.message}
                    </p>
                  )}
                </div>
              ))}
            </div>
          )}
        </>
      )}
    </div>
  )
}
