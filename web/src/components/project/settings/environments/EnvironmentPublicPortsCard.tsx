// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useState, type ReactNode } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Button as ActionButton, Callout } from '@temps-sdk/ds'
import { Network, Plus } from 'lucide-react'
import { Link } from 'react-router'
import { toast } from 'sonner'
import {
  createEnvironmentPublicPortMutation,
  deleteEnvironmentPublicPortMutation,
  getEnvironmentPublicPortsOptions,
  getProjectDeploymentsQueryKey,
  listPublicPortPoolsOptions,
} from '@/api/client/@tanstack/react-query.gen'
import type {
  CreatePublicPortRequest,
  EnvironmentResponse,
  ProjectResponse,
  PublicPort,
  PublicPortServer,
} from '@/api/client/types.gen'
import { ConfirmDeleteDialog } from '@/components/ui/confirm-delete-dialog'
import { SettingsSection } from '@/components/ui/settings-section'
import { Skeleton } from '@/components/ui/skeleton'
import { ErrorAlert } from '@/components/utils/ErrorAlert'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'
import { problemDetail } from '@/lib/api-problem'
import { isComposePreset } from '@/lib/build-configuration-form'
import { httpStatusOf } from '@/lib/http-error-status'
import {
  formatPortRanges,
  portLabel,
  portServers,
  publicPortsRefetchInterval,
  publicPortsSettingsPath,
  removePortConsequence,
} from '@/lib/public-ports'
import {
  notifyRedeploy,
  redeployCurrentDeployments,
} from '@/lib/service-link-redeploy'
import { AddPublicPortDialog } from './AddPublicPortDialog'
import { PublicPortRow } from './PublicPortRow'
import { PublicPortsNotConfigured } from './PublicPortsNotConfigured'

/**
 * An environment's public TCP and UDP ports (ADR-142): where clients connect
 * without the HTTP proxy, whether each port is open, and what is missing when
 * none can be.
 */
export function EnvironmentPublicPortsCard({
  project,
  environment,
}: {
  project: Pick<ProjectResponse, 'id' | 'source_type' | 'preset'>
  environment: EnvironmentResponse
}) {
  const isAdmin = useIsInstanceAdmin()
  const queryClient = useQueryClient()
  const [adding, setAdding] = useState(false)
  const [removeTarget, setRemoveTarget] = useState<PublicPort | null>(null)
  const [writeDenied, setWriteDenied] = useState<string | null>(null)
  const path = { project_id: project.id, environment_id: environment.id }
  const options = getEnvironmentPublicPortsOptions({ path })

  const query = useQuery({
    ...options,
    refetchInterval: (q) => publicPortsRefetchInterval(q.state.data?.ports),
    meta: { errorTitle: 'Could not load public ports' },
  })
  const data = query.data
  // Only to offer another server, which only an administrator can list.
  const poolsQuery = useQuery({
    ...listPublicPortPoolsOptions(),
    enabled: isAdmin && data?.can_choose_server === true,
  })

  const refresh = () =>
    Promise.all([
      queryClient.invalidateQueries({ queryKey: options.queryKey }),
      queryClient.invalidateQueries({
        queryKey: listPublicPortPoolsOptions().queryKey,
      }),
    ])
  const noteRefusal = (error: unknown) => {
    if (httpStatusOf(error) === 403) {
      setWriteDenied(
        problemDetail(
          error,
          'You do not have permission to change this environment.'
        )
      )
    }
  }

  const redeploy = useMutation({
    mutationFn: () =>
      redeployCurrentDeployments(project.id, project.source_type, [
        environment,
      ]),
    meta: { errorTitle: 'Failed to start the redeploy' },
    onSuccess: (outcomes) => notifyRedeploy(outcomes, toast),
    onSettled: () =>
      Promise.all([
        refresh(),
        queryClient.invalidateQueries({
          queryKey: getProjectDeploymentsQueryKey({ path: { id: project.id } }),
        }),
      ]),
  })

  const deployed = environment.current_deployment_id != null
  const add = useMutation({
    ...createEnvironmentPublicPortMutation(),
    onSuccess: () => {
      setAdding(false)
      toast.success('Port added', {
        description: deployed
          ? 'It opens at the next deployment.'
          : 'It opens when this environment is first deployed.',
        action: deployed
          ? { label: 'Redeploy', onClick: () => redeploy.mutate() }
          : undefined,
      })
    },
    onError: noteRefusal,
    // A failed request can still have been applied, and a refusal can mean
    // what is on screen is out of date.
    onSettled: refresh,
  })

  const remove = useMutation({
    ...deleteEnvironmentPublicPortMutation(),
    onSuccess: (result) => {
      toast.success(
        result.freed
          ? `Removed ${removeTarget?.address ?? 'the port'}`
          : `Closing ${removeTarget?.address ?? 'the port'}`
      )
    },
    onError: (error) => {
      noteRefusal(error)
      toast.error('Could not remove the port', {
        description: problemDetail(error, 'The server refused the change.'),
      })
    },
    onSettled: () => {
      setRemoveTarget(null)
      return refresh()
    },
  })

  if (query.isPending) {
    return (
      <Section>
        <div className="space-y-3" aria-busy="true">
          <Skeleton className="h-14 w-full" />
          <Skeleton className="h-16 w-full" />
          <Skeleton className="h-16 w-full" />
        </div>
      </Section>
    )
  }

  if (!data) {
    return (
      <Section>
        <ErrorAlert
          title="Could not load public ports"
          description={problemDetail(
            query.error,
            'The public ports of this environment could not be loaded.'
          )}
          retry={() => query.refetch()}
          retrying={query.isFetching}
        />
      </Section>
    )
  }

  const servers = portServers(data, poolsQuery.data?.servers)
  const configured = servers.length > 0
  // Until the other servers are known, none of them being open is a guess.
  const findingServers = !configured && poolsQuery.isLoading
  const otherServersUnknown = !poolsQuery.data && poolsQuery.isError
  const blocked = data.blockers.length > 0
  const readOnly = writeDenied !== null

  return (
    <Section>
      <div className="space-y-4">
        {query.isError ? (
          <ErrorAlert
            title="Could not reload public ports"
            description={problemDetail(
              query.error,
              'Showing what was loaded before.'
            )}
            retry={() => query.refetch()}
            retrying={query.isFetching}
          />
        ) : null}
        {readOnly ? (
          <Callout tone="warning" title="Read-only">
            {writeDenied}
          </Callout>
        ) : null}

        {otherServersUnknown ? (
          <ErrorAlert
            title="Could not load the other servers"
            description={problemDetail(
              poolsQuery.error,
              'Another server may be able to open ports for this environment.'
            )}
            retry={() => poolsQuery.refetch()}
            retrying={poolsQuery.isFetching}
          />
        ) : null}

        {findingServers ? (
          <Skeleton className="h-14 w-full" aria-busy="true" />
        ) : configured ? (
          <>
            {data.capability.configured ? (
              <ServerLine server={data.server} isAdmin={isAdmin} />
            ) : null}
            {blocked ? (
              <Callout tone="warning" title="A public port cannot be added yet">
                <ul className="list-inside list-disc space-y-1">
                  {data.blockers.map((blocker) => (
                    <li key={`${blocker.code}:${blocker.message}`}>
                      {blocker.message}
                    </li>
                  ))}
                </ul>
              </Callout>
            ) : null}
            <div className="flex flex-col gap-2 sm:flex-row sm:items-center sm:justify-between">
              <p className="text-sm text-muted-foreground">
                {data.ports.length === 1
                  ? '1 port'
                  : `${data.ports.length} ports`}
              </p>
              <ActionButton
                type="button"
                size="sm"
                className="w-full aria-disabled:opacity-50 sm:w-auto"
                aria-disabled={blocked || readOnly}
                onClick={() => setAdding(true)}
              >
                <Plus className="h-4 w-4" />
                Add port
              </ActionButton>
            </div>
          </>
        ) : (
          <PublicPortsNotConfigured
            capability={data.capability}
            server={data.server}
            isAdmin={isAdmin}
            hasPorts={data.ports.length > 0}
          />
        )}

        {data.ports.length > 0 ? (
          <ul aria-label="Public ports" className="divide-y rounded-lg border">
            {data.ports.map((port) => (
              <PublicPortRow
                key={port.id}
                port={port}
                server={data.server}
                deployed={deployed}
                redeploying={redeploy.isPending}
                disabled={readOnly}
                onRedeploy={() => redeploy.mutate()}
                onRemove={() => setRemoveTarget(port)}
              />
            ))}
          </ul>
        ) : configured ? (
          <p className="rounded-lg border border-dashed p-4 text-sm text-muted-foreground">
            No public ports yet. Add one, for example <code>game</code> on
            container port <code>7777</code> over UDP, and clients connect to{' '}
            <code>{data.server.public_address ?? 'your-server'}:7777</code>.
          </p>
        ) : null}
      </div>

      <AddPublicPortDialog
        open={adding}
        data={data}
        servers={servers}
        losesData={!data.compose && !isComposePreset(project.preset ?? '')}
        onAdd={(body: CreatePublicPortRequest) =>
          add.mutateAsync({ path, body })
        }
        onClose={() => {
          if (!add.isPending) setAdding(false)
        }}
      />

      <ConfirmDeleteDialog
        open={removeTarget !== null}
        onOpenChange={(open) => {
          if (!open) setRemoveTarget(null)
        }}
        resourceType="public port"
        resourceName={
          removeTarget
            ? `${removeTarget.name} (${portLabel(removeTarget)})`
            : ''
        }
        verb="Remove"
        irreversible={false}
        consequences={
          removeTarget
            ? removePortConsequence(removeTarget, data.ports)
            : undefined
        }
        isPending={remove.isPending}
        onConfirm={() => {
          if (removeTarget) {
            remove.mutate({ path: { ...path, port_id: removeTarget.id } })
          }
        }}
      />
    </Section>
  )
}

function ServerLine({
  server,
  isAdmin,
}: {
  server: PublicPortServer
  isAdmin: boolean
}) {
  return (
    <>
      <p className="text-sm text-muted-foreground [overflow-wrap:anywhere]">
        On <span className="font-medium text-foreground">{server.name}</span>.
        Ports you can use: {formatPortRanges(server.pool)}.
        {server.public_address
          ? ` Clients connect to ${server.public_address}.`
          : ''}
      </p>
      {server.public_address_configured ? null : (
        <Callout tone="info" title="Check the address clients use">
          <p>
            No public address is set for this server, so the addresses below may
            not be the ones clients can reach.
          </p>
          {isAdmin ? (
            <p className="mt-1">
              <Link
                to={publicPortsSettingsPath(server.node_id)}
                className="underline"
              >
                Set the address
              </Link>
            </p>
          ) : null}
        </Callout>
      )}
    </>
  )
}

function Section({ children }: { children: ReactNode }) {
  return (
    <SettingsSection
      id="setting-environment-public-ports"
      title="Public ports"
      description="Let players and other clients connect directly over TCP or UDP."
      icon={Network}
    >
      {children}
    </SettingsSection>
  )
}
