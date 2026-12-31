// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { HealthCheckResponse, RoundTripResponse } from '@/api/client'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { Skeleton } from '@/components/ui/skeleton'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'
import { cn } from '@/lib/utils'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import {
  AlertCircle,
  CheckCircle2,
  CircleHelp,
  Loader2,
  RefreshCw,
  Send,
  TriangleAlert,
  XCircle,
} from 'lucide-react'
import { useState } from 'react'
import { toast } from 'sonner'
import {
  formatLatency,
  healthTone,
  roundTripFinished,
  type Tone,
} from './inbound-format'
import {
  beginRoundTrip,
  fetchHealth,
  fetchRoundTrip,
  inboundKeys,
} from './inbound-queries'

const TONE_ICON: Record<Tone, typeof CheckCircle2> = {
  ok: CheckCircle2,
  warn: TriangleAlert,
  bad: XCircle,
  muted: CircleHelp,
}

const TONE_CLASS: Record<Tone, string> = {
  ok: 'text-success',
  warn: 'text-warning',
  bad: 'text-destructive',
  muted: 'text-muted-foreground',
}

interface InboundHealthDialogProps {
  domain: { id: number; domain: string } | null
  onOpenChange: (open: boolean) => void
}

/** "Does it work?": every step from sending to receiving, each with its fix. */
export function InboundHealthDialog({
  domain,
  onOpenChange,
}: InboundHealthDialogProps) {
  const queryClient = useQueryClient()
  const id = domain?.id ?? 0
  const health = useQuery({
    queryKey: inboundKeys.health(id),
    queryFn: () => fetchHealth(id, false),
    enabled: domain !== null,
  })
  // Skips the server's 60-second cache: the user just changed something.
  const recheck = () => {
    void queryClient
      .fetchQuery({
        queryKey: inboundKeys.health(id),
        queryFn: () => fetchHealth(id, true),
        staleTime: 0,
      })
      .catch((error: Error) =>
        toast.error('Health check failed', { description: error.message })
      )
  }

  return (
    <Dialog open={domain !== null} onOpenChange={onOpenChange}>
      <DialogContent className="max-h-[90vh] overflow-y-auto sm:max-w-2xl">
        <DialogHeader>
          <DialogTitle>Receiving health for {domain?.domain}</DialogTitle>
          <DialogDescription>
            Read from AWS and DNS now; nothing is changed.
          </DialogDescription>
        </DialogHeader>

        <div className="flex flex-col gap-2 sm:flex-row sm:items-center sm:justify-between">
          <OverallLine status={health.data?.overall} />
          <Button
            variant="outline"
            size="sm"
            onClick={recheck}
            disabled={health.isFetching}
          >
            <RefreshCw
              className={cn('h-4 w-4', health.isFetching && 'animate-spin')}
            />
            Check again
          </Button>
        </div>

        {health.isPending && (
          <div className="space-y-2">
            {[1, 2, 3, 4].map((i) => (
              <Skeleton key={i} className="h-12 w-full" />
            ))}
          </div>
        )}
        {health.isError && (
          <Alert variant="destructive">
            <AlertCircle className="h-4 w-4" />
            <AlertTitle>Could not check health</AlertTitle>
            <AlertDescription>{health.error.message}</AlertDescription>
          </Alert>
        )}
        {health.data?.sections.map((section) => (
          <section key={section.key} className="space-y-2">
            <h3 className="text-sm font-medium">{section.title}</h3>
            <ul className="divide-y rounded-md border">
              {section.checks.map((check) => (
                <CheckRow key={check.key} check={check} />
              ))}
            </ul>
          </section>
        ))}

        {domain && <RoundTrip domainId={domain.id} />}
      </DialogContent>
    </Dialog>
  )
}

function OverallLine({ status }: { status?: string }) {
  if (!status) return <span />
  const tone = healthTone(status)
  const Icon = TONE_ICON[tone]
  const text: Record<Tone, string> = {
    ok: 'Everything checks out',
    warn: 'Works, with warnings',
    bad: 'Something is broken',
    muted: 'Some checks could not run',
  }
  return (
    <div
      className={cn(
        'flex items-center gap-2 text-sm font-medium',
        TONE_CLASS[tone]
      )}
    >
      <Icon className="h-4 w-4" />
      {text[tone]}
    </div>
  )
}

function CheckRow({ check }: { check: HealthCheckResponse }) {
  const tone = healthTone(check.status)
  const Icon = TONE_ICON[tone]
  return (
    <li className="flex gap-3 p-3 text-sm">
      <Icon className={cn('mt-0.5 h-4 w-4 shrink-0', TONE_CLASS[tone])} />
      <div className="min-w-0 space-y-1">
        <div className="font-medium">{check.title}</div>
        <div className="text-muted-foreground [overflow-wrap:anywhere]">
          {check.reason}
        </div>
        {check.fix && (
          <div className="[overflow-wrap:anywhere]">
            <span className="font-medium">Fix: </span>
            {check.fix}
          </div>
        )}
      </div>
    </li>
  )
}

/** Sends a probe from this domain to itself and waits for it to arrive. */
function RoundTrip({ domainId }: { domainId: number }) {
  const isAdmin = useIsInstanceAdmin()
  const [probeId, setProbeId] = useState<string | null>(null)
  const start = useMutation({
    mutationFn: () => beginRoundTrip(domainId),
    onSuccess: (probe) => setProbeId(probe.id),
    onError: (error: Error) =>
      toast.error('Could not start the test', { description: error.message }),
  })
  const status = useQuery({
    queryKey: inboundKeys.roundTrip(domainId, probeId ?? ''),
    queryFn: () => fetchRoundTrip(domainId, probeId ?? ''),
    enabled: probeId !== null,
    refetchInterval: (query) =>
      query.state.data && roundTripFinished(query.state.data.state)
        ? false
        : 2000,
  })
  const probe = status.data ?? start.data
  const running =
    start.isPending || (probe !== undefined && !roundTripFinished(probe.state))

  return (
    <section className="space-y-2 border-t pt-4">
      <div className="flex flex-col gap-2 sm:flex-row sm:items-center sm:justify-between">
        <h3 className="text-sm font-medium">Round-trip test</h3>
        <Button
          size="sm"
          onClick={() => start.mutate()}
          disabled={!isAdmin || running}
          title={
            isAdmin
              ? 'Send a test message from this domain to itself'
              : 'An instance administrator can send a test'
          }
        >
          {running ? (
            <Loader2 className="h-4 w-4 animate-spin" />
          ) : (
            <Send className="h-4 w-4" />
          )}
          Send test
        </Button>
      </div>
      {probe && <RoundTripResult probe={probe} />}
    </section>
  )
}

function RoundTripResult({ probe }: { probe: RoundTripResponse }) {
  const tone: Tone =
    probe.state === 'received'
      ? 'ok'
      : probe.state === 'waiting'
        ? 'muted'
        : 'bad'
  const Icon = probe.state === 'waiting' ? Loader2 : TONE_ICON[tone]
  return (
    <div className="flex gap-3 rounded-md border p-3 text-sm">
      <Icon
        className={cn(
          'mt-0.5 h-4 w-4 shrink-0',
          TONE_CLASS[tone],
          probe.state === 'waiting' && 'animate-spin'
        )}
      />
      <div className="min-w-0 space-y-1">
        <div className="font-medium">
          {probe.state === 'received'
            ? `Arrived in ${formatLatency(probe.latency_ms)}`
            : probe.state === 'waiting'
              ? 'Waiting for the message to arrive…'
              : probe.state === 'timed_out'
                ? 'Did not arrive within a minute'
                : 'Could not be sent'}
        </div>
        <div className="text-muted-foreground [overflow-wrap:anywhere]">
          {probe.detail}
        </div>
      </div>
    </div>
  )
}
