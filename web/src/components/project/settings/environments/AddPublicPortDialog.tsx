// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useMemo, type ReactNode } from 'react'
import { useForm, useWatch } from 'react-hook-form'
import { zodResolver } from '@hookform/resolvers/zod'
import { Button as ActionButton, Callout } from '@temps-sdk/ds'
import type {
  CreatePublicPortRequest,
  PublicPortsResponse,
  SuggestedPublicPort,
} from '@/api/client/types.gen'
import { Button } from '@/components/ui/button'
import { Checkbox } from '@/components/ui/checkbox'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import {
  Form,
  FormControl,
  FormDescription,
  FormField,
  FormItem,
  FormLabel,
  FormMessage,
} from '@/components/ui/form'
import { Input } from '@/components/ui/input'
import { NumberInput } from '@/components/ui/number-input'
import { SegmentedControl } from '@/components/ui/segmented-control'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { openSettingsSection } from '@/hooks/useOpenSectionFromHash'
import { problemDetail } from '@/lib/api-problem'
import {
  addPortBody,
  addPortSchema,
  defaultPortName,
  formatPortRanges,
  PORT_TAKEN_PROBLEM,
  portInPool,
  type AddPortValues,
  type PortServer,
} from '@/lib/public-ports'

const PROTOCOLS = [
  { value: 'tcp', label: 'TCP' },
  { value: 'udp', label: 'UDP' },
  { value: 'both', label: 'TCP and UDP' },
] as const

type Props = {
  data: PublicPortsResponse
  /** Where the port can be opened; the first is the default. */
  servers: PortServer[]
  /** An image on a worker loses its data at every deployment. */
  losesData: boolean
  /** Resolves once the port is claimed; a refusal is shown in the form. */
  onAdd: (body: CreatePublicPortRequest) => Promise<unknown>
  onClose: () => void
}

/** The form that claims a port, with what opening one means. */
export function AddPublicPortDialog({
  open,
  onClose,
  ...props
}: Props & { open: boolean }) {
  return (
    <Dialog
      open={open}
      onOpenChange={(next) => {
        if (!next) onClose()
      }}
    >
      <DialogContent className="max-h-[90dvh] overflow-y-auto">
        <DialogHeader>
          <DialogTitle>Add port</DialogTitle>
          <DialogDescription>
            Clients connect to this port directly.
          </DialogDescription>
        </DialogHeader>
        {/* Radix mounts this with the dialog, so each opening starts clean. */}
        <AddPublicPortForm {...props} onClose={onClose} />
      </DialogContent>
    </Dialog>
  )
}

function AddPublicPortForm({
  data,
  servers,
  losesData,
  onAdd,
  onClose,
}: Props) {
  const needsAcknowledgement = data.unprotected_by.length > 0
  const schema = useMemo(
    () =>
      addPortSchema({
        servers,
        needsService: data.compose && data.services.length !== 1,
        needsAcknowledgement,
      }),
    [servers, data.compose, data.services.length, needsAcknowledgement]
  )
  const form = useForm<AddPortValues>({
    resolver: zodResolver(schema),
    defaultValues: {
      serverId: servers[0]?.nodeId ?? data.server.node_id,
      serviceName:
        data.services.length === 1 ? (data.services[0].name ?? '') : '',
      transport: 'udp',
      containerPort: Number.NaN,
      publicPort: Number.NaN,
      name: defaultPortName(data.ports, undefined),
      acknowledged: false,
    },
  })
  const serverId = useWatch({ control: form.control, name: 'serverId' })
  const serviceName = useWatch({ control: form.control, name: 'serviceName' })
  const server = servers.find((s) => s.nodeId === serverId)
  const suggestions =
    data.services.find((service) => (service.name ?? '') === serviceName)
      ?.suggested_ports ?? []
  // Read while rendering: react-hook-form only tracks what a render reads.
  const { dirtyFields, errors, isSubmitted, isSubmitting } = form.formState

  /** The container's own port is offered where the server gives it out. */
  const suggestPublicPort = (port: number, on: PortServer | undefined) => {
    if (dirtyFields.publicPort) return
    form.setValue(
      'publicPort',
      on && portInPool(port, on.pool) ? port : Number.NaN,
      { shouldValidate: isSubmitted }
    )
  }

  const setServer = (nodeId: number) => {
    form.setValue('serverId', nodeId, { shouldDirty: true })
    suggestPublicPort(
      form.getValues('containerPort'),
      servers.find((s) => s.nodeId === nodeId)
    )
  }

  /** Fill what follows from the container port, unless it was typed. */
  const setContainerPort = (port: number | undefined) => {
    form.setValue('containerPort', port ?? Number.NaN, {
      shouldValidate: isSubmitted,
    })
    suggestPublicPort(port ?? Number.NaN, server)
    if (!dirtyFields.name) {
      form.setValue('name', defaultPortName(data.ports, port))
    }
  }

  const use = (suggestion: SuggestedPublicPort) => {
    setContainerPort(suggestion.container_port)
    form.setValue('transport', suggestion.transport)
  }

  const submit = form.handleSubmit(async (values) => {
    try {
      await onAdd(addPortBody(values, data))
    } catch (error) {
      const detail = problemDetail(error, 'The server refused the port.')
      // Another refusal, such as a server with no free port left, is not
      // solved by leaving the port to Temps.
      if ((error as { type?: unknown })?.type === PORT_TAKEN_PROBLEM) {
        form.setError('publicPort', {
          message: `${detail}${/[.!?]$/.test(detail) ? '' : '.'} Leave it empty to get a free port.`,
        })
      } else {
        form.setError('root', { message: detail })
      }
    }
  })

  return (
    <Form {...form}>
      <form noValidate className="space-y-4" onSubmit={submit}>
        {servers.length > 1 ? (
          <FormField
            control={form.control}
            name="serverId"
            render={({ field }) => (
              <FormItem>
                <FormLabel>Server</FormLabel>
                <Select
                  value={String(field.value)}
                  onValueChange={(value) => setServer(Number(value))}
                >
                  <FormControl>
                    <SelectTrigger>
                      <SelectValue />
                    </SelectTrigger>
                  </FormControl>
                  <SelectContent>
                    {servers.map((option) => (
                      <SelectItem
                        key={option.nodeId}
                        value={String(option.nodeId)}
                      >
                        {option.name} ({formatPortRanges(option.pool)})
                      </SelectItem>
                    ))}
                  </SelectContent>
                </Select>
                <FormMessage />
              </FormItem>
            )}
          />
        ) : null}

        {/* Services are read from what runs, so before the first deployment
            only the user knows their names. */}
        {data.compose && data.services.length === 0 ? (
          <FormField
            control={form.control}
            name="serviceName"
            render={({ field }) => (
              <FormItem>
                <FormLabel>Service</FormLabel>
                <FormControl>
                  <Input placeholder="server" autoComplete="off" {...field} />
                </FormControl>
                <FormDescription>
                  The service that listens on the port, by its name in your
                  Compose file.
                </FormDescription>
                <FormMessage />
              </FormItem>
            )}
          />
        ) : null}

        {data.compose && data.services.length > 1 ? (
          <FormField
            control={form.control}
            name="serviceName"
            render={({ field }) => (
              <FormItem>
                <FormLabel>Service</FormLabel>
                <Select value={field.value} onValueChange={field.onChange}>
                  <FormControl>
                    <SelectTrigger>
                      <SelectValue placeholder="Choose a service" />
                    </SelectTrigger>
                  </FormControl>
                  <SelectContent>
                    {data.services.map((service) =>
                      service.name ? (
                        <SelectItem key={service.name} value={service.name}>
                          {service.name}
                        </SelectItem>
                      ) : null
                    )}
                  </SelectContent>
                </Select>
                <FormMessage />
              </FormItem>
            )}
          />
        ) : null}

        {suggestions.length > 0 ? (
          <div className="space-y-2">
            <p className="text-sm text-muted-foreground">Found in your image</p>
            <div className="flex flex-wrap gap-2">
              {suggestions.map((suggestion) => {
                const text = `${suggestion.container_port}/${suggestion.transport}`
                return (
                  <Button
                    key={text}
                    type="button"
                    variant="outline"
                    size="sm"
                    className="font-mono"
                    onClick={() => use(suggestion)}
                  >
                    {text}
                  </Button>
                )
              })}
            </div>
          </div>
        ) : null}

        <FormField
          control={form.control}
          name="containerPort"
          render={({ field }) => (
            <FormItem>
              <FormLabel>Container port</FormLabel>
              <FormControl>
                <NumberInput
                  min={1}
                  max={65535}
                  placeholder="7777"
                  name={field.name}
                  ref={field.ref}
                  onBlur={field.onBlur}
                  value={field.value}
                  onValueChange={setContainerPort}
                />
              </FormControl>
              <FormDescription>
                Where your server listens inside the container.
              </FormDescription>
              <FormMessage />
            </FormItem>
          )}
        />

        <FormField
          control={form.control}
          name="transport"
          render={({ field }) => (
            <FormItem>
              <p className="text-sm font-medium">Protocol</p>
              <SegmentedControl
                label="Protocol"
                value={field.value}
                onValueChange={field.onChange}
                options={PROTOCOLS}
              />
              <FormMessage />
            </FormItem>
          )}
        />

        <FormField
          control={form.control}
          name="publicPort"
          render={({ field }) => (
            <FormItem>
              <FormLabel>Public port (optional)</FormLabel>
              <FormControl>
                <NumberInput
                  min={1}
                  max={65535}
                  placeholder="Assigned automatically"
                  name={field.name}
                  ref={field.ref}
                  onBlur={field.onBlur}
                  value={field.value}
                  onValueChange={(value) => field.onChange(value ?? Number.NaN)}
                />
              </FormControl>
              <FormDescription>
                Leave empty to get a free port.
                {server
                  ? ` Ports you can use: ${formatPortRanges(server.pool)}.`
                  : ''}
              </FormDescription>
              <FormMessage />
            </FormItem>
          )}
        />

        <FormField
          control={form.control}
          name="name"
          render={({ field }) => (
            <FormItem>
              <FormLabel>Name</FormLabel>
              <FormControl>
                <Input placeholder="game" autoComplete="off" {...field} />
              </FormControl>
              <FormMessage />
            </FormItem>
          )}
        />

        <Consequences
          data={data}
          server={server}
          losesData={losesData && server?.nodeId !== 0}
          onShowStopTimeout={() => {
            onClose()
            // The page does not scroll until the dialog has let go of it.
            requestAnimationFrame(() =>
              openSettingsSection('setting-environment-stop-timeout')
            )
          }}
        />

        {needsAcknowledgement ? (
          <FormField
            control={form.control}
            name="acknowledged"
            render={({ field }) => (
              <FormItem className="space-y-2">
                <Callout tone="warning" title="Not protected by the proxy">
                  These are on and will not apply to this port:{' '}
                  {data.unprotected_by.join(', ')}. Anyone who can reach{' '}
                  {server?.publicAddress ?? 'the server'} can connect.
                </Callout>
                <div className="flex items-start gap-2">
                  <FormControl>
                    <Checkbox
                      checked={field.value}
                      onCheckedChange={(value) =>
                        field.onChange(value === true)
                      }
                    />
                  </FormControl>
                  <FormLabel>
                    I understand this port is open to the internet.
                  </FormLabel>
                </div>
                <FormMessage />
              </FormItem>
            )}
          />
        ) : (
          <p className="text-sm text-muted-foreground">
            Traffic goes straight to your container, not through the Temps
            proxy.
          </p>
        )}

        {errors.root?.message ? (
          <Callout tone="error" title="Could not add the port">
            {errors.root.message}
          </Callout>
        ) : null}

        <DialogFooter>
          <Button
            type="button"
            variant="outline"
            disabled={isSubmitting}
            onClick={onClose}
          >
            Cancel
          </Button>
          <ActionButton type="submit" busy={isSubmitting} busyLabel="Adding…">
            Add port
          </ActionButton>
        </DialogFooter>
      </form>
    </Form>
  )
}

/** What a public port changes about how this environment runs. */
function Consequences({
  data,
  server,
  losesData,
  onShowStopTimeout,
}: {
  data: PublicPortsResponse
  server: PortServer | undefined
  losesData: boolean
  onShowStopTimeout: () => void
}): ReactNode {
  // All of it already holds once the environment has a port.
  if (data.ports.length > 0) return null
  return (
    <>
      <p className="text-sm text-muted-foreground">
        This environment will run one replica on{' '}
        {server?.name ?? data.server.name}.
      </p>
      <Callout tone="warning" title="Deployments will have downtime">
        Each deployment stops the running container before starting the new one.
        It gets {data.stop_timeout_seconds} seconds to save and exit (
        <button type="button" className="underline" onClick={onShowStopTimeout}>
          stop timeout
        </button>
        ). Back up saved data before an upgrade: rolling back does not undo
        changes to it.
      </Callout>
      {losesData ? (
        <Callout tone="info">
          On a worker server, only Compose projects keep data between
          deployments.
        </Callout>
      ) : null}
    </>
  )
}
