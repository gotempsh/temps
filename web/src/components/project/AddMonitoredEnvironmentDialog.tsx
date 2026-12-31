// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { zodResolver } from '@hookform/resolvers/zod'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import { useForm } from 'react-hook-form'
import { toast } from 'sonner'
import { z } from 'zod'
import type { EnvironmentResponse, ProjectResponse } from '@/api/client'
import {
  createEnvironmentMutation,
  getEnvironmentsQueryKey,
  getOrCreateDsnMutation,
  listDsnsQueryKey,
} from '@/api/client/@tanstack/react-query.gen'
import { Button } from '@/components/ui/button'
import { CopyButton } from '@/components/ui/copy-button'
import {
  Dialog,
  DialogContent,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import {
  Form,
  FormControl,
  FormField,
  FormItem,
  FormLabel,
  FormMessage,
} from '@/components/ui/form'
import { Input } from '@/components/ui/input'
import { unlessHeldForApproval } from '@/lib/approvals'
import { getErrorMessage } from '@/utils/errorHandling'
import { monitoredEnvironmentBranch } from '@/lib/monitored-environment'

const formSchema = z.object({
  name: z
    .string()
    .trim()
    .min(1, 'Environment name is required')
    .max(50, 'Use at most 50 characters'),
})

type FormValues = z.infer<typeof formSchema>

/**
 * Add an environment to a project hosted elsewhere, then create the DSN its
 * SDK reports to, in one dialog: every DSN belongs to one environment, so a
 * second environment is the first step of monitoring it.
 */
export function AddMonitoredEnvironmentDialog({
  project,
  open,
  onOpenChange,
  onCreated,
}: {
  project: ProjectResponse
  open: boolean
  onOpenChange: (open: boolean) => void
  /** Called with the new environment, e.g. to select it. */
  onCreated?: (environment: EnvironmentResponse) => void
}) {
  const queryClient = useQueryClient()
  const form = useForm<FormValues>({
    resolver: zodResolver(formSchema),
    defaultValues: { name: '' },
  })

  const createEnvironment = useMutation({
    ...createEnvironmentMutation(),
    onSuccess: async (environment) => {
      toast.success(`Environment ${environment.name} created`)
      await queryClient.invalidateQueries({
        queryKey: getEnvironmentsQueryKey({
          path: { project_id: project.id },
        }),
      })
      onCreated?.(environment)
    },
    // Bringing back a deleted environment on another branch may wait.
    onError: unlessHeldForApproval((error) =>
      toast.error(getErrorMessage(error, 'Failed to create environment'))
    ),
  })

  const createDsn = useMutation({
    ...getOrCreateDsnMutation(),
    onSuccess: () => {
      toast.success('DSN created')
      queryClient.invalidateQueries({
        queryKey: listDsnsQueryKey({ path: { project_id: project.id } }),
      })
    },
    onError: (error) =>
      toast.error(getErrorMessage(error, 'Failed to create DSN')),
  })

  const environment = createEnvironment.data
  const dsn = createDsn.data?.dsn

  const handleOpenChange = (next: boolean) => {
    if (!next) {
      form.reset()
      createEnvironment.reset()
      createDsn.reset()
    }
    onOpenChange(next)
  }

  const submit = (values: FormValues) =>
    createEnvironment.mutate({
      path: { project_id: project.id },
      body: { name: values.name, branch: monitoredEnvironmentBranch(project) },
    })

  return (
    <Dialog open={open} onOpenChange={handleOpenChange}>
      <DialogContent>
        <DialogHeader>
          <DialogTitle>
            {environment ? `${environment.name} is ready` : 'Add environment'}
          </DialogTitle>
        </DialogHeader>
        {environment ? (
          <div className="space-y-4">
            {dsn ? (
              <div className="space-y-2">
                <p className="text-sm text-muted-foreground">
                  Set this DSN in the SDK running in {environment.name}.
                </p>
                <div className="flex items-center gap-2 rounded-md border bg-muted/50 p-2">
                  <code className="min-w-0 flex-1 text-xs [overflow-wrap:anywhere]">
                    {dsn}
                  </code>
                  <CopyButton value={dsn} label="Copy DSN" />
                </div>
              </div>
            ) : (
              <p className="text-sm text-muted-foreground">
                Its SDK needs a DSN of its own to report errors and traces to{' '}
                {environment.name}.
              </p>
            )}
            <DialogFooter>
              {dsn ? (
                <Button onClick={() => handleOpenChange(false)}>Done</Button>
              ) : (
                <>
                  <Button
                    variant="outline"
                    onClick={() => handleOpenChange(false)}
                  >
                    Not now
                  </Button>
                  <Button
                    disabled={createDsn.isPending}
                    onClick={() =>
                      createDsn.mutate({
                        path: { project_id: project.id },
                        body: { environment_id: environment.id },
                      })
                    }
                  >
                    {createDsn.isPending ? 'Creating…' : 'Create DSN'}
                  </Button>
                </>
              )}
            </DialogFooter>
          </div>
        ) : (
          <Form {...form}>
            <form onSubmit={form.handleSubmit(submit)} className="space-y-4">
              <FormField
                control={form.control}
                name="name"
                render={({ field }) => (
                  <FormItem>
                    <FormLabel>Environment name</FormLabel>
                    <FormControl>
                      <Input placeholder="staging" autoFocus {...field} />
                    </FormControl>
                    <FormMessage />
                  </FormItem>
                )}
              />
              <DialogFooter>
                <Button type="submit" disabled={createEnvironment.isPending}>
                  {createEnvironment.isPending
                    ? 'Creating…'
                    : 'Add environment'}
                </Button>
              </DialogFooter>
            </form>
          </Form>
        )}
      </DialogContent>
    </Dialog>
  )
}
