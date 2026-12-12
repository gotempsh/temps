// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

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
import { Skeleton } from '@/components/ui/skeleton'
import { Textarea } from '@/components/ui/textarea'

import {
  MAX_PUBLIC_RULES,
  describePublicRule,
  parsePublicPaths,
  publicRuleFormSchema,
  toPublicRuleBody,
  type PublicRuleFormValues,
} from './sandbox-public-access'

interface Props {
  sandboxId: string
  /** Destroyed or shared sandboxes freeze the controls. */
  disabled?: boolean
}

/**
 * Which ports and paths of the sandbox need no preview password or cookie.
 *
 * Everything not listed here stays behind "Who can open previews" above.
 * This is how a caller that cannot hold a cookie or sign in — a provider
 * calling back, a script, another service — reaches a gated sandbox.
 */
export function SandboxPublicAccessCard({ sandboxId, disabled = false }: Props) {
  const queryClient = useQueryClient()
  const state = useQuery(
    sandboxGetPublicAccessOptions({ path: { id: sandboxId } })
  )
  const invalidate = () =>
    queryClient.invalidateQueries({
      queryKey: sandboxGetPublicAccessQueryKey({ path: { id: sandboxId } }),
    })

  const form = useForm<PublicRuleFormValues>({
    resolver: zodResolver(publicRuleFormSchema),
    defaultValues: { port: '', paths: '' },
  })

  const setRule = useMutation({
    ...sandboxSetPublicPortRuleMutation(),
    meta: { errorTitle: 'Could not make that public' },
    onSuccess: () => {
      invalidate()
      form.reset({ port: '', paths: '' })
      toast.success('Public access saved. It applies within 30 seconds.')
    },
  })
  const removeRule = useMutation({
    ...sandboxRemovePublicPortRuleMutation(),
    meta: { errorTitle: 'Could not remove that rule' },
    onSuccess: () => {
      invalidate()
      toast.success('Rule removed. The port is private again within 30 seconds.')
    },
  })

  const rules = state.data?.rules ?? []
  const atLimit = rules.length >= MAX_PUBLIC_RULES
  const declared = state.data?.declared_ports ?? []
  const busy = setRule.isPending || removeRule.isPending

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
          cookie can reach them. Everything else stays private. An allowed
          network list still applies.
        </p>

        {state.isPending && <Skeleton className="h-16 w-full" />}

        {!state.isPending && rules.length === 0 && (
          <p className="rounded-lg border border-dashed p-3 text-xs text-muted-foreground">
            Nothing is public. Add port <span className="font-mono">3000</span>{' '}
            with path <span className="font-mono">/api/hook</span> to let a
            provider post there, or add a port with no paths to open the whole
            app on it.
          </p>
        )}

        {rules.length > 0 && (
          <ul className="divide-y rounded-lg border">
            {rules.map((rule) => (
              <li
                key={rule.port}
                className="flex flex-col gap-2 p-3 @xl:flex-row @xl:items-start @xl:justify-between"
              >
                <div className="min-w-0 space-y-1">
                  <p className="text-sm font-medium">
                    Port {rule.port}
                    <span className="ml-2 text-xs font-normal text-muted-foreground">
                      {describePublicRule(rule.paths)}
                    </span>
                  </p>
                  {rule.public_urls.map((url) => (
                    <p
                      key={url}
                      className="flex items-center gap-1 font-mono text-xs text-muted-foreground [overflow-wrap:anywhere]"
                    >
                      {url}
                      <CopyButton value={url} />
                    </p>
                  ))}
                </div>
                <Button
                  type="button"
                  size="sm"
                  variant="outline"
                  disabled={disabled || busy}
                  title={`Remove the public rule for port ${rule.port}`}
                  onClick={() =>
                    removeRule.mutate({
                      path: { id: sandboxId, port: rule.port },
                    })
                  }
                >
                  {removeRule.isPending &&
                  removeRule.variables?.path.port === rule.port ? (
                    <Loader2 className="h-4 w-4 animate-spin" />
                  ) : (
                    <Trash2 className="h-4 w-4" />
                  )}
                  <span className="max-sm:sr-only">Remove</span>
                </Button>
              </li>
            ))}
          </ul>
        )}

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
                        disabled={disabled || atLimit}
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
                        disabled={disabled || atLimit}
                        className="font-mono text-xs"
                      />
                    </FormControl>
                    <FormDescription className="text-xs">
                      One per line. A trailing <span className="font-mono">{'/*'}</span>{' '}
                      covers everything below it. Leave empty to make the whole
                      port public.
                    </FormDescription>
                    <FormMessage />
                  </FormItem>
                )}
              />
            </div>
            {atLimit && (
              <p role="alert" className="text-xs text-destructive">
                At most {MAX_PUBLIC_RULES} ports. Remove one first.
              </p>
            )}
            <div className="flex justify-end">
              <Button
                type="submit"
                size="sm"
                disabled={disabled || atLimit || setRule.isPending}
              >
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
