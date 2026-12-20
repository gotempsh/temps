// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ProjectResponse } from '@/api/client'
import type { ShieldMode } from '@/api/client/types.gen'
import {
  updateProjectDeploymentConfigMutation,
  updateProjectSettingsMutation,
} from '@/api/client/@tanstack/react-query.gen'
import { RadioGroup, RadioGroupItem } from '@/components/ui/radio-group'
import { SHIELD_MODES } from '@/lib/shield'
import { ShieldEntriesPanel } from '@/components/shield/ShieldEntriesPanel'
import { ShieldWouldHaveCounts } from './ShieldWouldHaveCounts'
import { Button } from '@/components/ui/button'
import { SettingsSection } from '@/components/ui/settings-section'
import { SaveRow } from '@temps-sdk/ds'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Separator } from '@/components/ui/separator'
import { Switch } from '@/components/ui/switch'
import {
  Bot,
  ListChecks,
  ScanSearch,
  Shield,
  ShieldCheck,
  TrafficCone,
} from 'lucide-react'
import { FeatureSwitchControl } from './FeatureSwitchControl'
import { rebaseDraft, supersedes } from '@/lib/server-draft'
import {
  securityToForm,
  securityToPayload,
  withoutHiddenEdits,
  type SecurityFormValues,
} from '@/lib/security-features'
import { useCallback, useEffect, useRef } from 'react'
import { useForm, Controller, useWatch } from 'react-hook-form'
import { toast } from 'sonner'
import { useMutation } from '@tanstack/react-query'

/** Sections other pages link to, such as an environment's Shield tab. */

interface ProjectSecuritySettingsProps {
  project: ProjectResponse
  refetch: () => void
}

interface FormData {
  security: SecurityFormValues
  shield_mode: ShieldMode
  ai_alert_summaries_enabled?: boolean
  ai_api_traffic_summary_enabled?: boolean
  vulnerability_scanning_enabled?: boolean
}

/**
 * A limit input's value: blank is no limit, as the stored configuration has
 * it, so an untouched blank field is neither a change nor kept over one.
 */
const limitInput = (value: unknown) =>
  value === '' || value == null ? undefined : Number(value)

function projectToForm(project: ProjectResponse): FormData {
  return {
    shield_mode: project.shield_mode ?? 'log',
    ai_alert_summaries_enabled: project.ai_alert_summaries_enabled ?? false,
    ai_api_traffic_summary_enabled:
      project.ai_api_traffic_summary_enabled ?? false,
    vulnerability_scanning_enabled:
      project.vulnerability_scanning_enabled ?? false,
    security: securityToForm(project.deployment_config?.security, 'service'),
  }
}

export function ProjectSecuritySettings({
  project,
  refetch,
}: ProjectSecuritySettingsProps) {
  const updateDeploymentConfig = useMutation({
    ...updateProjectDeploymentConfigMutation(),
    meta: {
      errorTitle: 'Failed to update security configuration',
    },
  })

  const updateProjectSettings = useMutation({
    ...updateProjectSettingsMutation(),
    meta: {
      errorTitle: 'Failed to update service settings',
    },
  })

  const {
    control,
    register,
    handleSubmit,
    getValues,
    setValue,
    reset,
    formState: { isDirty, isSubmitting },
  } = useForm<FormData>({
    defaultValues: projectToForm(project),
  })

  // The server's copy of the project, the newest that arrived, and the form
  // values it gives, which are the form's defaults: what a save builds on and
  // what a change is compared with.
  const server = useRef({ source: project, baseline: projectToForm(project) })

  /**
   * Takes `source` as the server's copy. A field the form still has as in
   * `reference` follows it; one changed since keeps the change, unsaved.
   */
  const takeServerCopy = useCallback(
    (source: ProjectResponse, reference: FormData) => {
      const fresh = projectToForm(source)
      const current = getValues()
      const edited = rebaseDraft(
        {
          ...current,
          security: withoutHiddenEdits(reference.security, current.security),
        },
        reference,
        fresh
      )
      server.current = { source, baseline: fresh }
      reset(fresh)
      reset(edited, { keepDefaultValues: true })
    },
    [getValues, reset]
  )

  // `defaultValues` are only read on mount, but this component stays mounted
  // when the route switches between two projects' settings pages. Without
  // this reset the form would still hold the previous project's toggles, and
  // Save would apply the old project's Shield mode / AI / vulnerability
  // scanning choices to the newly-selected project.
  //
  // A refetch of the same project replaces only what the user left alone,
  // unless it is older than the copy the form already has.
  const syncedProjectId = useRef<number | undefined>(undefined)
  useEffect(() => {
    if (project?.id === undefined) return
    if (syncedProjectId.current !== project.id) {
      syncedProjectId.current = project.id
      server.current = { source: project, baseline: projectToForm(project) }
      reset(server.current.baseline)
      return
    }
    const { source, baseline } = server.current
    if (project !== source && supersedes(project, source)) {
      takeServerCopy(project, baseline)
    }
  }, [project, reset, takeServerCopy])

  const securityConfig = useWatch({ control, name: 'security' })
  const aiAlertSummariesEnabled = useWatch({
    control,
    name: 'ai_alert_summaries_enabled',
  })
  const aiApiTrafficSummaryEnabled = useWatch({
    control,
    name: 'ai_api_traffic_summary_enabled',
  })
  const vulnerabilityScanningEnabled = useWatch({
    control,
    name: 'vulnerability_scanning_enabled',
  })

  const onSubmit = async (data: FormData) => {
    if (!project?.id) return
    const projectId = project.id
    // Compared with the form's own baseline, which is what it shows as saved.
    const submittedFrom = server.current
    const { baseline } = submittedFrom

    // Changed project-level settings (Shield mode + AI opt-ins).
    const projectSettings: {
      shield_mode?: ShieldMode
      ai_alert_summaries_enabled?: boolean
      ai_api_traffic_summary_enabled?: boolean
      vulnerability_scanning_enabled?: boolean
    } = {}
    if (data.shield_mode !== baseline.shield_mode) {
      projectSettings.shield_mode = data.shield_mode
    }
    for (const field of [
      'ai_alert_summaries_enabled',
      'ai_api_traffic_summary_enabled',
      'vulnerability_scanning_enabled',
    ] as const) {
      if ((data[field] ?? false) !== (baseline[field] ?? false)) {
        projectSettings[field] = data[field]
      }
    }
    const settingsFields = Object.keys(projectSettings) as Array<
      keyof typeof projectSettings
    >

    /**
     * The security configuration to save, built over the newest copy, which
     * the settings' answer may have brought: what the form changed, on that
     * copy's other values. Left out unless the form changed it, so saving
     * anything else touches neither feature.
     */
    const securityToSave = () => {
      // Not another project's copy, if the page has moved on meanwhile.
      const newest =
        syncedProjectId.current === projectId ? server.current : submittedFrom
      const edited = rebaseDraft(
        withoutHiddenEdits(submittedFrom.baseline.security, data.security),
        submittedFrom.baseline.security,
        newest.baseline.security
      )
      const payload = securityToPayload(
        newest.source.deployment_config?.security,
        newest.baseline.security,
        edited,
        'service'
      )
      return payload && { payload, edited }
    }

    /**
     * `answer` saved `sent` of `data`: a field still as sent takes the
     * answer. Not when the page has moved on to another project meanwhile.
     */
    const saved = (answer: ProjectResponse, sent: Partial<FormData>) => {
      if (syncedProjectId.current !== projectId) return
      const current = server.current
      takeServerCopy(
        supersedes(answer, current.source) ? answer : current.source,
        { ...current.baseline, ...sent }
      )
    }

    try {
      if (settingsFields.length > 0) {
        const answer = await toast
          .promise(
            updateProjectSettings.mutateAsync({
              path: { project_id: projectId },
              body: projectSettings,
            }),
            {
              loading: 'Updating service settings...',
              success: 'Service settings updated successfully',
            }
          )
          .unwrap()
        // Saved even if the security configuration fails next.
        saved(answer, projectSettings)
      }
      const security = securityToSave()
      if (security) {
        const answer = await toast
          .promise(
            updateDeploymentConfig.mutateAsync({
              path: { project_id: projectId },
              body: { security: security.payload },
            }),
            {
              loading: 'Updating security configuration...',
              success: 'Security configuration updated successfully',
            }
          )
          .unwrap()
        saved(answer, { security: security.edited })
      }
    } catch (error) {
      // The mutations' `meta.errorTitle` already told the user. The form keeps
      // what was not saved as unsaved, so it can be saved again.
      console.error('Failed to update settings:', error)
    } finally {
      refetch()
    }
  }

  const handleAddWhitelistIp = () => {
    const current = securityConfig.rateLimiting.whitelistIps
    setValue('security.rateLimiting.whitelistIps', [...current, ''], {
      shouldDirty: true,
    })
  }

  const handleRemoveWhitelistIp = (index: number) => {
    const current = securityConfig.rateLimiting.whitelistIps
    setValue(
      'security.rateLimiting.whitelistIps',
      current.filter((_, i) => i !== index),
      { shouldDirty: true }
    )
  }

  const handleUpdateWhitelistIp = (index: number, value: string) => {
    const current = securityConfig.rateLimiting.whitelistIps
    const updated = [...current]
    updated[index] = value
    setValue('security.rateLimiting.whitelistIps', updated, {
      shouldDirty: true,
    })
  }

  const handleAddBlacklistIp = () => {
    const current = securityConfig.rateLimiting.blacklistIps
    setValue('security.rateLimiting.blacklistIps', [...current, ''], {
      shouldDirty: true,
    })
  }

  const handleRemoveBlacklistIp = (index: number) => {
    const current = securityConfig.rateLimiting.blacklistIps
    setValue(
      'security.rateLimiting.blacklistIps',
      current.filter((_, i) => i !== index),
      { shouldDirty: true }
    )
  }

  const handleUpdateBlacklistIp = (index: number, value: string) => {
    const current = securityConfig.rateLimiting.blacklistIps
    const updated = [...current]
    updated[index] = value
    setValue('security.rateLimiting.blacklistIps', updated, {
      shouldDirty: true,
    })
  }

  return (
    <form
      onSubmit={(event) => void handleSubmit(onSubmit)(event)}
      className="space-y-6"
    >
      {/* Shield Card (ADR 066): replaces the Attack Mode card */}
      <SettingsSection
        id="shield"
        title="Shield"
        description="How this service acts on Shield's verdicts. Environments follow this mode unless they set their own."
        icon={Shield}
      >
        <div className="space-y-4">
          <Controller
            control={control}
            name="shield_mode"
            render={({ field }) => (
              <RadioGroup
                value={field.value}
                onValueChange={(value) => field.onChange(value as ShieldMode)}
                aria-label="Shield mode"
                className="gap-0 divide-y rounded-lg border"
              >
                {SHIELD_MODES.map((mode) => (
                  <div key={mode.value} className="flex items-start gap-3 p-3">
                    <RadioGroupItem
                      id={`shield-mode-${mode.value}`}
                      value={mode.value}
                      className="mt-0.5"
                    />
                    <div className="min-w-0 space-y-0.5">
                      <Label htmlFor={`shield-mode-${mode.value}`}>
                        {mode.label}
                      </Label>
                      <p className="text-sm text-muted-foreground">
                        {mode.description}
                      </p>
                    </div>
                  </div>
                ))}
              </RadioGroup>
            )}
          />
          <Separator />
          <ShieldWouldHaveCounts
            projectId={project.id}
            projectSlug={project.slug}
          />
        </div>
      </SettingsSection>

      {/* Saved as they change, apart from the form's Save row. */}
      <SettingsSection
        id="shield-entries"
        title="Shield entries"
        description="Challenge addresses and act on TLS fingerprints in every environment"
        icon={ListChecks}
      >
        <ShieldEntriesPanel
          scope={{ kind: 'project', projectId: project.id }}
        />
      </SettingsSection>

      {/* AI Assistance Card */}
      <SettingsSection
        id="ai-assistance"
        title="AI assistance"
        description="Configure AI summaries and assistance for this service"
        icon={Bot}
      >
        <div className="space-y-4">
          <div className="flex items-center justify-between">
            <div className="space-y-0.5">
              <Label htmlFor="ai-alert-summaries">AI alert summaries</Label>
              <p className="text-sm text-muted-foreground">
                Enrich metric alert notifications with a plain-language AI
                summary.
              </p>
            </div>
            <Switch
              id="ai-alert-summaries"
              checked={aiAlertSummariesEnabled ?? false}
              onCheckedChange={(checked) =>
                setValue('ai_alert_summaries_enabled', checked, {
                  shouldDirty: true,
                })
              }
            />
          </div>
          <Separator />
          <div className="flex items-center justify-between">
            <div className="space-y-0.5">
              <Label htmlFor="ai-api-traffic-summary">
                AI API traffic summary
              </Label>
              <p className="text-sm text-muted-foreground">
                Summarize the API Traffic tab&apos;s routes, callers, and error
                rates into a plain-language headline with findings and
                anomalies.
              </p>
            </div>
            <Switch
              id="ai-api-traffic-summary"
              checked={aiApiTrafficSummaryEnabled ?? false}
              onCheckedChange={(checked) =>
                setValue('ai_api_traffic_summary_enabled', checked, {
                  shouldDirty: true,
                })
              }
            />
          </div>
        </div>
      </SettingsSection>

      {/* Vulnerability Scanning Card */}
      <SettingsSection
        id="vulnerability-scanning"
        title="Vulnerability scanning"
        description="Automatically scan deployed images for known vulnerabilities after every deployment and daily"
        icon={ScanSearch}
      >
        <div className="space-y-4">
          <div className="flex items-center justify-between">
            <div className="space-y-0.5">
              <Label htmlFor="vulnerability-scanning-enabled">
                Enable vulnerability scanning
              </Label>
              <p className="text-sm text-muted-foreground">
                Scan this service&apos;s deployed Docker images for known CVEs,
                categorized by severity, after every deploy and once daily. Off
                by default.
              </p>
            </div>
            <Switch
              id="vulnerability-scanning-enabled"
              checked={vulnerabilityScanningEnabled ?? false}
              onCheckedChange={(checked) =>
                setValue('vulnerability_scanning_enabled', checked, {
                  shouldDirty: true,
                })
              }
            />
          </div>
        </div>
      </SettingsSection>

      {/* Security Headers Card */}
      <SettingsSection
        id="security-headers"
        title="Security headers"
        description="Configure service HTTP security headers that override global settings"
        icon={ShieldCheck}
      >
        <div className="space-y-4">
          <Controller
            control={control}
            name="security.headers.state"
            render={({ field }) => (
              <FeatureSwitchControl
                label="Enable security headers"
                description="Apply security headers to HTTP responses"
                value={field.value}
                onChange={field.onChange}
                inheritLabel="Inherit from global"
              />
            )}
          />

          {securityConfig.headers.state === 'on' && (
            <>
              <Separator />
              <div className="space-y-2">
                <Label htmlFor="security-preset">Security preset</Label>
                <Controller
                  name="security.headers.preset"
                  control={control}
                  render={({ field }) => (
                    <Select
                      value={field.value || 'inherit'}
                      onValueChange={(value) => {
                        field.onChange(value === 'inherit' ? '' : value)
                      }}
                    >
                      <SelectTrigger id="security-preset">
                        <SelectValue placeholder="Inherit from global" />
                      </SelectTrigger>
                      <SelectContent>
                        <SelectItem value="inherit">
                          Inherit from global
                        </SelectItem>
                        <SelectItem value="strict">
                          Strict - Maximum security
                        </SelectItem>
                        <SelectItem value="moderate">
                          Moderate - Balanced security
                        </SelectItem>
                        <SelectItem value="permissive">
                          Permissive - Development friendly
                        </SelectItem>
                        <SelectItem value="custom">
                          Custom - Manual configuration
                        </SelectItem>
                      </SelectContent>
                    </Select>
                  )}
                />
                <p className="text-sm text-muted-foreground">
                  Choose a preset or inherit from global settings
                </p>
              </div>

              {securityConfig.headers.preset === 'custom' && (
                <>
                  <div className="space-y-2">
                    <Label htmlFor="csp">Content security policy</Label>
                    <Input
                      id="csp"
                      placeholder="Inherit from global or enter custom CSP"
                      {...register('security.headers.contentSecurityPolicy')}
                    />
                  </div>

                  <div className="grid grid-cols-1 md:grid-cols-2 gap-4">
                    <div className="space-y-2">
                      <Label htmlFor="x-frame-options">X-Frame-Options</Label>
                      <Input
                        id="x-frame-options"
                        placeholder="DENY"
                        {...register('security.headers.xFrameOptions')}
                      />
                    </div>

                    <div className="space-y-2">
                      <Label htmlFor="hsts">Strict-Transport-Security</Label>
                      <Input
                        id="hsts"
                        placeholder="max-age=31536000; includeSubDomains"
                        {...register(
                          'security.headers.strictTransportSecurity'
                        )}
                      />
                    </div>

                    <div className="space-y-2">
                      <Label htmlFor="referrer-policy">Referrer-Policy</Label>
                      <Input
                        id="referrer-policy"
                        placeholder="strict-origin-when-cross-origin"
                        {...register('security.headers.referrerPolicy')}
                      />
                    </div>
                  </div>
                </>
              )}
            </>
          )}
        </div>
      </SettingsSection>

      {/* Rate Limiting Card */}
      <SettingsSection
        id="rate-limiting"
        title="Rate limiting"
        description="Configure service rate limits that override global settings"
        icon={TrafficCone}
      >
        <div className="space-y-4">
          <Controller
            control={control}
            name="security.rateLimiting.state"
            render={({ field }) => (
              <FeatureSwitchControl
                label="Enable rate limiting"
                description="Limit requests per IP address"
                value={field.value}
                onChange={field.onChange}
                inheritLabel="Inherit from global"
              />
            )}
          />

          {securityConfig.rateLimiting.state === 'on' && (
            <>
              <Separator />
              <div className="grid grid-cols-1 md:grid-cols-2 gap-4">
                <div className="space-y-2">
                  <Label htmlFor="max-requests-per-minute">
                    Max requests per minute
                  </Label>
                  <Input
                    id="max-requests-per-minute"
                    type="number"
                    min="1"
                    placeholder="Inherit from global"
                    {...register('security.rateLimiting.maxRequestsPerMinute', {
                      setValueAs: limitInput,
                    })}
                  />
                  <p className="text-sm text-muted-foreground">
                    Override global rate limit per minute
                  </p>
                </div>

                <div className="space-y-2">
                  <Label htmlFor="max-requests-per-hour">
                    Max requests per hour
                  </Label>
                  <Input
                    id="max-requests-per-hour"
                    type="number"
                    min="1"
                    placeholder="Inherit from global"
                    {...register('security.rateLimiting.maxRequestsPerHour', {
                      setValueAs: limitInput,
                    })}
                  />
                  <p className="text-sm text-muted-foreground">
                    Override global rate limit per hour
                  </p>
                </div>
              </div>

              <Separator />

              <div className="space-y-4">
                <div>
                  <Label>Whitelist IPs (Service-specific)</Label>
                  <p className="text-sm text-muted-foreground mb-2">
                    Additional IPs that bypass rate limiting for this service
                  </p>
                  <div className="space-y-2">
                    {securityConfig.rateLimiting.whitelistIps.map(
                      (ip, index) => (
                        <div key={index} className="flex gap-2">
                          <Input
                            value={ip}
                            onChange={(e) =>
                              handleUpdateWhitelistIp(index, e.target.value)
                            }
                            placeholder="192.168.1.1 or 10.0.0.0/24"
                          />
                          <Button
                            aria-label="Remove from allowlist"
                            type="button"
                            variant="outline"
                            size="icon"
                            onClick={() => handleRemoveWhitelistIp(index)}
                          >
                            <Shield className="h-4 w-4" />
                          </Button>
                        </div>
                      )
                    )}
                    <Button
                      type="button"
                      variant="outline"
                      size="sm"
                      onClick={handleAddWhitelistIp}
                    >
                      Add whitelist IP
                    </Button>
                  </div>
                </div>

                <div>
                  <Label>Blacklist IPs (Service-specific)</Label>
                  <p className="text-sm text-muted-foreground mb-2">
                    Additional IPs to block for this service
                  </p>
                  <div className="space-y-2">
                    {securityConfig.rateLimiting.blacklistIps.map(
                      (ip, index) => (
                        <div key={index} className="flex gap-2">
                          <Input
                            value={ip}
                            onChange={(e) =>
                              handleUpdateBlacklistIp(index, e.target.value)
                            }
                            placeholder="192.168.1.1 or 10.0.0.0/24"
                          />
                          <Button
                            aria-label="Remove from blocklist"
                            type="button"
                            variant="outline"
                            size="icon"
                            onClick={() => handleRemoveBlacklistIp(index)}
                          >
                            <Shield className="h-4 w-4" />
                          </Button>
                        </div>
                      )
                    )}
                    <Button
                      type="button"
                      variant="outline"
                      size="sm"
                      onClick={handleAddBlacklistIp}
                    >
                      Add blacklist IP
                    </Button>
                  </div>
                </div>
              </div>
            </>
          )}
        </div>
      </SettingsSection>

      <SaveRow
        sticky
        dirty={isDirty}
        saving={
          isSubmitting ||
          updateDeploymentConfig.isPending ||
          updateProjectSettings.isPending
        }
      />
    </form>
  )
}
