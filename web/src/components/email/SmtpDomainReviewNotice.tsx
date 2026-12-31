// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { verifyDomain, type EmailDomainResponse } from '@/api/client'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import { AlertCircle, Loader2 } from 'lucide-react'
import { toast } from 'sonner'
import { problemMessage } from './sharedUtils'

/**
 * Sender domains on an SMTP relay that send today and that no administrator
 * has confirmed since Temps started recording it. Nothing is paused: the
 * notice asks an administrator to say the domains belong here.
 */
export function SmtpDomainReviewNotice({
  domains,
}: {
  domains: EmailDomainResponse[]
}) {
  const isAdmin = useIsInstanceAdmin()
  const queryClient = useQueryClient()
  const confirm = useMutation({
    mutationFn: async (domain: EmailDomainResponse) => {
      const response = await verifyDomain({ path: { id: domain.id } })
      if (response.error || !response.data) {
        throw new Error(
          problemMessage(response.error, `Failed to confirm ${domain.domain}`)
        )
      }
      return response.data
    },
    onSuccess: (data) => {
      toast.success(`${data.domain.domain} confirmed`)
      queryClient.setQueryData(['email-domain', data.domain.id], data)
      void queryClient.invalidateQueries({ queryKey: ['email-domains'] })
    },
    onError: (error: Error) => {
      toast.error('Could not confirm the domain', {
        description: error.message,
      })
    },
  })

  const toReview = domains.filter((domain) => domain.needs_review)
  if (toReview.length === 0) return null
  const one = toReview.length === 1

  return (
    <Alert variant="warning">
      <AlertCircle className="size-4" />
      <AlertTitle>
        {one
          ? 'One sender domain needs review'
          : `${toReview.length} sender domains need review`}
      </AlertTitle>
      <AlertDescription className="space-y-3">
        <p>
          Temps cannot check who owns a domain on an SMTP relay.{' '}
          {isAdmin
            ? one
              ? 'Confirm it if you recognise it, or delete it.'
              : 'Confirm the ones you recognise and delete the others.'
            : `An instance administrator can confirm ${one ? 'it' : 'them'}.`}{' '}
          {one ? 'It keeps' : 'They keep'} sending until then.
        </p>
        <ul className="divide-y rounded-md border">
          {toReview.map((domain) => (
            <li
              key={domain.id}
              className="flex items-center justify-between gap-3 px-3 py-2"
            >
              <span className="min-w-0 font-mono text-xs [overflow-wrap:anywhere]">
                {domain.domain}
              </span>
              {isAdmin && (
                <Button
                  size="sm"
                  variant="outline"
                  disabled={confirm.isPending}
                  title={`Confirm that ${domain.domain} may send from this instance`}
                  onClick={() => confirm.mutate(domain)}
                >
                  {confirm.isPending && confirm.variables?.id === domain.id && (
                    <Loader2 className="size-4 animate-spin" />
                  )}
                  Confirm
                </Button>
              )}
            </li>
          ))}
        </ul>
      </AlertDescription>
    </Alert>
  )
}
