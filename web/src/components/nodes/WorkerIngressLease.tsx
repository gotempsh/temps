// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

// How long a worker keeps serving public traffic without the control plane
// (ADR-080 D7, ADR-119 D4). Part of WorkerIngressCard.

import { zodResolver } from '@hookform/resolvers/zod'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import { Loader2 } from 'lucide-react'
import { useMemo } from 'react'
import { useForm, useWatch } from 'react-hook-form'
import { toast } from 'sonner'
import { z } from 'zod'
import {
  adminGetNodeOptions,
  adminGetNodePublicIngressSettingsOptions,
  adminListNodesOptions,
  adminUpdateNodePublicIngressLeaseMutation,
} from '@/api/client/@tanstack/react-query.gen'
import type { PublicIngressSettings } from '@/api/client/types.gen'
import { Button } from '@/components/ui/button'
import { ChoiceList } from '@/components/ui/choice-list'
import { useSensitiveActionVerification } from '@/hooks/useSensitiveActionVerification'
import { problemDetail } from '@/lib/api-problem'
import {
  type LeaseChoice,
  formatLease,
  leaseChoiceOf,
  leaseChoices,
  leaseSecsOf,
} from '@/lib/ingress-lease'

const schema = z.object({
  choice: z.custom<LeaseChoice>(
    (v) => typeof v === 'string' && (v === 'default' || /^\d+$/.test(v)),
    'Pick how long the worker keeps serving.'
  ),
})

type Draft = z.infer<typeof schema>

export function WorkerIngressLease({
  nodeId,
  settings,
}: {
  nodeId: number
  settings: PublicIngressSettings
}) {
  const queryClient = useQueryClient()
  const { handleSensitiveActionError, verificationDialog } =
    useSensitiveActionVerification()
  const saved = leaseChoiceOf(settings.lease_secs, settings.default_lease_secs)
  const values = useMemo(() => ({ choice: saved }), [saved])
  const form = useForm<Draft>({
    resolver: zodResolver(schema),
    defaultValues: values,
    values,
  })
  const choice = useWatch({ control: form.control, name: 'choice' })
  const choices = leaseChoices(settings.lease_secs, settings.default_lease_secs)

  const update = useMutation({
    ...adminUpdateNodePublicIngressLeaseMutation(),
    onSuccess: async (next) => {
      toast.success(
        `Saved. The worker keeps serving for ${formatLease(next.effective_lease_secs)} without the control plane, from its next sync.`
      )
      queryClient.setQueryData(
        adminGetNodePublicIngressSettingsOptions({ path: { node_id: nodeId } })
          .queryKey,
        next
      )
      await Promise.all([
        queryClient.invalidateQueries({
          queryKey: adminGetNodeOptions({ path: { node_id: nodeId } }).queryKey,
        }),
        queryClient.invalidateQueries({
          queryKey: adminListNodesOptions().queryKey,
        }),
      ])
    },
    onError: (error, variables) => {
      if (handleSensitiveActionError(error, () => update.mutate(variables)))
        return
      toast.error('Could not save the lease', {
        description: problemDetail(
          error,
          'Check your permissions and try again.'
        ),
      })
    },
  })

  const save = form.handleSubmit(({ choice }) =>
    update.mutate({
      path: { node_id: nodeId },
      body: { lease_secs: leaseSecsOf(choice) },
    })
  )

  return (
    <section
      id="ingress-lease"
      className="space-y-3 border-t pt-4"
      aria-labelledby={`ingress-lease-${nodeId}`}
    >
      <div className="space-y-0.5">
        <h3 id={`ingress-lease-${nodeId}`} className="text-sm font-medium">
          If the control plane is unreachable
        </h3>
        <p className="text-sm text-muted-foreground">
          The worker keeps serving its last routes and certificates for this
          long, then stops. A worker removed while unreachable keeps serving
          until its lease ends, or until it reconnects and is refused.
        </p>
      </div>
      <form onSubmit={save} className="space-y-3">
        <ChoiceList
          label="If the control plane is unreachable"
          value={choice}
          onValueChange={(next) =>
            form.setValue('choice', next, { shouldDirty: true })
          }
          choices={choices}
          disabled={update.isPending}
        />
        <Button
          type="submit"
          size="sm"
          disabled={choice === saved || update.isPending}
        >
          {update.isPending && (
            <Loader2 className="mr-2 h-4 w-4 animate-spin" />
          )}
          Save
        </Button>
      </form>
      {verificationDialog}
    </section>
  )
}
