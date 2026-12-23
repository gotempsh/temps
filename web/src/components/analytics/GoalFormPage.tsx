// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { zodResolver } from '@hookform/resolvers/zod'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { ArrowLeft } from 'lucide-react'
import { useForm, useWatch } from 'react-hook-form'
import { useParams } from 'react-router'
import { PageHeader } from '@temps-sdk/ds'
import { toast } from 'sonner'
import {
  createAnalyticsGoalMutation,
  getAnalyticsGoalOptions,
  updateAnalyticsGoalMutation,
} from '@/api/client/@tanstack/react-query.gen'
import type { AnalyticsGoal, ProjectResponse } from '@/api/client/types.gen'
import { Button } from '@/components/ui/button'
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
import { RadioGroup, RadioGroupItem } from '@/components/ui/radio-group'
import { ReadFailure } from '@/components/ui/read-failure'
import { Skeleton } from '@/components/ui/skeleton'
import { useGoBack } from '@/hooks/useGoBack'
import { problemDetail } from '@/lib/api-problem'
import { conversionsHref } from '@/lib/analytics-links'
import {
  EMPTY_CONVERSION_FORM,
  conversionFormSchema,
  formValuesToInput,
  goalToFormValues,
  type ConversionFormValues,
} from '@/lib/conversions'

/** Every query a goal's definition feeds. */
const GOAL_QUERIES = [
  'listAnalyticsGoals',
  'getAnalyticsGoal',
  'getAnalyticsGoalStats',
  'getAnalyticsGoalBreakdown',
] as const

/** `analytics/conversions/new` and `analytics/conversions/:goalId/edit` */
export function GoalFormPage({ project }: { project: ProjectResponse }) {
  const { goalId: rawId } = useParams<{ goalId?: string }>()
  const editing = rawId !== undefined
  const goalId = Number(rawId)
  const valid = !editing || (Number.isSafeInteger(goalId) && goalId > 0)
  const queryClient = useQueryClient()
  const list = conversionsHref(project.slug)
  const goBack = useGoBack(list)
  const goal = useQuery({
    ...getAnalyticsGoalOptions({
      path: { project_id: project.id, goal_id: goalId },
    }),
    enabled: editing && valid,
    // The form is filled from the goal once.
    refetchOnWindowFocus: false,
  })
  const saved = async () => {
    await Promise.all(
      GOAL_QUERIES.map((id) =>
        queryClient.invalidateQueries({ queryKey: [{ _id: id }] })
      )
    )
    // Back where the goal was added from (the overview or Conversions).
    goBack()
  }

  const title = editing
    ? goal.data
      ? `Edit ${goal.data.name}`
      : 'Edit conversion'
    : 'Add a conversion'
  let body: React.ReactNode
  if (!valid || (goal.error && !goal.data)) {
    body = (
      <ReadFailure
        resource="Conversion"
        error={goal.error ?? { status: 404, detail: `No conversion ${rawId}` }}
        onRetry={() => void goal.refetch()}
        retrying={goal.isFetching}
        embedded
      />
    )
  } else if (editing && !goal.data) {
    body = (
      <div className="space-y-4" aria-busy>
        <Skeleton className="h-10 w-full" />
        <Skeleton className="h-20 w-full" />
        <Skeleton className="h-10 w-full" />
      </div>
    )
  } else {
    body = (
      <ConversionForm
        projectId={project.id}
        goal={goal.data ?? null}
        onCancel={goBack}
        onSaved={saved}
      />
    )
  }
  return (
    <div className="w-full min-w-0 space-y-6">
      <PageHeader
        headingLevel="h2"
        title={title}
        actions={
          <Button variant="ghost" size="sm" onClick={goBack}>
            <ArrowLeft className="mr-2 size-4" aria-hidden="true" />
            Conversions
          </Button>
        }
      />
      {body}
    </div>
  )
}

/**
 * A conversion goal's definition. Mounted once the goal is loaded, so the
 * form starts from it. Applies to events already recorded too.
 */
export function ConversionForm({
  projectId,
  goal,
  onCancel,
  onSaved,
}: {
  projectId: number
  goal: AnalyticsGoal | null
  onCancel: () => void
  onSaved: () => Promise<unknown>
}) {
  const form = useForm<ConversionFormValues>({
    resolver: zodResolver(conversionFormSchema),
    defaultValues: goal ? goalToFormValues(goal) : EMPTY_CONVERSION_FORM,
  })

  const onSuccess = async (saved: AnalyticsGoal) => {
    toast.success(`Conversion "${saved.name}" saved`)
    await onSaved()
  }
  const onError = (error: unknown) =>
    toast.error(problemDetail(error, 'Could not save the conversion'))
  const create = useMutation({
    ...createAnalyticsGoalMutation(),
    onSuccess,
    onError,
  })
  const update = useMutation({
    ...updateAnalyticsGoalMutation(),
    onSuccess,
    onError,
  })
  const kind = useWatch({ control: form.control, name: 'kind' })

  const submit = form.handleSubmit((values) => {
    const body = formValuesToInput(values, goal ?? undefined)
    if (goal) {
      update.mutate({
        path: { project_id: projectId, goal_id: goal.id },
        body,
      })
    } else {
      create.mutate({ path: { project_id: projectId }, body })
    }
  })

  return (
    <Form {...form}>
      <form onSubmit={submit} className="space-y-6">
        <FormField
          control={form.control}
          name="name"
          render={({ field }) => (
            <FormItem>
              <FormLabel>Name</FormLabel>
              <FormControl>
                <Input placeholder="Signup" {...field} />
              </FormControl>
              <FormMessage />
            </FormItem>
          )}
        />
        <FormField
          control={form.control}
          name="kind"
          render={({ field }) => (
            <FormItem>
              <FormLabel>Counts when a visitor</FormLabel>
              <FormControl>
                <RadioGroup
                  value={field.value}
                  onValueChange={field.onChange}
                  className="grid grid-cols-1 gap-2 sm:grid-cols-2"
                >
                  <KindCard
                    value="event"
                    title="Triggers an event"
                    example="signup, purchase, outbound_click"
                  />
                  <KindCard
                    value="page"
                    title="Visits a page"
                    example="/thank-you or /docs/*"
                  />
                </RadioGroup>
              </FormControl>
            </FormItem>
          )}
        />
        {kind === 'event' ? (
          <>
            <FormField
              control={form.control}
              name="eventName"
              render={({ field }) => (
                <FormItem>
                  <FormLabel>Event name</FormLabel>
                  <FormControl>
                    <Input placeholder="signup" {...field} />
                  </FormControl>
                  <FormDescription>
                    The name passed to <code>track()</code>, or a built-in event
                    such as <code>file_download</code>.
                  </FormDescription>
                  <FormMessage />
                </FormItem>
              )}
            />
            <div className="grid grid-cols-1 gap-2 sm:grid-cols-2">
              <FormField
                control={form.control}
                name="propertyKey"
                render={({ field }) => (
                  <FormItem>
                    <FormLabel>Only when property (optional)</FormLabel>
                    <FormControl>
                      <Input placeholder="plan" {...field} />
                    </FormControl>
                    <FormMessage />
                  </FormItem>
                )}
              />
              <FormField
                control={form.control}
                name="propertyValue"
                render={({ field }) => (
                  <FormItem>
                    <FormLabel>equals</FormLabel>
                    <FormControl>
                      <Input placeholder="pro" {...field} />
                    </FormControl>
                    <FormMessage />
                  </FormItem>
                )}
              />
            </div>
            <div className="grid grid-cols-1 gap-2 sm:grid-cols-[1fr_120px]">
              <FormField
                control={form.control}
                name="revenueProperty"
                render={({ field }) => (
                  <FormItem>
                    <FormLabel>Revenue property (optional)</FormLabel>
                    <FormControl>
                      <Input placeholder="amount" {...field} />
                    </FormControl>
                    <FormDescription>
                      An event property holding a number, e.g.{' '}
                      <code>{"track('purchase', { amount: 49 })"}</code>.
                    </FormDescription>
                    <FormMessage />
                  </FormItem>
                )}
              />
              <FormField
                control={form.control}
                name="revenueCurrency"
                render={({ field }) => (
                  <FormItem>
                    <FormLabel>Currency</FormLabel>
                    <FormControl>
                      <Input placeholder="EUR" maxLength={3} {...field} />
                    </FormControl>
                    <FormMessage />
                  </FormItem>
                )}
              />
            </div>
          </>
        ) : (
          <FormField
            control={form.control}
            name="pagePath"
            render={({ field }) => (
              <FormItem>
                <FormLabel>Page path</FormLabel>
                <FormControl>
                  <Input placeholder="/thank-you" {...field} />
                </FormControl>
                <FormDescription>
                  <code>*</code> matches anything, e.g. <code>/blog/*</code>.
                </FormDescription>
                <FormMessage />
              </FormItem>
            )}
          />
        )}
        <div className="flex flex-wrap gap-2">
          <Button type="submit" disabled={create.isPending || update.isPending}>
            {goal ? 'Save' : 'Add conversion'}
          </Button>
          <Button type="button" variant="outline" onClick={onCancel}>
            Cancel
          </Button>
        </div>
      </form>
    </Form>
  )
}

function KindCard({
  value,
  title,
  example,
}: {
  value: string
  title: string
  example: string
}) {
  const id = `conversion-kind-${value}`
  return (
    <label
      htmlFor={id}
      className="flex cursor-pointer items-start gap-3 rounded-md border p-3 has-[[data-state=checked]]:border-primary"
    >
      <RadioGroupItem id={id} value={value} className="mt-0.5" />
      <span>
        <span className="block text-sm font-medium">{title}</span>
        <span className="block text-xs text-muted-foreground">{example}</span>
      </span>
    </label>
  )
}
