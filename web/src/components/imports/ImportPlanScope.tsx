// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useId } from 'react'
import { TriangleAlert } from 'lucide-react'
import type { ImportPlan } from '@/api/client/types.gen'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { Checkbox } from '@/components/ui/checkbox'
import { Label } from '@/components/ui/label'

/** Shown when the plan carries no notice of its own. */
const START_FALLBACK =
  'Executing this import starts the application in temps with the copied variables. A bot, queue consumer or scheduler inside it then runs in both places until you stop the old copy.'

interface StartChoiceProps {
  notice: string | null | undefined
  start: boolean
  onStartChange: (start: boolean) => void
  /** The import is running: what it was asked for can no longer change. */
  disabled?: boolean
}

/** Says that the import starts the application, and lets it not do that. */
export function StartChoice({
  notice,
  start,
  onStartChange,
  disabled = false,
}: StartChoiceProps) {
  const checkboxId = useId()
  return (
    <Alert variant={start ? 'warning' : 'default'}>
      <TriangleAlert className="h-4 w-4" aria-hidden="true" />
      <AlertTitle>
        {start
          ? 'The application will start'
          : 'The application will not start'}
      </AlertTitle>
      <AlertDescription className="space-y-3">
        <p>
          {start
            ? notice || START_FALLBACK
            : 'Everything else in the plan is created. No application container runs, and automatic deploys are off, so a Git push does not start it either.'}
        </p>
        <div className="flex items-center gap-2">
          <Checkbox
            id={checkboxId}
            checked={!start}
            disabled={disabled || (start && !notice)}
            onCheckedChange={(checked) => onStartChange(checked !== true)}
          />
          <Label htmlFor={checkboxId}>Import without starting</Label>
        </div>
        {!notice && (
          <p>
            This server cannot import without starting the application. Update
            it to use this option.
          </p>
        )}
      </AlertDescription>
    </Alert>
  )
}

/** Sibling workloads and domains the plan leaves out, by name. */
export function LeftOut({
  plan,
}: {
  plan: Pick<ImportPlan, 'not_imported' | 'excluded_domains'>
}) {
  const workloads = plan.not_imported ?? []
  const domains = plan.excluded_domains ?? []
  return (
    <>
      {workloads.length > 0 && (
        <Card>
          <CardHeader>
            <CardTitle>Not imported ({workloads.length})</CardTitle>
          </CardHeader>
          <CardContent>
            <ul className="divide-y">
              {workloads.map((workload) => (
                <li
                  key={workload.workload_id ?? workload.name}
                  className="space-y-1 py-3 first:pt-0 last:pb-0"
                >
                  <p className="break-words text-sm font-medium">
                    {workload.name}
                  </p>
                  <p className="text-sm text-muted-foreground">
                    {workload.reason}. {workload.how_to_move}
                  </p>
                </li>
              ))}
            </ul>
          </CardContent>
        </Card>
      )}
      {domains.length > 0 && (
        <Card>
          <CardHeader>
            <CardTitle>Domains left out ({domains.length})</CardTitle>
          </CardHeader>
          <CardContent>
            <ul className="divide-y">
              {domains.map((domain) => (
                <li
                  key={`${domain.domain} ${domain.reason}`}
                  className="space-y-1 py-3 first:pt-0 last:pb-0"
                >
                  <p className="break-all text-sm font-medium">
                    {domain.domain}
                  </p>
                  <p className="text-sm text-muted-foreground">
                    {domain.reason}.
                    {domain.what_to_do ? ` ${domain.what_to_do}.` : ''}
                  </p>
                </li>
              ))}
            </ul>
          </CardContent>
        </Card>
      )}
    </>
  )
}
