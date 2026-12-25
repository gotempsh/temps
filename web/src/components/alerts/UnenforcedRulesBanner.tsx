// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { ShieldAlert } from 'lucide-react'
import { toast } from 'sonner'
import {
  dismissUnenforcedRuleMutation,
  getUnenforcedRulesOptions,
} from '@/api/client/@tanstack/react-query.gen'
import type { UnenforcedRule } from '@/api/client'
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
  AlertDialogTrigger,
} from '@/components/ui/alert-dialog'
import { Button } from '@/components/ui/button'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'
import { problemDetail } from '@/lib/api-problem'

/**
 * App-wide warning about rules that are set on this server while the plugin
 * that enforces them is not running. It cannot be hidden for one browser only:
 * dismissing it is for everybody, and is audited.
 *
 * Only instance administrators see it, and only for them is it asked for.
 */
export function UnenforcedRulesBanner() {
  const isAdmin = useIsInstanceAdmin()
  const { data } = useQuery({
    ...getUnenforcedRulesOptions(),
    staleTime: 5 * 60 * 1000,
    retry: false,
    enabled: isAdmin,
  })
  if (!isAdmin || !data?.rules?.length) return null

  return (
    <div
      role="alert"
      className="flex items-start gap-2 border-b border-red-200 bg-red-50/60 px-4 py-2 text-sm text-red-900 dark:border-red-900/50 dark:bg-red-950/20 dark:text-red-100"
    >
      <ShieldAlert className="mt-0.5 size-4 shrink-0 text-red-700 dark:text-red-400" />
      <div className="min-w-0 flex-1">
        <p>
          <span className="font-medium">Rules that are not enforced</span> — the
          plugin that enforces them is not running, so nothing is refused.
        </p>
        <ul>
          {data.rules.map((rule) => (
            <li
              key={rule.key}
              className="flex flex-wrap items-center gap-x-2 [overflow-wrap:anywhere]"
            >
              {rule.label}
              <DismissRule rule={rule} />
            </li>
          ))}
        </ul>
      </div>
    </div>
  )
}

function DismissRule({ rule }: { rule: UnenforcedRule }) {
  const queryClient = useQueryClient()
  const dismiss = useMutation({
    ...dismissUnenforcedRuleMutation(),
    onError: (error) =>
      toast.error('The warning was not dismissed', {
        description: problemDetail(error, 'Try again.'),
      }),
    onSettled: () =>
      queryClient.invalidateQueries({
        queryKey: getUnenforcedRulesOptions().queryKey,
      }),
  })
  return (
    <AlertDialog>
      <AlertDialogTrigger asChild>
        <Button
          size="sm"
          variant="link"
          className="h-auto p-0 text-red-900 underline dark:text-red-100"
          disabled={dismiss.isPending}
          aria-label={`Dismiss the warning about ${rule.label}`}
        >
          Dismiss
        </Button>
      </AlertDialogTrigger>
      <AlertDialogContent>
        <AlertDialogHeader>
          <AlertDialogTitle>Dismiss this warning?</AlertDialogTitle>
          <AlertDialogDescription>
            “{rule.label}” stays unenforced, and no administrator is told about
            it any more. If the plugin runs again, the rule applies again.
          </AlertDialogDescription>
        </AlertDialogHeader>
        <AlertDialogFooter>
          <AlertDialogCancel>Cancel</AlertDialogCancel>
          <AlertDialogAction
            onClick={() => dismiss.mutate({ path: { key: rule.key } })}
          >
            Dismiss warning
          </AlertDialogAction>
        </AlertDialogFooter>
      </AlertDialogContent>
    </AlertDialog>
  )
}
