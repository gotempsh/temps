// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useRef, useState } from 'react'
import { useMutation } from '@tanstack/react-query'
import { Link, useNavigate } from 'react-router'
import { MoreHorizontal } from 'lucide-react'
import { notify } from '@temps-sdk/ds'
import {
  deleteExperimentMutation,
  startExperimentMutation,
} from '@/api/client/@tanstack/react-query.gen'
import type {
  ExperimentResponse,
  ProjectResponse,
} from '@/api/client/types.gen'
import { Button } from '@/components/ui/button'
import { ConfirmDeleteDialog } from '@/components/ui/confirm-delete-dialog'
import { ConfirmDialog } from '@/components/ui/confirm-dialog'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import { StopExperimentDialog } from './StopExperimentDialog'
import { useInvalidateExperiment } from './use-invalidate-experiment'
import { canRunAgain, experimentHref } from './experiment-data'
import { useRunAgain } from './use-run-again'

/** "Run again" for a stopped or completed experiment. */
export function RunAgainButton({
  project,
  experiment,
  variant = 'default',
}: {
  project: ProjectResponse
  experiment: ExperimentResponse
  variant?: 'default' | 'link'
}) {
  const runAgain = useRunAgain(project, experiment)
  return (
    <Button
      size="sm"
      variant={variant}
      className={variant === 'link' ? 'h-auto p-0' : undefined}
      title="Copy into a new draft to review and start"
      disabled={runAgain.isPending}
      onClick={() =>
        runAgain.mutate({
          path: { project_id: project.id, experiment_id: experiment.id },
        })
      }
    >
      {runAgain.isPending ? 'Copying…' : 'Run again'}
    </Button>
  )
}

/** The header actions an experiment's status allows. */
export function ExperimentActions({
  project,
  experiment,
}: {
  project: ProjectResponse
  experiment: ExperimentResponse
}) {
  const [stopping, setStopping] = useState(false)
  const [starting, setStarting] = useState(false)
  const [deleting, setDeleting] = useState(false)
  const menuButton = useRef<HTMLButtonElement>(null)
  const navigate = useNavigate()
  const invalidate = useInvalidateExperiment(project.id)
  const path = { project_id: project.id, experiment_id: experiment.id }
  const start = useMutation({
    ...startExperimentMutation(),
    meta: { errorTitle: 'Could not start the experiment' },
    onSuccess: () => {
      notify.ok(`Started ${experiment.name}`)
      invalidate()
    },
  })
  const remove = useMutation({
    ...deleteExperimentMutation(),
    meta: { errorTitle: 'Could not delete the experiment' },
    onSuccess: () => {
      notify.ok(`Deleted ${experiment.name}`)
      invalidate()
      void navigate(`/projects/${project.slug}/analytics/experiments`)
    },
    onSettled: () => setDeleting(false),
  })
  const deletable =
    experiment.status !== 'running' && experiment.status !== 'stopping'
  return (
    <div className="flex flex-wrap items-center gap-2">
      {experiment.status === 'draft' ? (
        <>
          <Button
            size="sm"
            onClick={() => setStarting(true)}
            disabled={start.isPending}
          >
            {start.isPending ? 'Starting…' : 'Start'}
          </Button>
          <Button size="sm" variant="outline" asChild>
            <Link to={`${experimentHref(project.slug, experiment.id)}/edit`}>
              Edit
            </Link>
          </Button>
        </>
      ) : null}
      {experiment.status === 'running' ? (
        <Button size="sm" variant="outline" onClick={() => setStopping(true)}>
          Stop
        </Button>
      ) : null}
      {canRunAgain(experiment) ? (
        <RunAgainButton project={project} experiment={experiment} />
      ) : null}
      {deletable ? (
        <DropdownMenu>
          <DropdownMenuTrigger asChild>
            <Button
              ref={menuButton}
              size="icon"
              variant="outline"
              aria-label="Experiment actions"
            >
              <MoreHorizontal className="size-4" />
            </Button>
          </DropdownMenuTrigger>
          <DropdownMenuContent align="end">
            <DropdownMenuItem
              className="text-destructive focus:text-destructive"
              onSelect={() => setDeleting(true)}
            >
              Delete
            </DropdownMenuItem>
          </DropdownMenuContent>
        </DropdownMenu>
      ) : null}
      <ConfirmDialog
        open={starting}
        onOpenChange={setStarting}
        title={`Start ${experiment.name}?`}
        description={`Every visitor who sees the ${experiment.flag_key} flag from now on is recorded for ${experiment.planned_days} days, at the experiment's exposure rate. The flag's previous rate comes back when it ends.`}
        confirmLabel="Start"
        destructive={false}
        onConfirm={() => start.mutate({ path })}
      />
      <StopExperimentDialog
        open={stopping}
        onOpenChange={setStopping}
        experiment={experiment}
      />
      <ConfirmDeleteDialog
        open={deleting}
        onOpenChange={setDeleting}
        resourceType="experiment"
        resourceName={experiment.name}
        consequences="Its results go with it. The flag and its rules stay as they are."
        isPending={remove.isPending}
        returnFocusRef={menuButton}
        onConfirm={() => remove.mutate({ path })}
      />
    </div>
  )
}

/** "Retry stop" for a stop that did not finish. */
export function RetryStopButton({
  experiment,
}: {
  experiment: ExperimentResponse
}) {
  const [open, setOpen] = useState(false)
  return (
    <>
      <Button size="sm" variant="outline" onClick={() => setOpen(true)}>
        Retry stop
      </Button>
      <StopExperimentDialog
        open={open}
        onOpenChange={setOpen}
        experiment={experiment}
      />
    </>
  )
}
