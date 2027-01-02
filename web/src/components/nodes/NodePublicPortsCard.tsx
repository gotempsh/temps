// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useEffect, useState } from 'react'
import { useForm, useWatch } from 'react-hook-form'
import { zodResolver } from '@hookform/resolvers/zod'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import {
  Button as ActionButton,
  Callout,
  Disclosure,
  Field,
  SaveRow,
  Status,
} from '@temps-sdk/ds'
import { Network } from 'lucide-react'
import { Link, useLocation } from 'react-router'
import { toast } from 'sonner'
import {
  getEnvironmentPublicPortsQueryKey,
  listPublicPortPoolsOptions,
  updatePublicPortPoolMutation,
} from '@/api/client/@tanstack/react-query.gen'
import type {
  NodeInfoResponse,
  PublicPortInUse,
  PublicPortPool,
} from '@/api/client/types.gen'
import { QueryErrorAlert } from '@/components/nodes/mesh-ui'
import { PublicPortsSetting } from '@/components/project/settings/environments/PublicPortsNotConfigured'
import { AdminOnlyNote } from '@/components/ui/admin-only-note'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from '@/components/ui/card'
import { Input } from '@/components/ui/input'
import { ResponsivePagination } from '@/components/ui/responsive-pagination'
import { Skeleton } from '@/components/ui/skeleton'
import { useClampedPage } from '@/hooks/useClampedPage'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'
import { problemDetail } from '@/lib/api-problem'
import { NODE_LIST_REFRESH_MS } from '@/lib/node-list-refresh'
import {
  formatPortRange,
  formatPortRanges,
  poolBody,
  poolSchema,
  portLabel,
  publicPortStatus,
  SUGGESTED_POOL,
  type PoolValues,
} from '@/lib/public-ports'
import { refetchUnlessRefused } from '@/lib/query-retry'
import { queryKeyPrefix } from '@/lib/refresh'
import { scrollToElementId } from '@/lib/scroll-to-element'
import { addressScope } from '@/lib/worker-ingress'

const CARD_ID = 'public-ports'
const PAGE_SIZE = 20

/**
 * Which ports this server opens for projects (ADR-143), the address their
 * clients are given, and who uses them.
 */
export function NodePublicPortsCard({
  node,
}: {
  node: Pick<NodeInfoResponse, 'id' | 'name' | 'role'>
}) {
  const isAdmin = useIsInstanceAdmin()
  const query = useQuery({
    ...listPublicPortPoolsOptions(),
    enabled: isAdmin,
    refetchInterval: refetchUnlessRefused(NODE_LIST_REFRESH_MS),
    meta: { errorTitle: 'Could not load public ports' },
  })
  const pool = query.data?.servers.find((server) => server.node_id === node.id)

  // The link from an environment's settings names this card.
  const { hash } = useLocation()
  const settled = !isAdmin || !query.isPending
  useEffect(() => {
    if (hash !== `#${CARD_ID}` || !settled) return
    const frame = requestAnimationFrame(() => scrollToElementId(CARD_ID))
    return () => cancelAnimationFrame(frame)
  }, [hash, settled])

  return (
    <Card id={CARD_ID} className="scroll-mt-20">
      <CardHeader>
        <CardTitle className="flex items-center gap-2">
          <Network className="h-4 w-4" />
          Public ports
        </CardTitle>
        <CardDescription>
          TCP and UDP ports that projects can open on this server.
        </CardDescription>
      </CardHeader>
      <CardContent className="space-y-4">
        {!isAdmin ? <AdminOnlyNote action="open ports on a server" /> : null}
        {isAdmin && query.isPending ? (
          <div className="space-y-2" aria-busy="true">
            <Skeleton className="h-10 w-full" />
            <Skeleton className="h-10 w-full" />
          </div>
        ) : null}
        {query.isError ? (
          <QueryErrorAlert
            title="Could not load public ports"
            error={query.error}
            onRetry={() => void query.refetch()}
            retrying={query.isFetching}
          />
        ) : null}
        {query.data && !pool ? (
          <p className="text-sm text-muted-foreground">
            {node.name} does not run projects, so it opens no ports for them.
          </p>
        ) : null}
        {pool ? <PoolDetails key={pool.node_id} pool={pool} /> : null}
      </CardContent>
    </Card>
  )
}

function PoolDetails({ pool }: { pool: PublicPortPool }) {
  const code = pool.capability.reason_code
  if (code === 'no_workloads') {
    return (
      <>
        <p className="text-sm text-muted-foreground">
          {pool.capability.reason}
        </p>
        {pool.ports.length > 0 ? <PortsInUse ports={pool.ports} /> : null}
      </>
    )
  }
  if (code === 'turned_off' || code === 'denied_by_host_policy') {
    return (
      <>
        <Callout
          tone={code === 'turned_off' ? 'info' : 'warning'}
          title={
            code === 'turned_off'
              ? `Public ports are off on ${pool.name}`
              : `${pool.name} refuses public ports`
          }
        >
          <div className="space-y-2">
            <p>{pool.capability.reason}</p>
            {code === 'turned_off' ? <PublicPortsSetting /> : null}
            <p>
              Example: a game server listening on <code>7777/udp</code>, reached
              at <code>play.example.com:7777</code>.
            </p>
          </div>
        </Callout>
        {pool.ports.length > 0 ? <PortsInUse ports={pool.ports} /> : null}
      </>
    )
  }
  return (
    <>
      <PoolForm pool={pool} />
      <p className="text-sm text-muted-foreground">
        Docker opens these ports itself, so <code>ufw</code> may not block them.
        Open them in your cloud firewall too. IPv4 only.
      </p>
      <PortsInUse ports={pool.ports} />
    </>
  )
}

/** Nobody saved this server's ports yet, not even to clear them. */
function neverSaved(pool: PublicPortPool): boolean {
  return pool.revision === 0
}

function valuesOf(pool: PublicPortPool): PoolValues {
  return {
    // Only a first offer: a pool that was cleared stays cleared until ports
    // are typed in again, whatever else is saved.
    ports: neverSaved(pool) ? SUGGESTED_POOL : formatPortRanges(pool.ranges),
    publicAddress: pool.public_address ?? '',
    publishAddress: pool.publish_address ?? '',
  }
}

const POOL_CHANGED_PROBLEM = 'https://temps.sh/probs/public-port-pool-changed'

function isPoolChanged(error: unknown): boolean {
  return (error as { type?: unknown } | null)?.type === POOL_CHANGED_PROBLEM
}

/** What is saved, in a line. */
function describePool(pool: PublicPortPool): string {
  return [
    formatPortRanges(pool.ranges) || 'no ports',
    pool.public_address ? `address for clients ${pool.public_address}` : '',
    pool.publish_address ? `published on ${pool.publish_address}` : '',
  ]
    .filter(Boolean)
    .join(', ')
}

function PoolForm({ pool }: { pool: PublicPortPool }) {
  const queryClient = useQueryClient()
  const empty = pool.ranges.length === 0
  const form = useForm<PoolValues>({
    resolver: zodResolver(poolSchema),
    // Follows what the server holds, except a field being edited.
    values: valuesOf(pool),
    resetOptions: { keepDirtyValues: true },
  })
  const { errors, dirtyFields } = form.formState
  const publicAddress = useWatch({
    control: form.control,
    name: 'publicAddress',
  }).trim()
  const scope = publicAddress ? addressScope(publicAddress) : undefined
  // The pool the edit started from. A refresh while typing brings in what
  // somebody else saved, and saving over it has to be a choice.
  const [revision, setRevision] = useState(pool.revision)
  // Not `isDirty`, which is false for a moment when a refresh comes in: a
  // click on Save would be lost then.
  const editing = Object.keys(dirtyFields).length > 0
  if (!editing && revision !== pool.revision) setRevision(pool.revision)

  const save = useMutation({
    ...updatePublicPortPoolMutation(),
    meta: { errorTitle: 'Could not save the ports' },
    onSuccess: (saved) => {
      queryClient.setQueryData(
        listPublicPortPoolsOptions().queryKey,
        (previous) =>
          previous && {
            servers: previous.servers.map((server) =>
              server.node_id === saved.node_id ? saved : server
            ),
          }
      )
      form.reset(valuesOf(saved))
      setRevision(saved.revision)
      toast.success(`Ports on ${pool.name} saved`)
    },
    onSettled: async (_saved, error) => {
      await Promise.all([
        queryClient.invalidateQueries({
          queryKey: listPublicPortPoolsOptions().queryKey,
        }),
        queryClient.invalidateQueries({
          queryKey: queryKeyPrefix(getEnvironmentPublicPortsQueryKey),
        }),
      ])
      // The refusal now shows what is saved, so saving again replaces that.
      if (isPoolChanged(error)) {
        const servers = queryClient.getQueryData(
          listPublicPortPoolsOptions().queryKey
        )?.servers
        const now = servers?.find((server) => server.node_id === pool.node_id)
        if (now) setRevision(now.revision)
      }
    },
  })
  const submit = form.handleSubmit((values) =>
    save.mutate({
      path: { node_id: pool.node_id },
      body: poolBody(values, revision),
    })
  )

  return (
    <form noValidate className="space-y-4" onSubmit={submit}>
      {empty ? (
        <p className="text-sm">
          No ports are open for projects on this server.
        </p>
      ) : null}
      {pool.capability.reason_code === 'no_address' ? (
        <Callout tone="warning">{pool.capability.reason}</Callout>
      ) : null}
      <Field
        label="Ports"
        description={`Ports and ranges, separated by commas. Not ${formatPortRange(pool.ephemeral_range)}, which this server uses for its own connections.`}
        error={errors.ports?.message}
      >
        {(control) => (
          <Input
            {...control}
            {...form.register('ports')}
            className="font-mono"
            placeholder={`${SUGGESTED_POOL}, 25565`}
            autoComplete="off"
          />
        )}
      </Field>
      <Field
        label="Address for clients"
        optional
        description="What clients type: a public IP or a hostname. Set it when the public IP is not on the server itself, as on many clouds."
        error={errors.publicAddress?.message}
      >
        {(control) => (
          <Input
            {...control}
            {...form.register('publicAddress')}
            placeholder={pool.effective_publish_address ?? 'play.example.com'}
            autoComplete="off"
          />
        )}
      </Field>
      {scope !== undefined && scope !== 'public' ? (
        <p className="text-sm text-muted-foreground" role="status">
          Clients on the internet cannot reach {publicAddress}. Use it only for
          clients on your own network.
        </p>
      ) : null}
      <Disclosure label="Publish on one address">
        <Field
          label="Publish on"
          optional
          description="The address of this server that ports are opened on."
          error={errors.publishAddress?.message}
        >
          {(control) => (
            <Input
              {...control}
              {...form.register('publishAddress')}
              placeholder={
                pool.effective_publish_address
                  ? `Automatic (${pool.effective_publish_address})`
                  : 'Automatic'
              }
              autoComplete="off"
            />
          )}
        </Field>
      </Disclosure>
      {errors.publishAddress?.message ? (
        // The field above may be folded away.
        <p className="text-sm text-destructive" role="alert">
          Publish on: {errors.publishAddress.message}
        </p>
      ) : null}
      {save.isError ? (
        <Callout tone="error" title="Could not save the ports">
          {isPoolChanged(save.error) ? (
            <p>
              Somebody else changed these ports while you were editing. Now
              saved: {describePool(pool)}. Save again to replace it with what is
              above.
            </p>
          ) : (
            problemDetail(save.error, 'The server refused the change.')
          )}
        </Callout>
      ) : null}
      {neverSaved(pool) ? (
        <ActionButton
          type="submit"
          size="sm"
          className="w-full sm:w-auto"
          busy={save.isPending}
          busyLabel="Saving…"
        >
          Open ports
        </ActionButton>
      ) : (
        <SaveRow dirty={editing} saving={save.isPending} />
      )}
    </form>
  )
}

function PortsInUse({ ports }: { ports: PublicPortInUse[] }) {
  const [page, setPage] = useState(1)
  useClampedPage(page, setPage, ports.length, PAGE_SIZE)
  const shown = ports.slice((page - 1) * PAGE_SIZE, page * PAGE_SIZE)
  return (
    <div className="space-y-2">
      <h4 className="text-sm font-medium">In use</h4>
      {ports.length === 0 ? (
        <p className="text-sm text-muted-foreground">
          No project uses a port here yet.
        </p>
      ) : (
        <ul aria-label="Ports in use" className="divide-y rounded-lg border">
          {shown.map((port) => (
            <PortInUseRow key={port.id} port={port} />
          ))}
        </ul>
      )}
      {ports.length > PAGE_SIZE ? (
        <ResponsivePagination
          page={page}
          pageSize={PAGE_SIZE}
          total={ports.length}
          totalPages={Math.ceil(ports.length / PAGE_SIZE)}
          onPageChange={setPage}
          ariaLabel="Ports in use pagination"
        />
      ) : null}
    </div>
  )
}

function PortInUseRow({ port }: { port: PublicPortInUse }) {
  const status = publicPortStatus(port)
  const owner = port.environment_name
    ? `${port.project_name} · ${port.environment_name}`
    : port.project_name
  const settings =
    port.environment_id == null
      ? `/projects/${port.project_slug}`
      : `/projects/${port.project_slug}/environments/${port.environment_id}?view=settings#setting-environment-public-ports`
  return (
    <li className="flex flex-wrap items-center gap-x-3 gap-y-1 p-3 text-sm">
      <span className="font-mono">{portLabel(port)}</span>
      <Link to={settings} className="underline [overflow-wrap:anywhere]">
        {owner}
      </Link>
      <Status
        className="ml-auto"
        tone={status.tone}
        label={status.label}
        variant="dot"
      />
    </li>
  )
}
