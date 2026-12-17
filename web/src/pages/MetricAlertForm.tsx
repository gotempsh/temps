// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { PageTitle } from '@temps-sdk/ds'
import { ProjectResponse } from '@/api/client'
import type {
  AnomalyAlgorithm,
  Comparator,
  Direction,
  OtelMetricAlertRuleResponse,
  Seasonality,
} from '@/api/client'
// REGEN: bun run openapi-ts — these builders/types come from the new
// /otel/alerts endpoints (operationIds get_alert / create_alert / update_alert).
// They are absent from the committed SDK; imported here so the form is
// regen-ready instead of hand-rolling fetch (project rule).
import {
  createAlertMutation,
  getAlertOptions,
  listAnalyticsGoalsOptions,
  listMetricNamesOptions,
  listSavedSearchesOptions,
  queryMetricsOptions,
  updateAlertMutation,
} from '@/api/client/@tanstack/react-query.gen'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import {
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
} from '@/components/ui/collapsible'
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
import { SearchableSelect } from '@/components/ui/searchable-select'
import { Skeleton } from '@/components/ui/skeleton'
import { Switch } from '@/components/ui/switch'
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@/components/ui/table'
import { DebugChat } from '@/components/ai/DebugChat'
import {
  AGGREGATIONS,
  formatMetricValue,
} from '@/components/metrics/metric-format'
import { cn } from '@/lib/utils'
import { AnomalyBacktest } from '@/components/metrics/AnomalyBacktest'
import {
  GroupByBuilder,
  LabelFilterBuilder,
  MAX_GROUP_BY_KEYS,
} from '@/components/metrics/LabelFilterBuilder'
import {
  labelFiltersToTuples,
  tuplesToLabelFilters,
} from '@/components/metrics/label-filters'
import {
  AlertStateBadge,
  ANOMALY_ALGORITHMS,
  ANOMALY_MIN_HISTORY_DAYS,
  COMPARATORS,
  DETECTION_KINDS,
  DIRECTIONS,
  presetForDeviations,
  SEASONALITIES,
  SENSITIVITY_PRESETS,
  SEVERITIES,
} from '@/components/metrics/alert-format'
import { zodResolver } from '@hookform/resolvers/zod'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import {
  AlertTriangle,
  ArrowLeft,
  CheckCircle2,
  ChevronDown,
  SlidersHorizontal,
} from 'lucide-react'
import { useEffect, useMemo, useRef, useState } from 'react'
import {
  parseStashedSignal,
  switchSignal,
  type SignalFamily,
  type SignalFields,
} from '@/lib/alert-signal'
import {
  analyticsPrefill,
  isAnalyticsSignal,
  signalOfSource,
  sourceOfForm,
} from '@/lib/alert-analytics'
import { useForm, useWatch } from 'react-hook-form'
import {
  Link,
  useLocation,
  useNavigate,
  useParams,
  useSearchParams,
} from 'react-router'
import { alertPresetFromParams } from '@/lib/release-health'
import { useGoBack } from '@/hooks/useGoBack'
import { NotificationCoverageNotice } from '@/components/monitoring/NotificationCoverageNotice'
import { metricRuleCoverageEnvironment } from '@/components/monitoring/notificationRouteUtils'
import {
  clearFormDraft,
  mergeFormDraft,
  readFormDraft,
  saveFormDraft,
} from '@/lib/form-draft'
import { isReturnFromSetup } from '@/lib/safe-return-to'
import { toast } from 'sonner'
import { z } from 'zod'

interface MetricAlertFormProps {
  project: ProjectResponse
}

const AGGREGATION_VALUES = AGGREGATIONS.map((a) => a.value) as [
  string,
  ...string[],
]
const COMPARATOR_VALUES = COMPARATORS.map((c) => c.value) as [
  string,
  ...string[],
]
const SEVERITY_VALUES = SEVERITIES.map((s) => s.value) as [string, ...string[]]
const ALGORITHM_VALUES = ANOMALY_ALGORITHMS.map((a) => a.value) as [
  string,
  ...string[],
]
const DIRECTION_VALUES = DIRECTIONS.map((d) => d.value) as [string, ...string[]]
const SEASONALITY_VALUES = SEASONALITIES.map((s) => s.value) as [
  string,
  ...string[],
]

// Flat schema: comparator/threshold (static) and the anomaly knobs always carry
// form values (with defaults); `onSubmit` builds the right `detection_config`
// variant from `detection_kind`, and the backend validates the final config.
const alertSchema = z
  .object({
    name: z.string().min(1, 'Name is required').max(200, 'Name is too long'),
    /**
     * What the rule counts: an OTel metric, lines matching a saved log
     * search, website visitors, or visitors converting on a goal.
     */
    signal: z.enum(['metric', 'logs', 'visitors', 'conversions']),
    metric_name: z.string(),
    saved_search_id: z.number().nullable(),
    goal_id: z.number().nullable(),
    aggregation: z.enum(AGGREGATION_VALUES),
    detection_kind: z.enum(['static', 'anomaly']),
    comparator: z.enum(COMPARATOR_VALUES),
    threshold: z.number({ message: 'Threshold must be a number' }),
    algorithm: z.enum(ALGORITHM_VALUES),
    deviations: z
      .number({ message: 'Sensitivity must be a number' })
      .positive('Sensitivity must be greater than 0'),
    direction: z.enum(DIRECTION_VALUES),
    seasonality: z.enum(SEASONALITY_VALUES),
    window_secs: z
      .number({ message: 'Window must be a number' })
      .int()
      .positive('Window must be greater than 0'),
    for_duration_secs: z
      .number({ message: 'Duration must be a number' })
      .int()
      .positive('Duration must be greater than 0'),
    severity: z.enum(SEVERITY_VALUES),
    enabled: z.boolean(),
    label_filters: z.array(z.object({ key: z.string(), value: z.string() })),
    group_by: z.array(z.string()).max(MAX_GROUP_BY_KEYS),
    dynamic_alerts: z.boolean(),
    max_series: z
      .number({ message: 'Max series must be a number' })
      .int()
      .min(1, 'Max series must be at least 1')
      .max(100, 'Max series cannot exceed 100'),
    grouped_notification_threshold: z
      .number({ message: 'Threshold must be a number' })
      .int()
      .min(1, 'Threshold must be at least 1')
      .max(1000, 'Threshold cannot exceed 1000'),
  })
  .superRefine((data, ctx) => {
    if (data.signal === 'metric' && !data.metric_name)
      ctx.addIssue({
        code: 'custom',
        path: ['metric_name'],
        message: 'Pick a metric',
      })
    if (data.signal === 'logs') {
      if (data.saved_search_id == null)
        ctx.addIssue({
          code: 'custom',
          path: ['saved_search_id'],
          message: 'Pick a saved search',
        })
      if (data.window_secs > LOG_ALERT_MAX_WINDOW_SECS)
        ctx.addIssue({
          code: 'custom',
          path: ['window_secs'],
          message: `A log alert counts at most the last ${LOG_ALERT_MAX_WINDOW_SECS} seconds`,
        })
    }
    if (isAnalyticsSignal(data.signal)) {
      if (data.signal === 'conversions' && data.goal_id == null)
        ctx.addIssue({
          code: 'custom',
          path: ['goal_id'],
          message: 'Pick a goal',
        })
      if (
        data.window_secs < ANALYTICS_ALERT_MIN_WINDOW_SECS ||
        data.window_secs > ANALYTICS_ALERT_MAX_WINDOW_SECS
      )
        ctx.addIssue({
          code: 'custom',
          path: ['window_secs'],
          message: `An analytics alert counts between ${ANALYTICS_ALERT_MIN_WINDOW_SECS} and ${ANALYTICS_ALERT_MAX_WINDOW_SECS} seconds`,
        })
      if (data.detection_kind === 'static' && data.threshold < 0)
        ctx.addIssue({
          code: 'custom',
          path: ['threshold'],
          message: 'Threshold cannot be negative',
        })
    }
  })

/** The window an analytics alert may count over (the server enforces it too). */
const ANALYTICS_ALERT_MIN_WINDOW_SECS = 300
const ANALYTICS_ALERT_MAX_WINDOW_SECS = 86_400

/** The longest window a log alert may count over (the server enforces it too). */
const LOG_ALERT_MAX_WINDOW_SECS = 3600

type AlertFormData = z.infer<typeof alertSchema>

/** Narrow a stored token into a form enum union, falling back to a default. */
function coerce<T extends readonly string[]>(
  values: T,
  value: string,
  fallback: T[number]
): T[number] {
  return (values as readonly string[]).includes(value)
    ? (value as T[number])
    : fallback
}

function emptyDefaults(savedSearchId?: number): AlertFormData {
  return {
    name: '',
    signal: savedSearchId ? 'logs' : 'metric',
    metric_name: '',
    saved_search_id: savedSearchId ?? null,
    goal_id: null,
    aggregation: savedSearchId ? 'count' : 'avg',
    detection_kind: 'static',
    comparator: 'gt',
    threshold: 0,
    algorithm: 'robust',
    deviations: 3,
    direction: 'both',
    seasonality: 'none',
    window_secs: 300,
    // Must be > 0 (backend + Zod reject 0); default to one eval interval.
    for_duration_secs: 60,
    severity: 'warning',
    enabled: true,
    label_filters: [],
    group_by: [],
    dynamic_alerts: false,
    max_series: 20,
    grouped_notification_threshold: 5,
  }
}

interface AlertFormBodyProps {
  project: ProjectResponse
  isEditing: boolean
  id: number
  /** The rule being edited, already loaded by the parent (null when creating). */
  existing: OtelMetricAlertRuleResponse | null
}

/**
 * The actual form. Mounted only once `existing` is resolved (the parent gates on
 * loading and remounts via `key`), so `useForm` initializes with the correct
 * values from the start. This is deliberate: initializing with placeholder
 * values and then resetting via the `values` prop drops Radix `Select` values
 * whose value changes during the reset (e.g. aggregation, detection kind).
 */
function AlertFormBody({
  project,
  isEditing,
  id,
  existing,
}: AlertFormBodyProps) {
  const navigate = useNavigate()
  const location = useLocation()
  const listPath = `/projects/${project.slug}/metrics/alerts`
  const historyBack = useGoBack(listPath)
  // After a detour to set up notifications, history holds the setup pages;
  // leave for the alert list rather than stepping back into them.
  const returnedFromSetup = isReturnFromSetup(location.state)
  const goBack = () =>
    returnedFromSetup ? navigate(listPath, { replace: true }) : historyBack()
  const queryClient = useQueryClient()
  // Unsaved fields, new alert or edits to an existing one, survive a detour
  // to add a notification provider (which returns here via `returnTo`). The
  // key includes the alert ID so edits never land on a different alert.
  const [searchParams] = useSearchParams()
  // A link can open a prefilled new alert (`?preset=crash-free-sessions`
  // from release health); a saved draft still wins over it.
  const [preset] = useState(() => alertPresetFromParams(searchParams))
  const draftKey = `metric-alert:${project.id}:${isEditing ? id : 'new'}`
  // "Alert on this search" from the logs page opens a new rule with the
  // search already chosen.
  const [fromSavedSearch] = useState(() => {
    const raw = new URLSearchParams(location.search).get('saved_search_id')
    const parsed = raw && /^\d+$/.test(raw) ? Number(raw) : undefined
    return !isEditing && parsed ? parsed : undefined
  })
  // "Create alert" from analytics and "Alert on goal" open a new rule on
  // visitors or a goal's conversions (`?signal=conversions&goal_id=4`).
  const [fromAnalytics] = useState(() =>
    isEditing ? null : analyticsPrefill(new URLSearchParams(location.search))
  )
  // The metric settings kept aside while the log signal is shown travel
  // with the draft, so they survive the trip to notification setup.
  const stashKey = `${draftKey}:metric-signal`
  const [draft] = useState(() => readFormDraft(draftKey))
  const [restoredStash] = useState(() =>
    parseStashedSignal(readFormDraft(stashKey), AGGREGATION_VALUES)
  )
  useEffect(() => {
    clearFormDraft(draftKey)
    clearFormDraft(stashKey)
  }, [draftKey, stashKey])

  const namesQuery = useQuery({
    ...listMetricNamesOptions({ path: { project_id: project.id } }),
    enabled: !!project.id,
  })
  const metricOptions = useMemo(
    () =>
      (namesQuery.data?.names ?? []).map((n) => ({
        value: n,
        label: n,
      })),
    [namesQuery.data]
  )

  const defaultValues = useMemo<AlertFormData>(() => {
    if (existing) {
      // Unpack the typed detector union into the flat form fields.
      const cfg = existing.detection_config
      const isStatic = cfg.kind === 'static'
      const isAnomaly = cfg.kind === 'anomaly'
      return mergeFormDraft<AlertFormData>(
        {
          name: existing.name,
          signal: signalOfSource(existing.source),
          metric_name:
            existing.source.kind === 'metric' ? existing.metric_name : '',
          saved_search_id:
            existing.source.kind === 'logs'
              ? existing.source.saved_search_id
              : null,
          goal_id:
            existing.source.kind === 'analytics'
              ? (existing.source.goal_id ?? null)
              : null,
          aggregation: coerce(AGGREGATION_VALUES, existing.aggregation, 'avg'),
          detection_kind: isAnomaly ? 'anomaly' : 'static',
          comparator: coerce(
            COMPARATOR_VALUES,
            isStatic ? cfg.comparator : 'gt',
            'gt'
          ),
          threshold: isStatic ? cfg.threshold : 0,
          algorithm: coerce(
            ALGORITHM_VALUES,
            isAnomaly ? (cfg.algorithm ?? 'robust') : 'robust',
            'robust'
          ),
          deviations: isAnomaly ? (cfg.deviations ?? 3) : 3,
          direction: coerce(
            DIRECTION_VALUES,
            isAnomaly ? (cfg.direction ?? 'both') : 'both',
            'both'
          ),
          seasonality: coerce(
            SEASONALITY_VALUES,
            isAnomaly ? (cfg.seasonality ?? 'none') : 'none',
            'none'
          ),
          window_secs: existing.window_secs,
          for_duration_secs: existing.for_duration_secs,
          severity: coerce(SEVERITY_VALUES, existing.severity, 'warning'),
          enabled: existing.enabled,
          label_filters: tuplesToLabelFilters(existing.label_filters),
          group_by: existing.group_by,
          dynamic_alerts: existing.dynamic_alerts,
          max_series: existing.max_series,
          grouped_notification_threshold:
            existing.grouped_notification_threshold,
        },
        draft
      )
    }
    return mergeFormDraft(
      {
        ...emptyDefaults(fromSavedSearch),
        ...(preset ?? {}),
        ...(fromAnalytics ?? {}),
      },
      draft
    )
  }, [existing, draft, fromSavedSearch, preset, fromAnalytics])

  // `defaultValues` (mount-once), not `values`: this body is remounted via `key`
  // when the edited rule loads, so the form never resets a Select post-mount.
  const form = useForm<AlertFormData>({
    resolver: zodResolver(alertSchema),
    defaultValues,
  })
  // Drives which detector fields are shown. Hidden fields keep their values in
  // form state (RHF does not unregister), so `onSubmit` reads the right ones.
  const detectionKind = useWatch({
    control: form.control,
    name: 'detection_kind',
  })
  const watchedMetric = useWatch({ control: form.control, name: 'metric_name' })
  const signal = useWatch({ control: form.control, name: 'signal' })
  const isLogs = signal === 'logs'
  const isAnalytics = isAnalyticsSignal(signal)
  const family: SignalFamily = isLogs
    ? 'logs'
    : isAnalytics
      ? 'analytics'
      : 'metric'
  const goalsQuery = useQuery({
    ...listAnalyticsGoalsOptions({
      path: { project_id: project.id },
      query: { page_size: 100 },
    }),
    enabled: signal === 'conversions',
  })
  const goalOptions = useMemo(
    () =>
      (goalsQuery.data?.items ?? []).map((goal) => ({
        value: String(goal.id),
        label: goal.name,
      })),
    [goalsQuery.data]
  )
  const savedSearchesQuery = useQuery({
    ...listSavedSearchesOptions({
      path: { project_id: project.id },
      query: { page_size: 100 },
    }),
    enabled: isLogs,
  })
  const savedSearchOptions = useMemo(
    () =>
      (savedSearchesQuery.data?.data ?? []).map((search) => ({
        value: String(search.id),
        label: search.name,
      })),
    [savedSearchesQuery.data]
  )
  // A log alert counts lines with a fixed threshold: no other aggregation,
  // no learned baseline, no per-series split. Keep hidden fields consistent
  // so a switch back and forth never submits a combination the server
  // refuses.
  // The metric settings are kept aside while the log signal is shown and
  // restored when the user returns to a metric.
  const stashedMetricFields = useRef<SignalFields<
    AlertFormData['aggregation']
  > | null>(restoredStash)
  useEffect(() => {
    const values = form.getValues()
    const { apply, stashed } = switchSignal(
      family,
      {
        aggregation: values.aggregation,
        detection_kind: values.detection_kind,
        group_by: values.group_by,
        label_filters: values.label_filters,
        dynamic_alerts: values.dynamic_alerts,
      },
      stashedMetricFields.current
    )
    stashedMetricFields.current = stashed
    if (!apply) return
    form.setValue(
      'aggregation',
      apply.aggregation as AlertFormData['aggregation']
    )
    form.setValue('detection_kind', apply.detection_kind)
    form.setValue('group_by', apply.group_by)
    form.setValue('label_filters', apply.label_filters)
    form.setValue('dynamic_alerts', apply.dynamic_alerts)
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [family])
  const isAnomaly = detectionKind === 'anomaly'
  const groupBy = useWatch({ control: form.control, name: 'group_by' })
  const dynamicAlerts = useWatch({
    control: form.control,
    name: 'dynamic_alerts',
  })
  const maxSeries = useWatch({ control: form.control, name: 'max_series' })
  const hasGroupBy = groupBy.length > 0
  const labelFilters = useWatch({
    control: form.control,
    name: 'label_filters',
  })
  const aggregation = useWatch({
    control: form.control,
    name: 'aggregation',
  })
  const windowSecs = useWatch({ control: form.control, name: 'window_secs' })
  const algorithm = useWatch({ control: form.control, name: 'algorithm' })
  const deviations = useWatch({ control: form.control, name: 'deviations' })
  const direction = useWatch({ control: form.control, name: 'direction' })
  const seasonality = useWatch({ control: form.control, name: 'seasonality' })
  const watchedSeverity = useWatch({ control: form.control, name: 'severity' })
  const alarmsBasePath = '/monitoring/alarms'

  // "Scope" (label filters + break-down/per-series settings) is the least
  // commonly needed section — most alerts just watch the whole metric — so it
  // starts collapsed. It starts OPEN when editing a rule that already has
  // something configured there, so nobody loses sight of their own settings.
  // Computed once at mount (not reactive) so opening/closing it afterward
  // isn't fought by a value the user is actively changing.
  const [scopeOpen, setScopeOpen] = useState(
    () =>
      defaultValues.label_filters.length > 0 ||
      defaultValues.group_by.length > 0
  )
  const scopeSummary = useMemo(() => {
    const parts: string[] = []
    if (labelFilters.length > 0) {
      parts.push(
        `${labelFilters.length} filter${labelFilters.length === 1 ? '' : 's'}`
      )
    }
    if (hasGroupBy) parts.push(`by ${groupBy.join(', ')}`)
    if (dynamicAlerts) parts.push('per series')
    return parts.length > 0 ? parts.join(' · ') : 'Whole metric'
  }, [labelFilters, hasGroupBy, groupBy, dynamicAlerts])
  // Full per-series snapshot (firing AND ok) for a dynamic rule, decoded from
  // the persisted `series_states` column and keyed by the human-readable series
  // label. Firing series sort first, then by breach magnitude, so the most
  // urgent rows lead.
  const seriesEntries = useMemo(
    () =>
      Object.entries(existing?.series_states ?? {})
        .map(([label, s]) => ({ label, ...s }))
        .sort((a, b) => {
          const af = a.state === 'firing' ? 0 : 1
          const bf = b.state === 'firing' ? 0 : 1
          return af - bf || Math.abs(b.value) - Math.abs(a.value)
        }),
    [existing]
  )

  // Per-series alerting needs a group_by to split the metric into series. The
  // "Alert per series" toggle only renders while a group_by is set, so if the
  // user clears every break-down key, reset the now-meaningless flag rather than
  // carrying a stale `true` into submit. (Anomaly + dynamic is now supported, so
  // detector kind no longer gates this.)
  useEffect(() => {
    if (dynamicAlerts && !hasGroupBy) {
      form.setValue('dynamic_alerts', false)
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [hasGroupBy, dynamicAlerts])

  // Same mount-once-open logic as `scopeOpen`: don't hide a non-default
  // algorithm/seasonality the user already configured behind a collapsed
  // "Advanced" section when they open the form to edit this rule.
  const [anomalyAdvancedOpen, setAnomalyAdvancedOpen] = useState(
    () =>
      defaultValues.algorithm !== 'robust' ||
      defaultValues.seasonality !== 'none'
  )

  // History/eligibility for anomaly rules: a metric needs enough past data for a
  // trustworthy baseline, otherwise the rule sits at "unknown" and never alerts.
  // Bounds are memoised once so the query key is stable (no refetch loop).
  const [historyRange] = useState(() => {
    const now = Date.now()
    return {
      start: new Date(now - 90 * 86_400_000).toISOString(),
      end: new Date(now).toISOString(),
    }
  })
  const historyQuery = useQuery({
    ...queryMetricsOptions({
      query: {
        project_id: project.id,
        metric_name: watchedMetric,
        aggregation: 'count',
        bucket_interval: '1d',
        start_time: historyRange.start,
        end_time: historyRange.end,
      },
    }),
    enabled: isAnomaly && family === 'metric' && !!watchedMetric,
  })
  const historyDays = useMemo(() => {
    const buckets = historyQuery.data?.data ?? []
    if (!buckets.length) return 0
    const earliest = Math.min(
      ...buckets.map((b) => new Date(b.bucket).getTime())
    )
    return Math.max(
      0,
      Math.round((new Date(historyRange.end).getTime() - earliest) / 86_400_000)
    )
  }, [historyQuery.data, historyRange.end])
  const enoughHistory = historyDays >= ANOMALY_MIN_HISTORY_DAYS

  // Bounds for the label-filter autocomplete — mirrors LabelFilterBuilder's own
  // "last 24h" observed-attributes window. Computed once via the `useState`
  // lazy-initializer form (not `useMemo`) so reading the current time happens
  // during mount, not on every render pass, keeping the query key stable.
  const [labelFilterRange] = useState(() => {
    const now = Date.now()
    return {
      start: new Date(now - 24 * 60 * 60 * 1000).toISOString(),
      end: new Date(now).toISOString(),
    }
  })

  const createMutation = useMutation({
    ...createAlertMutation(),
    meta: { errorTitle: 'Failed to create alert rule' },
    onSuccess: () => {
      toast.success('Alert rule created')
      clearFormDraft(draftKey)
      clearFormDraft(stashKey)
      queryClient.invalidateQueries({
        predicate: (query) =>
          (query.queryKey[0] as Record<string, unknown>)?._id === 'listAlerts',
      })
      navigate(listPath, { replace: returnedFromSetup })
    },
  })

  const updateMutation = useMutation({
    ...updateAlertMutation(),
    meta: { errorTitle: 'Failed to update alert rule' },
    onSuccess: () => {
      toast.success('Alert rule updated')
      clearFormDraft(draftKey)
      clearFormDraft(stashKey)
      queryClient.invalidateQueries({
        predicate: (query) => {
          const key = (query.queryKey[0] as Record<string, unknown>)?._id
          return key === 'listAlerts' || key === 'getAlert'
        },
      })
      goBack()
    },
  })

  const isMutating = createMutation.isPending || updateMutation.isPending

  const onSubmit = (data: AlertFormData) => {
    // Build the typed `detection_config` variant the user chose. The Zod enums
    // guarantee the string fields are valid literals, so the narrowing casts are
    // sound, and the backend re-validates the final config.
    const detection_config =
      data.detection_kind === 'anomaly'
        ? {
            kind: 'anomaly' as const,
            algorithm: data.algorithm as AnomalyAlgorithm,
            deviations: data.deviations,
            direction: data.direction as Direction,
            seasonality: data.seasonality as Seasonality,
          }
        : {
            kind: 'static' as const,
            comparator: data.comparator as Comparator,
            threshold: data.threshold,
          }
    const label_filters = labelFiltersToTuples(data.label_filters)
    // Defensive re-derivation, not just a UI nicety: dynamic_alerts only means
    // anything with a group_by set, so never submit it true otherwise even if a
    // stale toggle value slipped through. (Detector kind no longer matters — the
    // backend now supports per-series anomaly detection too.)
    const dynamic_alerts = data.dynamic_alerts && data.group_by.length > 0
    const source = sourceOfForm(data)
    // A log or analytics rule's metric name is the server's own label.
    const metric_name = data.signal === 'metric' ? data.metric_name : undefined
    if (isEditing) {
      updateMutation.mutate({
        path: { id },
        query: { project_id: project.id },
        body: {
          name: data.name,
          source,
          metric_name,
          aggregation: data.aggregation,
          detection_config,
          window_secs: data.window_secs,
          for_duration_secs: data.for_duration_secs,
          severity: data.severity,
          enabled: data.enabled,
          label_filters,
          group_by: data.group_by,
          dynamic_alerts,
          max_series: data.max_series,
          grouped_notification_threshold: data.grouped_notification_threshold,
        },
      })
    } else {
      createMutation.mutate({
        body: {
          project_id: project.id,
          name: data.name,
          source,
          metric_name,
          aggregation: data.aggregation,
          detection_config,
          window_secs: data.window_secs,
          for_duration_secs: data.for_duration_secs,
          severity: data.severity,
          enabled: data.enabled,
          label_filters,
          group_by: data.group_by,
          dynamic_alerts,
          max_series: data.max_series,
          grouped_notification_threshold: data.grouped_notification_threshold,
        },
      })
    }
  }

  return (
    <div className="w-full space-y-6">
      <div className="flex items-center gap-4">
        <Button
          aria-label="Back"
          variant="ghost"
          size="icon"
          onClick={() => goBack()}
        >
          <ArrowLeft className="size-4" />
        </Button>
        <div className="flex flex-1 flex-col gap-1">
          <div className="flex items-center gap-2">
            <PageTitle className="text-lg font-semibold">
              {isEditing ? 'Edit alert' : 'New alert'}
            </PageTitle>
            {existing && (
              <AlertStateBadge
                state={existing.last_state}
                firingSeriesCount={
                  existing.dynamic_alerts
                    ? (existing.firing_series ?? []).length
                    : undefined
                }
              />
            )}
          </div>
          <p className="text-sm text-muted-foreground">
            {isEditing
              ? 'Update the signal, threshold, and notification settings.'
              : 'Fire a notification when a metric, a log search, website visitors or conversions cross a threshold.'}{' '}
            Watches service{' '}
            <span className="font-medium text-foreground">{project.name}</span>{' '}
            only.
          </p>
        </div>
      </div>

      {isEditing && existing?.dynamic_alerts && seriesEntries.length > 0 && (
        <Card>
          <CardHeader>
            <CardTitle className="text-base">
              Series ({seriesEntries.length})
            </CardTitle>
          </CardHeader>
          <CardContent className="space-y-3">
            {existing.last_dropped_series_count > 0 && (
              <div className="flex items-start gap-2 rounded-md border border-amber-500/40 bg-amber-500/10 p-3 text-xs text-amber-700 dark:text-amber-400">
                <AlertTriangle className="mt-0.5 size-4 shrink-0" />
                <span>
                  {existing.last_dropped_series_count} series{' '}
                  {existing.last_dropped_series_count === 1 ? 'was' : 'were'}{' '}
                  dropped by the cardinality cap on the last evaluation —
                  consider raising <strong>Max series to track</strong>.
                </span>
              </div>
            )}
            {/* Every tracked series (firing AND ok), bounded by max_series
                server-side (100 max), so a plain scroll container is enough —
                no separate "N of M" cap note. */}
            <div className="max-h-72 overflow-y-auto rounded-md border border-border/60">
              <Table>
                <TableHeader>
                  <TableRow>
                    <TableHead className="w-[90px]">Status</TableHead>
                    <TableHead>Series</TableHead>
                    <TableHead className="w-[100px] text-right">
                      Value
                    </TableHead>
                    <TableHead className="w-[90px] text-right">Alarm</TableHead>
                  </TableRow>
                </TableHeader>
                <TableBody>
                  {seriesEntries.map((series, i) => {
                    const isFiring = series.state === 'firing'
                    return (
                      <TableRow key={`${series.label}-${i}`}>
                        <TableCell>
                          <span className="flex items-center gap-1.5 text-xs">
                            <span
                              className={cn(
                                'inline-block size-2 shrink-0 rounded-full',
                                isFiring ? 'bg-destructive' : 'bg-emerald-500'
                              )}
                            />
                            {isFiring ? 'Firing' : 'OK'}
                          </span>
                        </TableCell>
                        <TableCell className="font-mono text-xs">
                          {series.label || '(no labels)'}
                        </TableCell>
                        <TableCell className="text-right font-mono text-xs tabular-nums">
                          {formatMetricValue(series.value)}
                        </TableCell>
                        <TableCell className="text-right">
                          {isFiring && series.alarm_id != null ? (
                            <Link
                              to={`${alarmsBasePath}?project_id=${project.id}&alarm_id=${series.alarm_id}`}
                              className="text-xs underline underline-offset-2 hover:no-underline"
                            >
                              View
                            </Link>
                          ) : (
                            <span className="text-xs text-muted-foreground">
                              —
                            </span>
                          )}
                        </TableCell>
                      </TableRow>
                    )
                  })}
                </TableBody>
              </Table>
            </div>
          </CardContent>
        </Card>
      )}

      {isEditing && (
        <DebugChat
          projectId={project.id}
          contextType="alert"
          contextId={id}
          title={
            existing
              ? `Investigate alert: ${existing.name}`
              : 'Investigate alert'
          }
          triggerLabel="Investigate with AI"
          description="Ask AI what this alert means, why it may be firing, and the prioritized steps to act on it."
          startPrompt="Explain what this alert means, why it may be firing, and the prioritized steps to investigate and resolve it."
          projectSlug={project.slug}
          projectName={project.name}
        />
      )}

      {/* A rule created here carries no environment. One that came from a
          deployment's config can be scoped to its environment, which the rule
          response does not say, so an existing rule's coverage is reported
          as depending on the environment. */}
      <NotificationCoverageNotice
        severity={watchedSeverity}
        projectId={project.id}
        environment={metricRuleCoverageEnvironment(existing !== null)}
        source="metric_alert"
        onLeave={() => {
          saveFormDraft(draftKey, form.getValues())
          if (stashedMetricFields.current) {
            saveFormDraft(stashKey, stashedMetricFields.current)
          }
        }}
      />

      <Form {...form}>
        <form onSubmit={form.handleSubmit(onSubmit)} className="space-y-6">
          <Card>
            <CardHeader>
              <CardTitle>Basics</CardTitle>
            </CardHeader>
            <CardContent className="space-y-6">
              <FormField
                control={form.control}
                name="name"
                render={({ field }) => (
                  <FormItem>
                    <FormLabel>Name</FormLabel>
                    <FormControl>
                      <Input
                        placeholder="e.g. API p95 latency too high"
                        {...field}
                      />
                    </FormControl>
                    <FormMessage />
                  </FormItem>
                )}
              />

              <FormField
                control={form.control}
                name="signal"
                render={({ field }) => (
                  <FormItem className="sm:max-w-[280px]">
                    <FormLabel>Watch</FormLabel>
                    <Select onValueChange={field.onChange} value={field.value}>
                      <FormControl>
                        <SelectTrigger>
                          <SelectValue />
                        </SelectTrigger>
                      </FormControl>
                      <SelectContent>
                        <SelectItem value="metric">A metric</SelectItem>
                        <SelectItem value="logs">
                          Log lines matching a saved search
                        </SelectItem>
                        <SelectItem value="visitors">
                          Website visitors
                        </SelectItem>
                        <SelectItem value="conversions">
                          Goal conversions
                        </SelectItem>
                      </SelectContent>
                    </Select>
                    <FormMessage />
                  </FormItem>
                )}
              />

              {isLogs ? (
                <FormField
                  control={form.control}
                  name="saved_search_id"
                  render={({ field }) => (
                    <FormItem className="min-w-0">
                      <FormLabel>Saved search</FormLabel>
                      <FormControl>
                        <SearchableSelect
                          value={field.value != null ? String(field.value) : ''}
                          onValueChange={(value) =>
                            field.onChange(value ? Number(value) : null)
                          }
                          options={savedSearchOptions}
                          placeholder={
                            savedSearchesQuery.isPending
                              ? 'Loading saved searches…'
                              : 'Select a saved search…'
                          }
                          searchPlaceholder="Filter saved searches…"
                          emptyText="No saved searches in this service yet."
                          disabled={savedSearchesQuery.isPending}
                        />
                      </FormControl>
                      {!savedSearchesQuery.isPending &&
                        savedSearchOptions.length === 0 && (
                          <FormDescription>
                            Save a search on the{' '}
                            <Link
                              to={`/logs?project_id=${project.id}`}
                              className="underline underline-offset-2"
                            >
                              logs page
                            </Link>{' '}
                            first, then alert on it.
                          </FormDescription>
                        )}
                      <FormMessage />
                    </FormItem>
                  )}
                />
              ) : signal === 'conversions' ? (
                <FormField
                  control={form.control}
                  name="goal_id"
                  render={({ field }) => (
                    <FormItem className="min-w-0">
                      <FormLabel>Goal</FormLabel>
                      <FormControl>
                        <SearchableSelect
                          value={field.value != null ? String(field.value) : ''}
                          onValueChange={(value) =>
                            field.onChange(value ? Number(value) : null)
                          }
                          options={goalOptions}
                          placeholder={
                            goalsQuery.isPending
                              ? 'Loading goals…'
                              : 'Select a goal…'
                          }
                          searchPlaceholder="Filter goals…"
                          emptyText="No goals in this project yet."
                          disabled={goalsQuery.isPending}
                        />
                      </FormControl>
                      {!goalsQuery.isPending && goalOptions.length === 0 && (
                        <FormDescription>
                          Add a goal on the{' '}
                          <Link
                            to={`/projects/${project.slug}/analytics/overview`}
                            className="underline underline-offset-2"
                          >
                            Analytics overview
                          </Link>{' '}
                          first, then alert on it.
                        </FormDescription>
                      )}
                      <FormMessage />
                    </FormItem>
                  )}
                />
              ) : isAnalytics ? null : (
                <div className="grid gap-4 sm:grid-cols-2">
                  <FormField
                    control={form.control}
                    name="metric_name"
                    render={({ field }) => (
                      <FormItem className="min-w-0">
                        <FormLabel>Metric</FormLabel>
                        <FormControl>
                          <SearchableSelect
                            value={field.value}
                            onValueChange={field.onChange}
                            options={metricOptions}
                            placeholder={
                              namesQuery.isPending
                                ? 'Loading metrics…'
                                : 'Select a metric…'
                            }
                            searchPlaceholder="Filter metrics…"
                            emptyText="No metrics ingested yet."
                            disabled={namesQuery.isPending}
                            className="font-mono text-xs"
                          />
                        </FormControl>
                        <FormMessage />
                      </FormItem>
                    )}
                  />
                  <FormField
                    control={form.control}
                    name="aggregation"
                    render={({ field }) => (
                      <FormItem>
                        <FormLabel>Aggregation</FormLabel>
                        <Select
                          onValueChange={field.onChange}
                          value={field.value}
                        >
                          <FormControl>
                            <SelectTrigger className="font-mono text-xs">
                              <SelectValue />
                            </SelectTrigger>
                          </FormControl>
                          <SelectContent>
                            {AGGREGATIONS.map((a) => (
                              <SelectItem key={a.value} value={a.value}>
                                {a.label}
                              </SelectItem>
                            ))}
                          </SelectContent>
                        </Select>
                        <FormMessage />
                      </FormItem>
                    )}
                  />
                </div>
              )}
            </CardContent>
          </Card>

          {/* Scope: label filters + break-down/per-series settings. Collapsed
              by default — most alerts watch the whole metric and never touch
              this — but starts open when editing a rule that already has
              something configured here (see `scopeOpen`'s initializer). */}
          {family === 'metric' && (
            <Collapsible
              open={scopeOpen}
              onOpenChange={setScopeOpen}
              className="rounded-lg border border-border bg-card"
            >
              <CollapsibleTrigger
                type="button"
                className="flex w-full items-center justify-between gap-2 px-4 py-3 text-left text-sm transition-colors hover:bg-muted/40"
              >
                <span className="flex min-w-0 items-center gap-2">
                  <SlidersHorizontal className="size-4 shrink-0 text-muted-foreground" />
                  <span className="font-medium">Scope</span>
                  <Badge
                    variant="secondary"
                    className="ml-1 shrink-0 font-normal"
                  >
                    {scopeSummary}
                  </Badge>
                </span>
                <ChevronDown
                  className={cn(
                    'size-4 shrink-0 text-muted-foreground transition-transform',
                    scopeOpen && 'rotate-180'
                  )}
                />
              </CollapsibleTrigger>
              <CollapsibleContent className="flex flex-col gap-6 border-t border-border p-4">
                {/* Label filters — scopes this rule to one label value (e.g.
                  endpoint=/checkout) instead of the whole metric. Needs a
                  metric selected first: there's nothing to autocomplete
                  against otherwise, matching MetricsExplorer's gating of the
                  same autocomplete queries. */}
                {watchedMetric ? (
                  <FormField
                    control={form.control}
                    name="label_filters"
                    render={({ field }) => (
                      <FormItem>
                        <FormControl>
                          <LabelFilterBuilder
                            value={field.value}
                            onChange={field.onChange}
                            projectId={project.id}
                            metricName={watchedMetric}
                            fromIso={labelFilterRange.start}
                            toIso={labelFilterRange.end}
                          />
                        </FormControl>
                        <FormDescription>
                          Scope this alert to a specific label value instead of
                          the whole metric. Leave empty to alert on the full
                          aggregate.
                        </FormDescription>
                      </FormItem>
                    )}
                  />
                ) : (
                  <p className="text-xs text-muted-foreground">
                    Pick a metric above to optionally scope this alert to a
                    specific label value.
                  </p>
                )}

                {/* Group by / Alert per series (ADR-026 Phase 3/4) — pick up to 2
                  label keys to break the metric into per-series alarms instead
                  of one aggregate alarm. Same metric gating as label filters:
                  there's nothing to autocomplete without a metric. */}
                {watchedMetric && (
                  <div className="flex flex-col gap-4 border-t border-border/60 pt-6">
                    <FormField
                      control={form.control}
                      name="group_by"
                      render={({ field }) => (
                        <FormItem>
                          <FormControl>
                            <GroupByBuilder
                              value={field.value}
                              onChange={field.onChange}
                              projectId={project.id}
                              metricName={watchedMetric}
                              fromIso={labelFilterRange.start}
                              toIso={labelFilterRange.end}
                              cardinalityHint={`only the top ${maxSeries} series are tracked once "Alert per series" is on; the rest are dropped for that evaluation tick.`}
                            />
                          </FormControl>
                          <FormDescription>
                            Break this alert down by label so it can fire
                            independently per series (e.g. one alarm per{' '}
                            <span className="font-mono">endpoint</span>) instead
                            of a single aggregate alarm.
                          </FormDescription>
                        </FormItem>
                      )}
                    />

                    {hasGroupBy && (
                      <FormField
                        control={form.control}
                        name="dynamic_alerts"
                        render={({ field }) => (
                          <FormItem className="flex flex-row items-center justify-between gap-4 rounded-md border border-border/60 p-3">
                            <div className="space-y-0.5">
                              <FormLabel>Alert per series</FormLabel>
                              <FormDescription>
                                Fire one independent alarm per breaching{' '}
                                {groupBy.join('/')} instead of a single alarm
                                for the whole metric.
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
                    )}

                    {hasGroupBy && dynamicAlerts && (
                      <div className="grid gap-4 sm:grid-cols-2">
                        <FormField
                          control={form.control}
                          name="max_series"
                          render={({ field }) => (
                            <FormItem>
                              <FormLabel>Max series to track</FormLabel>
                              <FormControl>
                                <NumberInput
                                  min={1}
                                  max={100}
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
                                Cardinality cap (1–100). Only the top series by
                                breach magnitude are tracked each tick; the rest
                                are dropped rather than creating unbounded
                                alarms.
                              </FormDescription>
                              <FormMessage />
                            </FormItem>
                          )}
                        />
                        <FormField
                          control={form.control}
                          name="grouped_notification_threshold"
                          render={({ field }) => (
                            <FormItem>
                              <FormLabel>
                                Notification grouping threshold
                              </FormLabel>
                              <FormControl>
                                <NumberInput
                                  min={1}
                                  max={1000}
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
                                When more than this many series fire in the same
                                tick, you&apos;ll get one combined notification
                                instead of one per series.
                              </FormDescription>
                              <FormMessage />
                            </FormItem>
                          )}
                        />
                      </div>
                    )}
                  </div>
                )}
              </CollapsibleContent>
            </Collapsible>
          )}

          <Card>
            <CardHeader>
              <CardTitle>Detection</CardTitle>
            </CardHeader>
            <CardContent className="space-y-6">
              {/* Detector type. A log alert is always a fixed threshold. */}
              {!isLogs && (
                <FormField
                  control={form.control}
                  name="detection_kind"
                  render={({ field }) => (
                    <FormItem className="sm:max-w-[280px]">
                      <FormLabel>Detection</FormLabel>
                      <Select
                        onValueChange={field.onChange}
                        value={field.value}
                      >
                        <FormControl>
                          <SelectTrigger>
                            <SelectValue />
                          </SelectTrigger>
                        </FormControl>
                        <SelectContent>
                          {DETECTION_KINDS.map((d) => (
                            <SelectItem key={d.value} value={d.value}>
                              {d.label}
                            </SelectItem>
                          ))}
                        </SelectContent>
                      </Select>
                      <FormDescription>
                        {detectionKind === 'anomaly'
                          ? 'Learns a baseline band from history and fires when the metric deviates from it — no fixed number to pick.'
                          : 'Fires when the aggregated value crosses a fixed threshold.'}
                      </FormDescription>
                    </FormItem>
                  )}
                />
              )}

              {detectionKind === 'anomaly' ? (
                <>
                  {/* History / eligibility — anomaly rules are silently inert
                      until the metric has enough past data to baseline. */}
                  {family === 'metric' &&
                    watchedMetric &&
                    !historyQuery.isPending &&
                    (enoughHistory ? (
                      <div className="flex items-start gap-2 rounded-md border border-border/60 bg-muted/30 p-3 text-xs text-muted-foreground">
                        <CheckCircle2 className="mt-0.5 size-4 shrink-0 text-emerald-500" />
                        <span>
                          ~{historyDays} days of history available — enough to
                          baseline this metric.
                        </span>
                      </div>
                    ) : (
                      <div className="flex items-start gap-2 rounded-md border border-amber-500/40 bg-amber-500/10 p-3 text-xs text-amber-700 dark:text-amber-400">
                        <AlertTriangle className="mt-0.5 size-4 shrink-0" />
                        <span>
                          Only ~{historyDays} day{historyDays === 1 ? '' : 's'}{' '}
                          of history for this metric. Anomaly detection needs
                          about {ANOMALY_MIN_HISTORY_DAYS} days to learn a
                          baseline — until then this rule stays{' '}
                          <strong>“unknown”</strong> and won&apos;t alert. You
                          can still save it; it starts working as history
                          accrues.
                        </span>
                      </div>
                    ))}

                  {/* Primary anomaly controls: sensitivity + direction. */}
                  <div className="grid gap-4 sm:grid-cols-2">
                    <FormField
                      control={form.control}
                      name="deviations"
                      render={({ field }) => {
                        const preset = presetForDeviations(field.value)
                        return (
                          <FormItem>
                            <FormLabel>Sensitivity</FormLabel>
                            <Select
                              value={preset}
                              onValueChange={(v) => {
                                const p = SENSITIVITY_PRESETS.find(
                                  (x) => x.value === v
                                )
                                // 'custom' keeps the value + reveals the σ input.
                                if (p) field.onChange(p.deviations)
                              }}
                            >
                              <FormControl>
                                <SelectTrigger>
                                  <SelectValue />
                                </SelectTrigger>
                              </FormControl>
                              <SelectContent>
                                {SENSITIVITY_PRESETS.map((p) => (
                                  <SelectItem key={p.value} value={p.value}>
                                    {p.label}
                                  </SelectItem>
                                ))}
                                <SelectItem value="custom">Custom…</SelectItem>
                              </SelectContent>
                            </Select>
                            {preset === 'custom' && (
                              <FormControl>
                                <NumberInput
                                  step="0.1"
                                  min={0}
                                  value={field.value}
                                  onValueChange={(value) =>
                                    field.onChange(value ?? Number.NaN)
                                  }
                                />
                              </FormControl>
                            )}
                            <FormDescription>
                              How far from normal counts as an anomaly. Higher =
                              more alerts.
                            </FormDescription>
                            <FormMessage />
                          </FormItem>
                        )
                      }}
                    />
                    <FormField
                      control={form.control}
                      name="direction"
                      render={({ field }) => (
                        <FormItem>
                          <FormLabel>Direction</FormLabel>
                          <Select
                            onValueChange={field.onChange}
                            value={field.value}
                          >
                            <FormControl>
                              <SelectTrigger>
                                <SelectValue />
                              </SelectTrigger>
                            </FormControl>
                            <SelectContent>
                              {DIRECTIONS.map((d) => (
                                <SelectItem key={d.value} value={d.value}>
                                  {d.label}
                                </SelectItem>
                              ))}
                            </SelectContent>
                          </Select>
                          <FormMessage />
                        </FormItem>
                      )}
                    />
                  </div>

                  {/* Advanced: algorithm + seasonality (sensible defaults). */}
                  <Collapsible
                    open={anomalyAdvancedOpen}
                    onOpenChange={setAnomalyAdvancedOpen}
                    className="rounded-md border border-border/60"
                  >
                    <CollapsibleTrigger
                      type="button"
                      className="flex w-full items-center justify-between gap-2 px-3 py-2 text-left text-sm font-medium text-muted-foreground transition-colors hover:bg-muted/40"
                    >
                      Advanced
                      <ChevronDown
                        className={cn(
                          'size-4 shrink-0 transition-transform',
                          anomalyAdvancedOpen && 'rotate-180'
                        )}
                      />
                    </CollapsibleTrigger>
                    <CollapsibleContent className="border-t border-border/60 p-3">
                      <div className="grid gap-4 sm:grid-cols-2">
                        <FormField
                          control={form.control}
                          name="algorithm"
                          render={({ field }) => (
                            <FormItem>
                              <FormLabel>Algorithm</FormLabel>
                              <Select
                                onValueChange={field.onChange}
                                value={field.value}
                              >
                                <FormControl>
                                  <SelectTrigger>
                                    <SelectValue />
                                  </SelectTrigger>
                                </FormControl>
                                <SelectContent>
                                  {ANOMALY_ALGORITHMS.map((a) => (
                                    <SelectItem key={a.value} value={a.value}>
                                      {a.label}
                                    </SelectItem>
                                  ))}
                                </SelectContent>
                              </Select>
                              <FormMessage />
                            </FormItem>
                          )}
                        />
                        <FormField
                          control={form.control}
                          name="seasonality"
                          render={({ field }) => (
                            <FormItem>
                              <FormLabel>Seasonality</FormLabel>
                              <Select
                                onValueChange={field.onChange}
                                value={field.value}
                              >
                                <FormControl>
                                  <SelectTrigger>
                                    <SelectValue />
                                  </SelectTrigger>
                                </FormControl>
                                <SelectContent>
                                  {SEASONALITIES.map((s) => (
                                    <SelectItem key={s.value} value={s.value}>
                                      {s.label}
                                    </SelectItem>
                                  ))}
                                </SelectContent>
                              </Select>
                              <FormDescription>
                                Compare like-for-like times (e.g. weekly = same
                                weekday &amp; hour). Needs more history.
                              </FormDescription>
                              <FormMessage />
                            </FormItem>
                          )}
                        />
                      </div>
                    </CollapsibleContent>
                  </Collapsible>

                  {/* "Would this have fired?" — only meaningful with a metric. */}
                  {family === 'metric' && watchedMetric && (
                    <AnomalyBacktest
                      projectId={project.id}
                      metricName={watchedMetric}
                      aggregation={aggregation}
                      windowSecs={windowSecs}
                      detectionConfig={{
                        kind: 'anomaly',
                        algorithm: algorithm as AnomalyAlgorithm,
                        deviations,
                        direction: direction as Direction,
                        seasonality: seasonality as Seasonality,
                      }}
                    />
                  )}
                </>
              ) : (
                /* Static: comparator + threshold */
                <div className="grid gap-4 sm:grid-cols-2">
                  <FormField
                    control={form.control}
                    name="comparator"
                    render={({ field }) => (
                      <FormItem>
                        <FormLabel>Comparator</FormLabel>
                        <Select
                          onValueChange={field.onChange}
                          value={field.value}
                        >
                          <FormControl>
                            <SelectTrigger>
                              <SelectValue />
                            </SelectTrigger>
                          </FormControl>
                          <SelectContent>
                            {COMPARATORS.map((c) => (
                              <SelectItem key={c.value} value={c.value}>
                                {c.label}
                              </SelectItem>
                            ))}
                          </SelectContent>
                        </Select>
                        <FormMessage />
                      </FormItem>
                    )}
                  />
                  <FormField
                    control={form.control}
                    name="threshold"
                    render={({ field }) => (
                      <FormItem>
                        <FormLabel>
                          {isAnalytics
                            ? `Threshold (${signal === 'conversions' ? 'conversions' : 'visitors'} per window)`
                            : 'Threshold'}
                        </FormLabel>
                        <FormControl>
                          <NumberInput
                            step="any"
                            name={field.name}
                            ref={field.ref}
                            onBlur={field.onBlur}
                            value={field.value}
                            onValueChange={(value) =>
                              field.onChange(value ?? Number.NaN)
                            }
                          />
                        </FormControl>
                        <FormMessage />
                      </FormItem>
                    )}
                  />
                </div>
              )}
            </CardContent>
          </Card>

          <Card>
            <CardHeader>
              <CardTitle>Timing &amp; notifications</CardTitle>
            </CardHeader>
            <CardContent className="space-y-6">
              {/* Timing: window + for-duration */}
              <div className="grid gap-4 sm:grid-cols-2">
                <FormField
                  control={form.control}
                  name="window_secs"
                  render={({ field }) => (
                    <FormItem>
                      <FormLabel>Evaluation window (seconds)</FormLabel>
                      <FormControl>
                        <NumberInput
                          min={
                            isAnalytics ? ANALYTICS_ALERT_MIN_WINDOW_SECS : 1
                          }
                          max={
                            isLogs
                              ? LOG_ALERT_MAX_WINDOW_SECS
                              : isAnalytics
                                ? ANALYTICS_ALERT_MAX_WINDOW_SECS
                                : undefined
                          }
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
                        {isLogs
                          ? `Matching lines are counted over this trailing window each evaluation (at most ${LOG_ALERT_MAX_WINDOW_SECS}).`
                          : isAnalytics
                            ? `Distinct ${signal === 'conversions' ? 'converted visitors' : 'visitors'} are counted over this trailing window each evaluation (${ANALYTICS_ALERT_MIN_WINDOW_SECS}–${ANALYTICS_ALERT_MAX_WINDOW_SECS}).`
                            : 'The metric is aggregated over this trailing window each evaluation (e.g. 300 = last 5 minutes).'}
                      </FormDescription>
                      <FormMessage />
                    </FormItem>
                  )}
                />
                <FormField
                  control={form.control}
                  name="for_duration_secs"
                  render={({ field }) => (
                    <FormItem>
                      <FormLabel>For duration (seconds)</FormLabel>
                      <FormControl>
                        <NumberInput
                          min={1}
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
                        The breach must persist this long before the alert
                        fires, to avoid flapping.
                      </FormDescription>
                      <FormMessage />
                    </FormItem>
                  )}
                />
              </div>

              {/* Severity */}
              <FormField
                control={form.control}
                name="severity"
                render={({ field }) => (
                  <FormItem className="sm:max-w-[240px]">
                    <FormLabel>Severity</FormLabel>
                    <Select onValueChange={field.onChange} value={field.value}>
                      <FormControl>
                        <SelectTrigger>
                          <SelectValue />
                        </SelectTrigger>
                      </FormControl>
                      <SelectContent>
                        {SEVERITIES.map((s) => (
                          <SelectItem key={s.value} value={s.value}>
                            {s.label}
                          </SelectItem>
                        ))}
                      </SelectContent>
                    </Select>
                    <FormDescription>
                      Maps to the notification severity. Alerts are delivered
                      through notification routes, which apply to all services;
                      routes match on this severity.
                    </FormDescription>
                    <FormMessage />
                  </FormItem>
                )}
              />

              {/* Enabled toggle */}
              <FormField
                control={form.control}
                name="enabled"
                render={({ field }) => (
                  <FormItem className="flex flex-row items-center justify-between rounded-md border border-border/60 p-3">
                    <div className="space-y-0.5">
                      <FormLabel>Enabled</FormLabel>
                      <FormDescription>
                        Only enabled rules are evaluated by the background
                        evaluator.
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
            </CardContent>
          </Card>

          <div className="flex items-center gap-3 border-t pt-4">
            <Button type="submit" disabled={isMutating}>
              {isMutating
                ? 'Saving…'
                : isEditing
                  ? 'Save changes'
                  : 'Create alert'}
            </Button>
            <Button type="button" variant="outline" onClick={() => goBack()}>
              Cancel
            </Button>
          </div>
        </form>
      </Form>
    </div>
  )
}

/**
 * Loads the edited rule (if any), then mounts {@link AlertFormBody} with a `key`
 * so the form is constructed once with the resolved values — never initialized
 * empty and reset, which would drop changed Radix `Select` values.
 */
export default function MetricAlertForm({ project }: MetricAlertFormProps) {
  const { alertId } = useParams()
  const isEditing = !!alertId
  const id = Number(alertId)

  const existingQuery = useQuery({
    ...getAlertOptions({ path: { id }, query: { project_id: project.id } }),
    enabled: isEditing && Number.isFinite(id),
  })

  if (isEditing && existingQuery.isPending) {
    return (
      <div className="w-full space-y-6">
        <div className="flex items-center gap-4">
          <Skeleton className="size-9" />
          <Skeleton className="h-8 w-48" />
        </div>
        <Skeleton className="h-[500px] w-full" />
      </div>
    )
  }

  return (
    <AlertFormBody
      key={isEditing ? `edit-${id}` : 'new'}
      project={project}
      isEditing={isEditing}
      id={id}
      existing={existingQuery.data ?? null}
    />
  )
}
