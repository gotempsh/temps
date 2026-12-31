// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Loader2 } from 'lucide-react'
import { toast } from 'sonner'
import {
  allowOwnSsoLinkMutation,
  getOwnSsoLinkOptions,
  getOwnSsoLinkQueryKey,
} from '@/api/client/@tanstack/react-query.gen'
import { Button } from '@/components/ui/button'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from '@/components/ui/card'
import { Skeleton } from '@/components/ui/skeleton'
import { useSensitiveActionVerification } from '@/hooks/useSensitiveActionVerification'
import { problemDetail } from '@/lib/api-problem'

/**
 * The identities the caller signs in with through single sign-on, and, for
 * an account that holds a privileged role, the providers whose next sign-in
 * may link one only after the caller allows it (they confirm admin access).
 */
export function SsoLinkCard() {
  const queryClient = useQueryClient()
  const link = useQuery(getOwnSsoLinkOptions())
  const { handleSensitiveActionError, verificationDialog } =
    useSensitiveActionVerification()
  const allow = useMutation({
    ...allowOwnSsoLinkMutation(),
    onSuccess: (data) => {
      toast.success(`${data.provider_name} can link to your account`, {
        description: `Sign in through it before ${new Date(
          data.link_allowed_until
        ).toLocaleTimeString()}.`,
      })
      void queryClient.invalidateQueries({ queryKey: getOwnSsoLinkQueryKey() })
    },
    onError: (error, variables) => {
      if (handleSensitiveActionError(error, () => allow.mutate(variables)))
        return
      toast.error('Could not allow the link', {
        description: problemDetail(error, 'Try again in a moment.'),
      })
    },
  })

  return (
    <Card>
      <CardHeader>
        <CardTitle>Single sign-on</CardTitle>
        <CardDescription>
          Identity providers you sign in to this console with.
        </CardDescription>
      </CardHeader>
      <CardContent className="space-y-4">
        {link.isError && link.data ? (
          <RefreshFailed detail={problemDetail(link.error, '')} />
        ) : null}
        {link.isPending ? (
          <Skeleton className="h-10 w-full" />
        ) : !link.data ? (
          <p className="text-sm text-destructive">
            {problemDetail(link.error, 'Could not load your sign-in links.')}
          </p>
        ) : link.data.identities.length === 0 ? (
          <p className="text-sm text-muted-foreground">
            No provider is linked to your account.
          </p>
        ) : (
          <ul className="divide-y rounded-md border text-sm">
            {link.data.identities.map((identity) => (
              <li
                key={identity.provider_id}
                className="flex flex-col gap-1 p-3 sm:flex-row sm:justify-between"
              >
                <span className="font-medium">{identity.provider_name}</span>
                <span className="text-muted-foreground">
                  Linked {new Date(identity.linked_at).toLocaleDateString()}
                </span>
              </li>
            ))}
          </ul>
        )}
        {link.data && link.data.withheld.length > 0 ? (
          <div className="space-y-2">
            <p className="text-sm text-muted-foreground">
              These providers confirm admin access: each links to this account
              only after you allow it.
            </p>
            <ul className="divide-y rounded-md border text-sm">
              {link.data.withheld.map((provider) => (
                <li
                  key={provider.provider_id}
                  className="flex flex-col gap-2 p-3 sm:flex-row sm:items-center sm:justify-between"
                >
                  <div className="min-w-0">
                    <p className="font-medium [overflow-wrap:anywhere]">
                      {provider.provider_name}
                    </p>
                    {provider.link_allowed_until ? (
                      <p className="text-muted-foreground">
                        Allowed until{' '}
                        {new Date(
                          provider.link_allowed_until
                        ).toLocaleTimeString()}
                      </p>
                    ) : null}
                  </div>
                  <Button
                    size="sm"
                    variant="outline"
                    title={`Let the next sign-in through ${provider.provider_name} link to this account`}
                    onClick={() =>
                      allow.mutate({
                        body: { provider_id: provider.provider_id },
                      })
                    }
                    disabled={allow.isPending}
                  >
                    {allow.isPending &&
                      allow.variables?.body?.provider_id ===
                        provider.provider_id && (
                        <Loader2 className="mr-2 h-4 w-4 animate-spin" />
                      )}
                    Allow next link
                  </Button>
                </li>
              ))}
            </ul>
          </div>
        ) : null}
        {verificationDialog}
      </CardContent>
    </Card>
  )
}

/** A refresh failed: the list below is what loaded before. */
function RefreshFailed({ detail }: { detail: string }) {
  return (
    <div className="space-y-1 text-sm text-destructive">
      <p>Could not refresh your sign-in links.</p>
      {detail ? <p>{detail}</p> : null}
    </div>
  )
}
