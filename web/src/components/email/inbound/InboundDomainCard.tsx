// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { InboundDomainResponse, UnroutedMailResponse } from '@/api/client'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { ConfirmDeleteDialog } from '@/components/ui/confirm-delete-dialog'
import { CopyButton } from '@/components/ui/copy-button'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import { Input } from '@/components/ui/input'
import { ResponsivePagination } from '@/components/ui/responsive-pagination'
import { Skeleton } from '@/components/ui/skeleton'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { formatDistanceToNow } from 'date-fns'
import {
  AlertCircle,
  EllipsisVertical,
  HeartPulse,
  Loader2,
  RefreshCw,
} from 'lucide-react'
import { zodResolver } from '@hookform/resolvers/zod'
import { useRef, useState } from 'react'
import { useForm } from 'react-hook-form'
import { toast } from 'sonner'
import { z } from 'zod'
import {
  Form,
  FormControl,
  FormDescription,
  FormField,
  FormItem,
  FormLabel,
  FormMessage,
} from '@/components/ui/form'
import { DOMAIN_STATUS_LABEL, domainStatusTone } from './inbound-format'
import {
  fetchUnrouted,
  inboundKeys,
  recheckDomain,
  removeDomain,
  setRetention,
} from './inbound-queries'

const BADGE_VARIANT = {
  ok: 'default',
  warn: 'secondary',
  bad: 'destructive',
  muted: 'outline',
} as const

interface InboundDomainCardProps {
  domain: InboundDomainResponse
  onOpenHealth: () => void
  /**
   * Prefill "Add address" with an address someone already mails. Undefined
   * when the viewer may not add addresses on this domain.
   */
  onCreateAddress?: (inboundDomainId: number, localPart: string) => void
}

function ruleProblemTitle(status: string): string {
  if (status === 'rule_blocked')
    return 'Another rule stops this mail before it reaches Temps'
  if (status === 'active') return 'Some addresses do not receive mail'
  return 'Your rule set needs a change'
}

export function InboundDomainCard({
  domain,
  onOpenHealth,
  onCreateAddress,
}: InboundDomainCardProps) {
  const queryClient = useQueryClient()
  const isAdmin = useIsInstanceAdmin()
  const menuRef = useRef<HTMLButtonElement>(null)
  const [confirmStop, setConfirmStop] = useState(false)
  const tone = domainStatusTone(domain.status)

  const recheck = useMutation({
    mutationFn: () => recheckDomain(domain.id),
    onSuccess: (updated) => {
      void queryClient.invalidateQueries({ queryKey: inboundKeys.all })
      if (updated.status === 'active') {
        toast.success(`${updated.domain} receives mail`)
      } else {
        toast.info('The rule is not in your rule set yet', {
          description: `Add it to “${updated.rule_set_name}”, then check again.`,
        })
      }
    },
    onError: (error: Error) => {
      void queryClient.invalidateQueries({ queryKey: inboundKeys.all })
      toast.error('Check failed', { description: error.message })
    },
  })
  const stop = useMutation({
    mutationFn: () => removeDomain(domain.id),
    onSuccess: (result) => {
      void queryClient.invalidateQueries({ queryKey: inboundKeys.all })
      setConfirmStop(false)
      toast.success(`Stopped receiving on ${domain.domain}`, {
        description:
          result.left_in_aws.length > 0
            ? `Left in AWS: ${result.left_in_aws.join('; ')}`
            : undefined,
        duration: 15000,
      })
    },
    onError: (error: Error) => {
      setConfirmStop(false)
      toast.error('Could not stop receiving', { description: error.message })
    },
  })

  return (
    <article className="space-y-4 rounded-lg border p-4">
      <header className="flex items-start justify-between gap-3">
        <div className="min-w-0 space-y-1">
          <div className="flex flex-wrap items-center gap-2">
            <h3 className="font-medium [overflow-wrap:anywhere]">
              {domain.domain}
            </h3>
            <Badge variant={BADGE_VARIANT[tone]}>
              {DOMAIN_STATUS_LABEL[domain.status] ?? domain.status}
            </Badge>
          </div>
          <p className="text-xs text-muted-foreground">
            {domain.region} ·{' '}
            {domain.last_received_at
              ? `last mail ${formatDistanceToNow(new Date(domain.last_received_at), { addSuffix: true })}`
              : 'no mail yet'}
          </p>
        </div>
        <div className="flex shrink-0 items-center gap-1">
          <Button variant="outline" size="sm" onClick={onOpenHealth}>
            <HeartPulse className="h-4 w-4" />
            <span className="max-sm:sr-only">Health</span>
          </Button>
          <DropdownMenu>
            <DropdownMenuTrigger asChild>
              <Button
                ref={menuRef}
                variant="ghost"
                size="icon"
                aria-label={`More actions for ${domain.domain}`}
              >
                <EllipsisVertical className="h-4 w-4" />
              </Button>
            </DropdownMenuTrigger>
            <DropdownMenuContent align="end">
              {isAdmin && (
                <DropdownMenuItem onSelect={() => recheck.mutate()}>
                  Run setup again
                </DropdownMenuItem>
              )}
              <DropdownMenuItem
                className="text-destructive"
                onSelect={() => setConfirmStop(true)}
              >
                Stop receiving
              </DropdownMenuItem>
            </DropdownMenuContent>
          </DropdownMenu>
        </div>
      </header>

      {domain.rule_problem && (
        <Alert variant="warning">
          <AlertCircle className="h-4 w-4" />
          <AlertTitle>{ruleProblemTitle(domain.status)}</AlertTitle>
          <AlertDescription className="[overflow-wrap:anywhere]">
            {domain.rule_problem}
          </AlertDescription>
        </Alert>
      )}

      {domain.last_error && (
        <Alert variant="destructive">
          <AlertCircle className="h-4 w-4" />
          <AlertTitle>Last setup step failed</AlertTitle>
          <AlertDescription className="[overflow-wrap:anywhere]">
            {domain.last_error}
          </AlertDescription>
        </Alert>
      )}

      {domain.manual_rule && (
        <ManualRuleStep
          rule={domain.manual_rule}
          checking={recheck.isPending}
          onCheck={() => recheck.mutate()}
        />
      )}

      <div className="space-y-1 text-sm">
        <div className="font-medium">MX record</div>
        <div className="flex items-center gap-2 rounded-md border p-2 font-mono text-xs">
          <span className="min-w-0 flex-1 [overflow-wrap:anywhere]">
            {domain.mx_record.name} MX {domain.mx_record.priority}{' '}
            {domain.mx_record.value}
          </span>
          <CopyButton value={domain.mx_record.value} label="Copy MX value" />
        </div>
      </div>

      <RetentionField domain={domain} />

      {domain.status === 'active' && (
        <UnroutedLog
          domain={domain}
          onCreateAddress={
            onCreateAddress && ((local) => onCreateAddress(domain.id, local))
          }
        />
      )}

      <ConfirmDeleteDialog
        open={confirmStop}
        onOpenChange={setConfirmStop}
        resourceType="receiving domain"
        resourceName={domain.domain}
        verb="Stop receiving on"
        confirmLabel="Stop receiving"
        consequences="Its addresses and stored mail are removed from Temps. The S3 bucket, the SNS topic and any rule in your own rule set stay in AWS."
        isPending={stop.isPending}
        returnFocusRef={menuRef}
        onConfirm={() => stop.mutate()}
      />
    </article>
  )
}

function ManualRuleStep({
  rule,
  checking,
  onCheck,
}: {
  rule: NonNullable<InboundDomainResponse['manual_rule']>
  checking: boolean
  onCheck: () => void
}) {
  const isAdmin = useIsInstanceAdmin()
  return (
    <Alert>
      <AlertCircle className="h-4 w-4" />
      <AlertTitle>
        Add one rule to your rule set “{rule.rule_set_name}”
      </AlertTitle>
      <AlertDescription className="space-y-3">
        <p>
          Your account already uses this rule set, so Temps leaves it to you.
          The rule stores mail for {rule.recipient} in {rule.bucket} and
          notifies Temps.
        </p>
        <div className="flex items-start gap-2">
          <pre
            tabIndex={0}
            role="region"
            aria-label="Rule command"
            className="max-h-48 min-w-0 flex-1 overflow-auto rounded bg-muted p-2 text-xs"
          >
            {rule.cli_command}
          </pre>
          <CopyButton value={rule.cli_command} label="Copy AWS CLI command" />
        </div>
        {isAdmin ? (
          <Button size="sm" onClick={onCheck} disabled={checking}>
            {checking ? (
              <Loader2 className="h-4 w-4 animate-spin" />
            ) : (
              <RefreshCw className="h-4 w-4" />
            )}
            Check again
          </Button>
        ) : (
          <p>An instance administrator can check again once it is added.</p>
        )}
      </AlertDescription>
    </Alert>
  )
}

const retentionSchema = z.object({
  retention_days: z.coerce
    .number()
    .int('Whole days only')
    .min(1, 'At least 1 day')
    .max(365, 'At most 365 days'),
})
type RetentionForm = z.infer<typeof retentionSchema>

function RetentionField({ domain }: { domain: InboundDomainResponse }) {
  const queryClient = useQueryClient()
  const isAdmin = useIsInstanceAdmin()
  const form = useForm<z.input<typeof retentionSchema>, unknown, RetentionForm>(
    {
      resolver: zodResolver(retentionSchema),
      values: { retention_days: domain.retention_days },
    }
  )
  const save = useMutation({
    mutationFn: (values: RetentionForm) =>
      setRetention(domain.id, values.retention_days),
    onSuccess: (updated) => {
      void queryClient.invalidateQueries({ queryKey: inboundKeys.domains })
      toast.success(
        `Mail on ${updated.domain} is kept ${updated.retention_days} days`
      )
    },
    onError: (error: Error) =>
      toast.error('Could not change retention', { description: error.message }),
  })
  return (
    <Form {...form}>
      <form
        className="flex flex-col gap-2 text-sm sm:flex-row sm:items-start"
        onSubmit={form.handleSubmit((values) => save.mutate(values))}
      >
        <FormField
          control={form.control}
          name="retention_days"
          render={({ field }) => (
            <FormItem>
              <FormLabel>Keep mail for (days)</FormLabel>
              <FormControl>
                <Input
                  type="number"
                  min={1}
                  max={365}
                  className="w-full sm:w-[120px]"
                  disabled={!isAdmin}
                  {...field}
                  value={String(field.value ?? '')}
                />
              </FormControl>
              {!isAdmin && (
                <FormDescription>
                  An instance administrator can change this.
                </FormDescription>
              )}
              <FormMessage />
            </FormItem>
          )}
        />
        {isAdmin && (
          <Button
            type="submit"
            variant="outline"
            size="sm"
            className="sm:mt-8"
            disabled={!form.formState.isDirty || save.isPending}
          >
            {save.isPending && <Loader2 className="h-4 w-4 animate-spin" />}
            Save
          </Button>
        )}
      </form>
    </Form>
  )
}

function UnroutedLog({
  domain,
  onCreateAddress,
}: {
  domain: InboundDomainResponse
  onCreateAddress?: (localPart: string) => void
}) {
  const [page, setPage] = useState(1)
  const unrouted = useQuery({
    queryKey: inboundKeys.unrouted(domain.id, page),
    queryFn: () => fetchUnrouted(domain.id, page),
  })
  const data = unrouted.data
  if (unrouted.isPending) return <Skeleton className="h-16 w-full" />
  if (unrouted.isError) {
    return <p className="text-sm text-destructive">{unrouted.error.message}</p>
  }
  if (!data || data.total === 0) return null
  return (
    <details className="@container rounded-md border p-3 text-sm">
      <summary className="cursor-pointer font-medium">
        Mail to addresses nobody set up ({data.total}, last 7 days)
      </summary>
      <ul className="mt-2 divide-y">
        {data.data.map((entry) => (
          <UnroutedRow
            key={entry.id}
            entry={entry}
            onCreate={
              onCreateAddress &&
              (() => onCreateAddress(entry.recipient.split('@')[0] ?? ''))
            }
          />
        ))}
      </ul>
      {data.total_pages > 1 && (
        <ResponsivePagination
          page={page}
          pageSize={data.page_size}
          total={data.total}
          totalPages={data.total_pages}
          onPageChange={setPage}
          ariaLabel="Unrouted mail pagination"
        />
      )}
    </details>
  )
}

function UnroutedRow({
  entry,
  onCreate,
}: {
  entry: UnroutedMailResponse
  onCreate?: () => void
}) {
  return (
    <li className="flex items-center justify-between gap-3 py-2">
      <div className="min-w-0">
        <div className="font-mono text-xs [overflow-wrap:anywhere]">
          {entry.recipient}
        </div>
        <div className="truncate text-xs text-muted-foreground">
          from {entry.from_address}
          {entry.subject ? ` · ${entry.subject}` : ''} ·{' '}
          {formatDistanceToNow(new Date(entry.received_at), {
            addSuffix: true,
          })}
        </div>
      </div>
      {onCreate && (
        <Button
          variant="outline"
          size="sm"
          onClick={onCreate}
          title={`Create ${entry.recipient} so its mail is kept`}
        >
          Create address
        </Button>
      )}
    </li>
  )
}
