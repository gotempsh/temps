// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useMemo } from 'react'
import { useForm } from 'react-hook-form'
import { zodResolver } from '@hookform/resolvers/zod'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { DoorOpen, Loader2, Trash2 } from 'lucide-react'
import { toast } from 'sonner'

import {
  sandboxGetPublicAccessOptions,
  sandboxGetPublicAccessQueryKey,
  sandboxRemovePublicPortRuleMutation,
  sandboxSetPublicPortRuleMutation,
} from '@/api/client/@tanstack/react-query.gen'
import type { PublicAccessResponse } from '@/api/client'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { CopyButton } from '@/components/ui/copy-button'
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
import { ReadFailure } from '@/components/ui/read-failure'
import { Skeleton } from '@/components/ui/skeleton'
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@/components/ui/table'
import { Textarea } from '@/components/ui/textarea'
import { problemDetail } from '@/lib/api-problem'

import {
  describePublicRule,
  makePublicRuleFormSchema,
  parsePublicPaths,
  previewAccessFallback,
  toPublicRuleBody,
  type PublicRuleFormValues,
} from './sandbox-public-access'

interface Props {
  sandboxId: string
  /** Destroyed or shared sandboxes freeze the controls. */
  disabled?: boolean
}

const EMPTY_PORTS: number[] = []

/**
 * Which ports and paths of the sandbox need no preview password or cookie.
 *
 * Everything not listed here follows "Who can open previews" above. This is
 * how a caller that cannot hold a cookie or sign in — a provider calling
 * back, a script, another service — reaches a gated sandbox.
 */
export function SandboxPublicAccessCard({
  sandboxId,
  disabled = false,
}: Props) {
  const queryClient = useQueryClient()
  const state = useQuery(
    sandboxGetPublicAccessOptions({ path: { id: sandboxId } })
  )
  const invalidate = () =>
    queryClient.invalidateQueries({
      queryKey: sandboxGetPublicAccessQueryKey({ path: { id: sandboxId } }),
    })

  const declared = state.data?.declared_ports ?? EMPTY_PORTS
  const rulePorts = useMemo(
    () => state.data?.rules.map((rule) => rule.port) ?? EMPTY_PORTS,
    [state.data]
  )
  const schema = useMemo(
    () => makePublicRuleFormSchema({ declaredPorts: declared, rulePorts }),
    [declared, rulePorts]
  )
  const form = useForm<PublicRuleFormValues>({
    resolver: zodResolver(schema),
    defaultValues: { port: '', paths: '' },
  })
  const fallback = previewAccessFallback(state.data?.preview_access)

  const setRule = useMutation({
    ...sandboxSetPublicPortRuleMutation(),
    meta: { errorTitle: 'Could not make that public' },
    onSuccess: () => {
      invalidate()
      // The fields are locked while the save is pending, so what is on
      // screen is still exactly what was saved.
      form.reset({ port: '', paths: '' })
      toast.success('Public access saved. It applies within 30 seconds.')
    },
  })
  const removeRule = useMutation({
    ...sandboxRemovePublicPortRuleMutation(),
    meta: { errorTitle: 'Could not remove that rule' },
    onSuccess: (_data, variables) => {
      invalidate()
      toast.success(
        `Rule removed. Port ${variables.path.port} follows preview access again within 30 seconds.`
      )
    },
  })

  const busy = setRule.isPending || removeRule.isPending
  const locked = disabled || setRule.isPending

  return (
    <Card>
      <CardHeader className="pb-3">
        <CardTitle className="flex items-center gap-2 text-sm font-medium">
          <DoorOpen className="h-4 w-4" />
          Public ports and paths
        </CardTitle>
      </CardHeader>
      <CardContent className="space-y-4">
        <p className="text-xs text-muted-foreground">
          These need no password or sign-in, so a service that cannot hold a
          cookie can reach them. Every other path follows preview access
          {state.data ? ` (now: ${fallback})` : ''}. An allowed network list
          still applies.
        </p>

        <div className="@container rounded-lg border">
          <Table density="compact" aria-label="Public ports and paths">
            <TableHeader>
              <TableRow>
                <TableHead className="w-[90px]">Port</TableHead>
                <TableHead className="hidden @xl:table-cell">Paths</TableHead>
                <TableHead>Public addresses</TableHead>
                <TableHead className="w-[1%]">
                  <span className="sr-only">Actions</span>
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              <PublicRuleRows
                state={state}
                fallback={fallback}
                disabled={disabled || busy}
                removingPort={
                  removeRule.isPending
                    ? removeRule.variables?.path.port
                    : undefined
                }
                onRemove={(port) =>
                  removeRule.mutate({ path: { id: sandboxId, port } })
                }
              />
            </TableBody>
          </Table>
        </div>

        <Form {...form}>
          <form
            className="space-y-3"
            onSubmit={form.handleSubmit((values) =>
              setRule.mutate({
                path: { id: sandboxId },
                body: toPublicRuleBody(
                  Number(values.port),
                  parsePublicPaths(values.paths).paths
                ),
              })
            )}
          >
            <div className="flex flex-col gap-3 sm:flex-row">
              <FormField
                control={form.control}
                name="port"
                render={({ field }) => (
                  <FormItem className="w-full sm:w-[160px]">
                    <FormLabel>Port</FormLabel>
                    <FormControl>
                      <Input
                        {...field}
                        inputMode="numeric"
                        placeholder={declared[0] ? String(declared[0]) : '3000'}
                        disabled={locked}
                        className="font-mono"
                      />
                    </FormControl>
                    {declared.length > 0 && (
                      <FormDescription className="text-xs">
                        Declared: {declared.join(', ')}
                      </FormDescription>
                    )}
                    <FormMessage />
                  </FormItem>
                )}
              />
              <FormField
                control={form.control}
                name="paths"
                render={({ field }) => (
                  <FormItem className="flex-1">
                    <FormLabel>Public paths</FormLabel>
                    <FormControl>
                      <Textarea
                        {...field}
                        rows={3}
                        spellCheck={false}
                        placeholder={'/api/hook\n/api/events/*'}
                        disabled={locked}
                        className="font-mono text-xs"
                      />
                    </FormControl>
                    <FormDescription className="text-xs">
                      One per line. A trailing{' '}
                      <span className="font-mono">{'/*'}</span> covers
                      everything below it. Leave empty to make the whole port
                      public. Saving a port that has a rule replaces its paths.
                    </FormDescription>
                    <FormMessage />
                  </FormItem>
                )}
              />
            </div>
            <div className="flex flex-col items-end gap-2 sm:flex-row sm:items-center sm:justify-end">
              {setRule.isError && (
                <p
                  role="alert"
                  className="text-xs text-destructive [overflow-wrap:anywhere]"
                >
                  {problemDetail(setRule.error, 'The rule was not saved.')}
                </p>
              )}
              <Button type="submit" size="sm" disabled={locked}>
                {setRule.isPending && (
                  <Loader2 className="mr-2 h-4 w-4 animate-spin" />
                )}
                Make public
              </Button>
            </div>
          </form>
        </Form>
      </CardContent>
    </Card>
  )
}

/**
 * The table body in each state the read can be in: loading, failed (with
 * the last rules kept when a refresh failed), empty, or the rules.
 */
function PublicRuleRows({
  state,
  fallback,
  disabled,
  removingPort,
  onRemove,
}: {
  state: {
    data: PublicAccessResponse | undefined
    isPending: boolean
    isError: boolean
    isFetching: boolean
    error: unknown
    refetch: () => unknown
  }
  fallback: string
  disabled: boolean
  removingPort: number | undefined
  onRemove: (port: number) => void
}) {
  if (state.isPending) {
    return (
      <TableRow>
        <TableCell colSpan={4}>
          <Skeleton className="h-10 w-full" />
        </TableCell>
      </TableRow>
    )
  }
  const failure = state.isError && (
    <TableRow>
      <TableCell colSpan={4}>
        <ReadFailure
          resource="Public ports and paths"
          error={state.error}
          cached={state.data !== undefined}
          onRetry={() => void state.refetch()}
          retrying={state.isFetching}
          embedded
        />
      </TableCell>
    </TableRow>
  )
  const rules = state.data?.rules
  if (!rules) return failure || null
  if (rules.length === 0) {
    return (
      <>
        {failure}
        <TableRow>
          <TableCell colSpan={4} className="text-xs text-muted-foreground">
            No public rules: every path follows preview access ({fallback}). Add
            port <span className="font-mono">3000</span> with path{' '}
            <span className="font-mono">/api/hook</span> to let a provider post
            there, or a port with no paths to open the whole app on it.
          </TableCell>
        </TableRow>
      </>
    )
  }
  return (
    <>
      {failure}
      {rules.map((rule) => (
        <TableRow key={rule.port}>
          <TableCell className="align-top font-mono text-sm">
            {rule.port}
            {/* The Paths column is hidden on narrow cards; say it here. */}
            <span className="block font-sans text-xs text-muted-foreground @xl:hidden [overflow-wrap:anywhere]">
              {describePublicRule(rule.paths)}
            </span>
          </TableCell>
          <TableCell className="hidden align-top text-xs text-muted-foreground @xl:table-cell [overflow-wrap:anywhere]">
            {describePublicRule(rule.paths)}
          </TableCell>
          <TableCell className="align-top">
            {rule.public_urls.map((url) => (
              <p
                key={url}
                className="flex items-center gap-1 font-mono text-xs text-muted-foreground [overflow-wrap:anywhere]"
              >
                {url}
                <CopyButton value={url} />
              </p>
            ))}
          </TableCell>
          <TableCell className="align-top">
            <Button
              type="button"
              size="sm"
              variant="outline"
              disabled={disabled}
              title={`Remove the public rule for port ${rule.port}`}
              onClick={() => onRemove(rule.port)}
            >
              {removingPort === rule.port ? (
                <Loader2 className="h-4 w-4 animate-spin" />
              ) : (
                <Trash2 className="h-4 w-4" />
              )}
              <span className="max-sm:sr-only">Remove</span>
            </Button>
          </TableCell>
        </TableRow>
      ))}
    </>
  )
}
