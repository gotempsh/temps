// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { InboundSetupPlanResponse } from '@/api/client'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import { CopyButton } from '@/components/ui/copy-button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { Skeleton } from '@/components/ui/skeleton'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { AlertCircle, AlertTriangle, Loader2 } from 'lucide-react'
import { toast } from 'sonner'
import { applySetup, inboundKeys, planSetup } from './inbound-queries'

interface InboundSetupDialogProps {
  /** The verified email domain to receive on; the dialog is open while set. */
  emailDomain: { id: number; domain: string } | null
  onOpenChange: (open: boolean) => void
}

/**
 * Shows every AWS change before making any, then makes them in one click.
 * Nothing in AWS changes until "Set up receiving" is pressed.
 */
export function InboundSetupDialog({
  emailDomain,
  onOpenChange,
}: InboundSetupDialogProps) {
  const queryClient = useQueryClient()
  const planQuery = useQuery({
    queryKey: ['email-inbound', 'plan', emailDomain?.id],
    queryFn: () => planSetup(emailDomain?.id ?? 0),
    enabled: emailDomain !== null,
    staleTime: 0,
  })
  const apply = useMutation({
    mutationFn: () => applySetup(emailDomain?.id ?? 0),
    onSuccess: (domain) => {
      void queryClient.invalidateQueries({ queryKey: inboundKeys.all })
      if (domain.status === 'active') {
        toast.success(`${domain.domain} receives mail`, {
          description: 'Add the MX record if you have not yet.',
        })
      } else {
        toast.info(`${domain.domain} needs one more step`, {
          description:
            'Add the receipt rule shown on the domain, then check again.',
        })
      }
      onOpenChange(false)
    },
    onError: (error: Error) => {
      void queryClient.invalidateQueries({ queryKey: inboundKeys.all })
      toast.error('Receiving setup failed', { description: error.message })
    },
  })

  const plan = planQuery.data
  const blocked = (plan?.blockers.length ?? 0) > 0

  return (
    <Dialog open={emailDomain !== null} onOpenChange={onOpenChange}>
      <DialogContent className="max-h-[90vh] overflow-y-auto sm:max-w-2xl">
        <DialogHeader>
          <DialogTitle>Receive mail on {emailDomain?.domain}</DialogTitle>
          <DialogDescription>
            Nothing changes in AWS until you set it up.
          </DialogDescription>
        </DialogHeader>

        {planQuery.isPending && <PlanSkeleton />}
        {planQuery.isError && (
          <Alert variant="destructive">
            <AlertCircle className="h-4 w-4" />
            <AlertTitle>Could not preview setup</AlertTitle>
            <AlertDescription>{planQuery.error.message}</AlertDescription>
          </Alert>
        )}
        {plan && <PlanDetails plan={plan} />}

        <DialogFooter>
          <Button variant="outline" onClick={() => onOpenChange(false)}>
            Cancel
          </Button>
          <Button
            onClick={() => apply.mutate()}
            disabled={!plan || blocked || apply.isPending}
            title={blocked ? 'Fix the problems listed above first' : undefined}
          >
            {apply.isPending && <Loader2 className="h-4 w-4 animate-spin" />}
            Set up receiving
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

function PlanSkeleton() {
  return (
    <div className="space-y-3">
      <Skeleton className="h-5 w-1/2" />
      <Skeleton className="h-24 w-full" />
      <Skeleton className="h-12 w-full" />
    </div>
  )
}

function PlanDetails({ plan }: { plan: InboundSetupPlanResponse }) {
  return (
    <div className="space-y-5 text-sm">
      {plan.blockers.length > 0 && (
        <Alert variant="destructive">
          <AlertCircle className="h-4 w-4" />
          <AlertTitle>Setup cannot run yet</AlertTitle>
          <AlertDescription>
            <ul className="list-disc space-y-1 pl-4">
              {plan.blockers.map((blocker) => (
                <li key={blocker} className="[overflow-wrap:anywhere]">
                  {blocker}
                </li>
              ))}
            </ul>
          </AlertDescription>
        </Alert>
      )}
      {plan.warnings.length > 0 && (
        <Alert>
          <AlertTriangle className="h-4 w-4" />
          <AlertTitle>Worth knowing</AlertTitle>
          <AlertDescription>
            <ul className="list-disc space-y-1 pl-4">
              {plan.warnings.map((warning) => (
                <li key={warning} className="[overflow-wrap:anywhere]">
                  {warning}
                </li>
              ))}
            </ul>
          </AlertDescription>
        </Alert>
      )}

      {plan.rule_set.kind === 'user_owned' && (
        <Alert>
          <AlertTriangle className="h-4 w-4" />
          <AlertTitle>
            Your account already uses rule set “{plan.rule_set.name}”
          </AlertTitle>
          <AlertDescription>
            Temps will not change it. After setup you add one rule to it; the
            exact rule and command are shown on the domain.
          </AlertDescription>
        </Alert>
      )}

      <section className="space-y-2">
        <h3 className="font-medium">Changes in AWS ({plan.region})</h3>
        <ul className="divide-y rounded-md border">
          {plan.changes.map((change) => (
            <li key={`${change.resource}-${change.name}`} className="p-3">
              <div className="font-medium">
                {change.resource}{' '}
                <span className="font-mono text-xs text-muted-foreground [overflow-wrap:anywhere]">
                  {change.name}
                </span>
              </div>
              <div className="text-muted-foreground">{change.action}</div>
            </li>
          ))}
        </ul>
      </section>

      <section className="space-y-2">
        <h3 className="font-medium">DNS record to add</h3>
        <div className="flex items-center gap-2 rounded-md border p-3 font-mono text-xs">
          <span className="min-w-0 flex-1 [overflow-wrap:anywhere]">
            {plan.mx_record.name} MX {plan.mx_record.priority}{' '}
            {plan.mx_record.value}
          </span>
          <CopyButton value={plan.mx_record.value} label="Copy MX value" />
        </div>
        {plan.current_mx.length > 0 && (
          <p className="text-muted-foreground">
            Today the domain&apos;s MX points to {plan.current_mx.join(', ')}.
          </p>
        )}
      </section>

      <details className="rounded-md border p-3">
        <summary className="cursor-pointer font-medium">
          IAM permissions the provider needs
        </summary>
        <div className="mt-2 flex items-start gap-2">
          <pre
            tabIndex={0}
            role="region"
            aria-label="IAM policy"
            className="max-h-64 min-w-0 flex-1 overflow-auto rounded bg-muted p-2 text-xs"
          >
            {plan.iam_policy}
          </pre>
          <CopyButton value={plan.iam_policy} label="Copy IAM policy" />
        </div>
      </details>
    </div>
  )
}
