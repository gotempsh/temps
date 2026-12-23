// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  getOutboundConnectionsOptions,
  getOutboundConnectionsQueryKey,
  getPublicIpQueryKey,
  getTelemetrySettingsQueryKey,
  updatePrivateServerMutation,
} from '@/api/client/@tanstack/react-query.gen'
import type {
  OutboundConnection,
  OutboundConnectionsResponse,
} from '@/api/client/types.gen'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { CopyButton } from '@/components/ui/copy-button'
import {
  Form,
  FormControl,
  FormField,
  FormItem,
  FormLabel,
  FormMessage,
} from '@/components/ui/form'
import { Input } from '@/components/ui/input'
import { Skeleton } from '@/components/ui/skeleton'
import { Switch } from '@/components/ui/switch'
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@/components/ui/table'
import { useBreadcrumbs } from '@/contexts/BreadcrumbContext'
import { usePageTitle } from '@/hooks/usePageTitle'
import {
  firewallAllowlist,
  groupDestinations,
} from '@/lib/outbound-connections'
import { problemDetail } from '@/lib/api-problem'
import { zodResolver } from '@hookform/resolvers/zod'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Callout, PageHeader, SettingsGroup } from '@temps-sdk/ds'
import { RefreshCw } from 'lucide-react'
import { useEffect } from 'react'
import { useForm, useWatch } from 'react-hook-form'
import { toast } from 'sonner'
import { z } from 'zod'

const schema = z.object({
  enabled: z.boolean(),
  publicAddress: z
    .string()
    .trim()
    .refine(
      (value) =>
        value === '' || z.union([z.ipv4(), z.ipv6()]).safeParse(value).success,
      'Enter an IPv4 or IPv6 address'
    ),
})

type PrivateServerForm = z.infer<typeof schema>

function formValues(status: OutboundConnectionsResponse): PrivateServerForm {
  return {
    enabled: status.private_server,
    publicAddress: status.public_address ?? '',
  }
}

function PrivateServerSection({
  status,
}: {
  status: OutboundConnectionsResponse
}) {
  const queryClient = useQueryClient()
  const form = useForm<PrivateServerForm>({
    resolver: zodResolver(schema),
    values: formValues(status),
    // Another read of the setting must not wipe what is being typed.
    resetOptions: { keepDirtyValues: true, keepDirty: true },
  })
  const update = useMutation({
    ...updatePrivateServerMutation(),
    onSuccess: async (saved) => {
      // A read that started before the save must not replace its answer.
      const queryKey = getOutboundConnectionsQueryKey()
      await queryClient.cancelQueries({ queryKey })
      queryClient.setQueryData(queryKey, saved)
      // `reset` applies `resetOptions` too, which would keep the edits.
      form.reset(formValues(saved), {
        keepDirtyValues: false,
        keepDirty: false,
      })
      // What other pages show of this setting.
      for (const key of [
        ['platform-settings'],
        getTelemetrySettingsQueryKey(),
        getPublicIpQueryKey(),
      ]) {
        void queryClient.invalidateQueries({ queryKey: key })
      }
      toast.success(
        saved.private_server
          ? 'Temps no longer makes calls on its own'
          : 'Temps may make its own calls'
      )
    },
    onError: (error) => {
      toast.error(
        `Setting not saved: ${problemDetail(error, 'the server did not say why')}`
      )
    },
  })
  // Read while rendering: the form only tracks the state that is.
  const { isDirty, dirtyFields } = form.formState
  const enabled = useWatch({ control: form.control, name: 'enabled' })
  const publicAddress = useWatch({
    control: form.control,
    name: 'publicAddress',
  })

  return (
    <SettingsGroup
      title="Private server"
      description="Stop the calls Temps makes on its own. What you connected keeps working."
    >
      <Form {...form}>
        <form
          className="space-y-4"
          onSubmit={form.handleSubmit((values) => {
            // Only what was edited: somebody else may have changed the rest.
            update.mutate({
              body: {
                ...(dirtyFields.enabled && { enabled: values.enabled }),
                ...(dirtyFields.publicAddress && {
                  public_address: values.publicAddress || null,
                }),
              },
            })
          })}
        >
          {/* Not editable while saving: the answer replaces what is shown. */}
          <fieldset disabled={update.isPending} className="space-y-4">
            <FormField
              control={form.control}
              name="enabled"
              render={({ field }) => (
                <FormItem className="flex items-center justify-between gap-4 rounded-lg border p-3">
                  <FormLabel>Private server</FormLabel>
                  <FormControl>
                    <Switch
                      checked={field.value}
                      onCheckedChange={field.onChange}
                    />
                  </FormControl>
                </FormItem>
              )}
            />
            <FormField
              control={form.control}
              name="publicAddress"
              render={({ field }) => (
                <FormItem>
                  <FormLabel>Public address</FormLabel>
                  <FormControl>
                    <Input
                      {...field}
                      placeholder={
                        enabled ? '203.0.113.7' : 'Looked up when needed'
                      }
                    />
                  </FormControl>
                  <FormMessage />
                </FormItem>
              )}
            />
            {enabled && !publicAddress.trim() ? (
              <Callout tone="info" title="No public address">
                DNS checks cannot tell where this server is until you enter one.
              </Callout>
            ) : null}
          </fieldset>
          <Button type="submit" disabled={!isDirty || update.isPending}>
            {update.isPending ? 'Saving…' : 'Save'}
          </Button>
        </form>
      </Form>
    </SettingsGroup>
  )
}

function DestinationRow({ destination }: { destination: OutboundConnection }) {
  return (
    <TableRow>
      <TableCell className="align-top whitespace-normal">
        <div className="flex flex-wrap items-center gap-2 text-sm font-medium">
          {destination.title}
          {destination.stopped ? (
            <Badge variant="secondary">Stopped</Badge>
          ) : null}
        </div>
        <p className="text-xs text-muted-foreground">{destination.purpose}</p>
        <ul className="mt-1 font-mono text-xs [overflow-wrap:anywhere] @xl:hidden">
          {destination.hosts.map((host) => (
            <li key={host}>{host}</li>
          ))}
          <li className="text-muted-foreground">
            {destination.ports.join(', ')}
          </li>
        </ul>
        <p className="mt-1 text-xs text-muted-foreground">
          {destination.when}.
        </p>
        <p className="mt-1 text-xs text-muted-foreground">
          Stopped by: {destination.stopped_by}
        </p>
      </TableCell>
      <TableCell className="hidden align-top whitespace-normal @xl:table-cell">
        <ul className="font-mono text-xs [overflow-wrap:anywhere]">
          {destination.hosts.map((host) => (
            <li key={host}>{host}</li>
          ))}
        </ul>
        <span className="text-xs text-muted-foreground">
          {destination.ports.join(', ')}
        </span>
      </TableCell>
    </TableRow>
  )
}

function DestinationTables({
  status,
}: {
  status: OutboundConnectionsResponse
}) {
  return (
    <section className="space-y-4" aria-labelledby="outbound-addresses">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div>
          <h2 id="outbound-addresses" className="text-base font-medium">
            Addresses
          </h2>
          <p className="text-xs text-muted-foreground">
            For a firewall, add the addresses you entered yourself, such as an
            S3 endpoint or an SMTP server.
          </p>
        </div>
        <CopyButton
          value={firewallAllowlist(status.destinations)}
          variant="outline"
          size="sm"
          label="Copy hosts and ports for a firewall"
        >
          Copy allow-list
        </CopyButton>
      </div>
      {groupDestinations(status.destinations).map((group) => (
        <div
          key={group.trigger}
          className="@container rounded-lg border bg-card text-card-foreground"
        >
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>{group.label}</TableHead>
                <TableHead className="hidden w-2/5 @xl:table-cell">
                  Hosts
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {group.destinations.map((destination) => (
                <DestinationRow
                  key={destination.id}
                  destination={destination}
                />
              ))}
            </TableBody>
          </Table>
        </div>
      ))}
    </section>
  )
}

function LoadingState() {
  return (
    <div
      role="status"
      aria-label="Loading outgoing connections"
      className="space-y-4"
    >
      <Skeleton className="h-12 w-full" />
      <Skeleton className="h-9 w-full" />
      <Skeleton className="h-64 w-full" />
    </div>
  )
}

export function OutboundConnectionsPage() {
  const { setBreadcrumbs } = useBreadcrumbs()

  useEffect(() => {
    setBreadcrumbs([
      { label: 'Settings', href: '/settings' },
      { label: 'Outgoing connections' },
    ])
  }, [setBreadcrumbs])

  usePageTitle('Outgoing connections')

  const query = useQuery({ ...getOutboundConnectionsOptions(), retry: false })

  return (
    <div className="w-full min-w-0 space-y-6">
      <PageHeader
        title="Outgoing connections"
        description="Every address this server contacts, and what stops it."
      />
      {query.isPending ? <LoadingState /> : null}
      {query.isError ? (
        <Callout tone="error" title="Could not load the outgoing connections">
          <p>{problemDetail(query.error, 'The server did not say why.')}</p>
          <Button
            variant="outline"
            size="sm"
            className="mt-2"
            onClick={() => void query.refetch()}
          >
            <RefreshCw className="size-4" aria-hidden="true" />
            Retry
          </Button>
        </Callout>
      ) : null}
      {query.data ? (
        <div className="space-y-10">
          <PrivateServerSection status={query.data} />
          <DestinationTables status={query.data} />
        </div>
      ) : null}
    </div>
  )
}
