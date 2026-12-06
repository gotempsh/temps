// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  createAlertRuleMutation,
  getAlertRuleOptions,
  updateAlertRuleMutation,
} from '@/api/client/@tanstack/react-query.gen'
import { CreateAlertRuleRequest } from '@/api/client/types.gen'
import { Button } from '@/components/ui/button'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from '@/components/ui/card'
import {
  Form,
  FormControl,
  FormDescription,
  FormField,
  FormItem,
  FormLabel,
  FormMessage,
} from '@/components/ui/form'
import { Input } from '@/components/ui/input'
import { NumberInput } from '@/components/ui/number-input'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Switch } from '@/components/ui/switch'
import { Skeleton } from '@/components/ui/skeleton'
import { zodResolver } from '@hookform/resolvers/zod'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { ArrowLeft } from 'lucide-react'
import { useEffect, useMemo, useState } from 'react'
import { useForm, useWatch } from 'react-hook-form'
import { Link, useLocation, useNavigate, useParams } from 'react-router'
import {
  ANY_LEVEL,
  EVENT_LEVELS,
  MAX_MIN_EVENT_COUNT,
  NO_RULE_ACTIONS,
  parseMinEventCount,
  ruleActionsFromRule,
  ruleActionsSchema,
} from '@/components/error-tracking/alert-rule-actions'
import { useGoBack } from '@/hooks/useGoBack'
import { toast } from 'sonner'
import { z } from 'zod'
import { NotificationCoverageNotice } from '@/components/monitoring/NotificationCoverageNotice'
import {
  clearFormDraft,
  mergeFormDraft,
  readFormDraft,
  saveFormDraft,
} from '@/lib/form-draft'
import { errorRulePrioritySeverity } from '@/lib/notification-severity'
import { isReturnFromSetup } from '@/lib/safe-return-to'
import {
  needsTriggerConfig,
  refineTriggerConfig,
  triggerConfigForRequest,
  triggerConfigFromRule,
  triggerConfigSchema,
} from './alert-rule-trigger-config'

const TRIGGER_TYPES = [
  {
    value: 'new_issue',
    label: 'New issue',
    description:
      'Fires once when a new error group is first created. Does not fire again for subsequent events in the same group.',
  },
  {
    value: 'regression',
    label: 'Regression',
    description:
      'Fires when a new event arrives for an error group that was previously marked as "resolved" or "ignored". The group is automatically re-opened.',
  },
  {
    value: 'frequency',
    label: 'Frequency',
    description:
      'Fires when the number of events in an error group exceeds the configured threshold within the time window. Can fire repeatedly after cooldown expires.',
  },
  {
    value: 'new_user',
    label: 'New user affected',
    description:
      'Fires when the first event with user context (user ID, email, or visitor ID) is added to an error group.',
  },
  {
    value: 'user_count',
    label: 'User count',
    description:
      'Fires when the number of unique users affected by an error group reaches the configured threshold.',
  },
  {
    value: 'status_change',
    label: 'Status change',
    description:
      'Fires when an error group status is manually changed (e.g. resolved, assigned, ignored).',
  },
] as const

const PRIORITIES = [
  { value: 'Low', label: 'Low' },
  { value: 'Normal', label: 'Normal' },
  { value: 'High', label: 'High' },
  { value: 'Critical', label: 'Critical' },
] as const

const alertRuleSchema = z
  .object({
    name: z.string().min(1, 'Name is required'),
    trigger_type: z.string().min(1, 'Trigger type is required'),
    trigger_config: triggerConfigSchema,
    cooldown_minutes: z
      .number({ message: 'Cooldown must be a number' })
      .min(0, 'Cooldown cannot be negative'),
    notification_priority: z.string(),
    environment_filter: z.number().nullable().optional(),
    error_level_filter: z.string().nullable().optional(),
    enabled: z.boolean(),
    ...ruleActionsSchema.shape,
  })
  .superRefine(refineTriggerConfig)

type AlertRuleFormData = z.infer<typeof alertRuleSchema>

interface AlertRuleFormProps {
  projectId: number
  /** Shown on the form so it is clear the rule only covers this project. */
  projectName?: string
}

const NEW_RULE_DEFAULTS: AlertRuleFormData = {
  name: '',
  trigger_type: 'new_issue',
  trigger_config: {},
  cooldown_minutes: 60,
  notification_priority: 'High',
  environment_filter: null,
  error_level_filter: null,
  enabled: true,
  ...NO_RULE_ACTIONS,
}

export function AlertRuleForm({ projectId, projectName }: AlertRuleFormProps) {
  const queryClient = useQueryClient()
  const { ruleId, slug } = useParams()
  const listPath = `/projects/${slug}/errors/alert-rules`
  const historyBack = useGoBack(listPath)
  const navigate = useNavigate()
  const location = useLocation()
  // After a detour to set up notifications, history holds the setup pages;
  // leave for the rule list rather than stepping back into them.
  const returnedFromSetup = isReturnFromSetup(location.state)
  const goBack = () =>
    returnedFromSetup ? navigate(listPath, { replace: true }) : historyBack()
  const isEditing = !!ruleId
  // Unsaved fields, new rule or edits to an existing one, survive a detour to
  // add a notification provider (which returns here via `returnTo`). The key
  // includes the rule ID so edits never land on a different rule.
  const draftKey = `error-alert-rule:${projectId}:${ruleId ?? 'new'}`
  const [draft] = useState(() => readFormDraft(draftKey))
  useEffect(() => {
    clearFormDraft(draftKey)
  }, [draftKey])

  const { data: existingRule, isLoading: ruleLoading } = useQuery({
    ...getAlertRuleOptions({
      path: { project_id: projectId, rule_id: Number(ruleId) },
    }),
    enabled: isEditing,
  })

  const defaultValues = useMemo<AlertRuleFormData>(() => {
    if (existingRule) {
      return mergeFormDraft<AlertRuleFormData>(
        {
          name: existingRule.name,
          trigger_type: existingRule.trigger_type,
          trigger_config: triggerConfigFromRule(
            existingRule.trigger_type,
            existingRule.trigger_config as Record<string, unknown> | null
          ),
          cooldown_minutes: existingRule.cooldown_minutes,
          notification_priority: existingRule.notification_priority,
          environment_filter: existingRule.environment_filter ?? null,
          error_level_filter: existingRule.error_level_filter ?? null,
          enabled: existingRule.enabled,
          ...ruleActionsFromRule(existingRule),
        },
        draft
      )
    }
    // Editing: wait for the saved rule, then lay the draft over it.
    if (isEditing) return NEW_RULE_DEFAULTS
    return mergeFormDraft(NEW_RULE_DEFAULTS, draft)
  }, [existingRule, draft, isEditing])

  const form = useForm<AlertRuleFormData>({
    resolver: zodResolver(alertRuleSchema),
    values: defaultValues,
  })

  const watchedTriggerType = useWatch({
    control: form.control,
    name: 'trigger_type',
  })
  const watchedPriority = useWatch({
    control: form.control,
    name: 'notification_priority',
  })

  const createMutation = useMutation({
    ...createAlertRuleMutation(),
    meta: { errorTitle: 'Failed to create alert rule' },
    onSuccess: () => {
      toast.success('Alert rule created')
      clearFormDraft(draftKey)
      queryClient.invalidateQueries({
        predicate: (query) =>
          (query.queryKey[0] as Record<string, unknown>)?._id ===
          'listAlertRules',
      })
      goBack()
    },
  })

  const updateMutation = useMutation({
    ...updateAlertRuleMutation(),
    meta: { errorTitle: 'Failed to update alert rule' },
    onSuccess: () => {
      toast.success('Alert rule updated')
      clearFormDraft(draftKey)
      queryClient.invalidateQueries({
        predicate: (query) =>
          (query.queryKey[0] as Record<string, unknown>)?._id ===
          'listAlertRules',
      })
      goBack()
    },
  })

  const isMutating = createMutation.isPending || updateMutation.isPending

  const onSubmit = (data: AlertRuleFormData) => {
    const triggerConfig = triggerConfigForRequest(
      data.trigger_type,
      data.trigger_config
    )

    if (isEditing) {
      updateMutation.mutate({
        path: { project_id: projectId, rule_id: Number(ruleId) },
        body: {
          name: data.name,
          trigger_type: data.trigger_type,
          trigger_config: triggerConfig,
          cooldown_minutes: data.cooldown_minutes,
          notification_priority: data.notification_priority,
          environment_filter: data.environment_filter,
          error_level_filter: data.error_level_filter,
          enabled: data.enabled,
          open_issue: data.open_issue,
          min_event_count: data.min_event_count,
          min_level: data.min_level,
        },
      })
    } else {
      createMutation.mutate({
        path: { project_id: projectId },
        body: {
          name: data.name,
          trigger_type: data.trigger_type,
          trigger_config: triggerConfig,
          cooldown_minutes: data.cooldown_minutes,
          notification_priority: data.notification_priority,
          environment_filter: data.environment_filter,
          error_level_filter: data.error_level_filter,
          enabled: data.enabled,
          open_issue: data.open_issue,
          min_event_count: data.min_event_count,
          min_level: data.min_level,
        } as CreateAlertRuleRequest,
      })
    }
  }

  if (isEditing && ruleLoading) {
    return (
      <div className="w-full space-y-6">
        <div className="flex items-center gap-4">
          <Skeleton className="h-9 w-9" />
          <Skeleton className="h-8 w-48" />
        </div>
        <Skeleton className="h-[600px] w-full" />
      </div>
    )
  }

  return (
    <div className="w-full space-y-6">
      <div className="flex items-center gap-4">
        <Button
          variant="ghost"
          size="icon"
          aria-label="Back to alert rules"
          onClick={() => goBack()}
        >
          <ArrowLeft className="h-4 w-4" />
        </Button>
        <div>
          <h2 className="text-lg font-semibold">
            {isEditing ? 'Edit Alert Rule' : 'Create Alert Rule'}
          </h2>
          <p className="text-sm text-muted-foreground">
            {isEditing
              ? 'Update the alert rule configuration.'
              : 'Configure a new error alert rule.'}{' '}
            {projectName ? (
              <>
                Applies only to errors in project{' '}
                <span className="font-medium text-foreground">
                  {projectName}
                </span>
                .
              </>
            ) : (
              'Applies only to errors in this project.'
            )}
          </p>
        </div>
      </div>

      <Card>
        <CardHeader>
          <CardTitle>Rule configuration</CardTitle>
          <CardDescription>
            Define when and how this alert should fire.
          </CardDescription>
        </CardHeader>
        <CardContent className="space-y-6">
          <NotificationCoverageNotice
            severity={errorRulePrioritySeverity(watchedPriority)}
            onLeave={() => saveFormDraft(draftKey, form.getValues())}
          />
          <Form {...form}>
            <form
              noValidate
              onSubmit={form.handleSubmit(onSubmit)}
              className="space-y-6"
            >
              <FormField
                control={form.control}
                name="name"
                render={({ field }) => (
                  <FormItem>
                    <FormLabel>Name</FormLabel>
                    <FormControl>
                      <Input
                        placeholder="e.g. Critical error spike"
                        {...field}
                      />
                    </FormControl>
                    <FormMessage />
                  </FormItem>
                )}
              />

              <FormField
                control={form.control}
                name="trigger_type"
                render={({ field }) => (
                  <FormItem>
                    <FormLabel>Trigger type</FormLabel>
                    <Select onValueChange={field.onChange} value={field.value}>
                      <FormControl>
                        <SelectTrigger>
                          <SelectValue placeholder="Select trigger" />
                        </SelectTrigger>
                      </FormControl>
                      <SelectContent>
                        {TRIGGER_TYPES.map((t) => (
                          <SelectItem key={t.value} value={t.value}>
                            {t.label}
                          </SelectItem>
                        ))}
                      </SelectContent>
                    </Select>
                    <FormDescription>
                      {
                        TRIGGER_TYPES.find((t) => t.value === field.value)
                          ?.description
                      }
                    </FormDescription>
                    <FormMessage />
                  </FormItem>
                )}
              />

              {needsTriggerConfig(watchedTriggerType) && (
                <div className="space-y-4 rounded-md border p-4">
                  <p className="text-sm font-medium">Trigger Configuration</p>
                  {watchedTriggerType === 'frequency' && (
                    <>
                      <FormField
                        control={form.control}
                        name="trigger_config.count"
                        render={({ field }) => (
                          <FormItem>
                            <FormLabel>Event count</FormLabel>
                            <FormControl>
                              <Input
                                type="number"
                                placeholder="100"
                                value={field.value ?? ''}
                                onChange={(e) =>
                                  field.onChange(
                                    e.target.value
                                      ? Number(e.target.value)
                                      : undefined
                                  )
                                }
                              />
                            </FormControl>
                            <FormDescription>
                              Number of events to trigger the alert
                            </FormDescription>
                            <FormMessage />
                          </FormItem>
                        )}
                      />
                      <FormField
                        control={form.control}
                        name="trigger_config.window_minutes"
                        render={({ field }) => (
                          <FormItem>
                            <FormLabel>Time Window (minutes)</FormLabel>
                            <FormControl>
                              <Input
                                type="number"
                                placeholder="60"
                                value={field.value ?? ''}
                                onChange={(e) =>
                                  field.onChange(
                                    e.target.value
                                      ? Number(e.target.value)
                                      : undefined
                                  )
                                }
                              />
                            </FormControl>
                            <FormMessage />
                          </FormItem>
                        )}
                      />
                    </>
                  )}
                  {watchedTriggerType === 'user_count' && (
                    <FormField
                      control={form.control}
                      name="trigger_config.threshold"
                      render={({ field }) => (
                        <FormItem>
                          <FormLabel>User threshold</FormLabel>
                          <FormControl>
                            <Input
                              type="number"
                              placeholder="10"
                              value={field.value ?? ''}
                              onChange={(e) =>
                                field.onChange(
                                  e.target.value
                                    ? Number(e.target.value)
                                    : undefined
                                )
                              }
                            />
                          </FormControl>
                          <FormDescription>
                            Trigger when this many unique users are affected
                          </FormDescription>
                          <FormMessage />
                        </FormItem>
                      )}
                    />
                  )}
                </div>
              )}

              <FormField
                control={form.control}
                name="notification_priority"
                render={({ field }) => (
                  <FormItem>
                    <FormLabel>Priority</FormLabel>
                    <Select onValueChange={field.onChange} value={field.value}>
                      <FormControl>
                        <SelectTrigger>
                          <SelectValue />
                        </SelectTrigger>
                      </FormControl>
                      <SelectContent>
                        {PRIORITIES.map((p) => (
                          <SelectItem key={p.value} value={p.value}>
                            {p.label}
                          </SelectItem>
                        ))}
                      </SelectContent>
                    </Select>
                    <FormDescription>
                      Adds a prefix to email subjects (e.g. [CRITICAL]) and is
                      included in webhook/Slack payloads. Use it to filter or
                      sort notifications in your inbox.
                    </FormDescription>
                    <FormMessage />
                  </FormItem>
                )}
              />

              <FormField
                control={form.control}
                name="cooldown_minutes"
                render={({ field }) => (
                  <FormItem>
                    <FormLabel>Cooldown (minutes)</FormLabel>
                    <FormControl>
                      <NumberInput
                        min={0}
                        step={1}
                        name={field.name}
                        ref={field.ref}
                        onBlur={field.onBlur}
                        value={field.value}
                        onValueChange={(value) =>
                          field.onChange(value ?? Number.NaN)
                        }
                      />
                    </FormControl>
                    <FormDescription>
                      Minimum time between notifications for the same rule and
                      error group. After an alert fires, it won&apos;t fire
                      again for this group until the cooldown expires and a new
                      matching event arrives.
                    </FormDescription>
                    <FormMessage />
                  </FormItem>
                )}
              />

              <FormField
                control={form.control}
                name="error_level_filter"
                render={({ field }) => (
                  <FormItem>
                    <FormLabel>Error type</FormLabel>
                    <FormControl>
                      <Input
                        placeholder="All types, or e.g. TypeError"
                        value={field.value ?? ''}
                        onChange={(e) =>
                          field.onChange(
                            e.target.value.trim() === '' ? null : e.target.value
                          )
                        }
                      />
                    </FormControl>
                    <FormDescription>
                      Only trigger for errors of this exception type
                    </FormDescription>
                    <FormMessage />
                  </FormItem>
                )}
              />

              <FormField
                control={form.control}
                name="min_level"
                render={({ field }) => (
                  <FormItem>
                    <FormLabel>Minimum level</FormLabel>
                    <Select
                      value={field.value ?? ANY_LEVEL}
                      onValueChange={(v) =>
                        field.onChange(v === ANY_LEVEL ? null : v)
                      }
                    >
                      <FormControl>
                        <SelectTrigger className="w-full sm:w-[200px]">
                          <SelectValue />
                        </SelectTrigger>
                      </FormControl>
                      <SelectContent>
                        <SelectItem value={ANY_LEVEL}>Every level</SelectItem>
                        {EVENT_LEVELS.map((level) => (
                          <SelectItem
                            key={level}
                            value={level}
                            className="capitalize"
                          >
                            {level} or worse
                          </SelectItem>
                        ))}
                      </SelectContent>
                    </Select>
                    <FormDescription>
                      An event that names no level counts as error
                    </FormDescription>
                    <FormMessage />
                  </FormItem>
                )}
              />

              <FormField
                control={form.control}
                name="min_event_count"
                render={({ field }) => (
                  <FormItem>
                    <FormLabel>Minimum events</FormLabel>
                    <FormControl>
                      <Input
                        type="number"
                        inputMode="numeric"
                        min={1}
                        max={MAX_MIN_EVENT_COUNT}
                        placeholder="Any count"
                        className="w-full sm:w-[200px]"
                        value={field.value ?? ''}
                        onChange={(e) =>
                          field.onChange(parseMinEventCount(e.target.value))
                        }
                      />
                    </FormControl>
                    <FormDescription>
                      Only fire once the group has at least this many events
                    </FormDescription>
                    <FormMessage />
                  </FormItem>
                )}
              />

              <FormField
                control={form.control}
                name="open_issue"
                render={({ field }) => (
                  <FormItem className="flex items-center justify-between gap-4 rounded-lg border p-3">
                    <div>
                      <FormLabel>Open an issue</FormLabel>
                      <FormDescription>
                        Once per group, in the repository connected to this
                        project, using the{' '}
                        <Link
                          className="underline"
                          to={`/projects/${slug}/errors/automation`}
                        >
                          issue template
                        </Link>
                      </FormDescription>
                    </div>
                    <FormControl>
                      <Switch
                        checked={field.value}
                        onCheckedChange={field.onChange}
                        aria-label="Open an issue when the rule fires"
                      />
                    </FormControl>
                  </FormItem>
                )}
              />

              <FormField
                control={form.control}
                name="enabled"
                render={({ field }) => (
                  <FormItem className="flex items-center justify-between rounded-lg border p-3">
                    <div>
                      <FormLabel>Enabled</FormLabel>
                      <FormDescription>
                        Activate this rule immediately
                      </FormDescription>
                    </div>
                    <FormControl>
                      <Switch
                        checked={field.value}
                        onCheckedChange={field.onChange}
                      />
                    </FormControl>
                  </FormItem>
                )}
              />

              <div className="flex items-center gap-3 pt-4">
                <Button type="submit" disabled={isMutating}>
                  {isMutating
                    ? 'Saving...'
                    : isEditing
                      ? 'Update Rule'
                      : 'Create Rule'}
                </Button>
                <Button
                  type="button"
                  variant="outline"
                  onClick={() => goBack()}
                >
                  Cancel
                </Button>
              </div>
            </form>
          </Form>
        </CardContent>
      </Card>
    </div>
  )
}
