// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ExternalServiceInfo } from '@/api/client/types.gen'
import { Button } from '@/components/ui/button'
import { ChoiceList, type Choice } from '@/components/ui/choice-list'
import { CopyButton } from '@/components/ui/copy-button'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { Skeleton } from '@/components/ui/skeleton'
import { useAllServices } from '@/hooks/useAllServices'
import type { useAddPluginFromImage } from '@/hooks/usePlugins'
import type { PluginImageChoice } from '@/lib/add-plugin-navigation'
import {
  PLUGIN_DATABASE_ENGINES,
  PLUGIN_DATABASE_ENGINE_NAMES,
  PLUGIN_DEFAULT_PORT,
  PLUGIN_SERVICE_NAME_MAX,
  imagePinnedByDigest,
  isPluginDatabaseEngine,
  pluginDatabaseName,
  pluginImageCommand,
  pluginImageSteps,
  pluginServiceName,
  type PluginDatabase,
  type PluginImageProgress,
  type PluginImageStep,
  type PluginImageValues,
} from '@/lib/plugin-image'
import { addServiceFailure } from '@/lib/plugin-services'
import { zodResolver } from '@hookform/resolvers/zod'
import { SettingsGroup } from '@temps-sdk/ds'
import { AlertCircle, Check, Circle, Loader2 } from 'lucide-react'
import { useId } from 'react'
import { Controller, useForm, useWatch } from 'react-hook-form'
import { Link } from 'react-router'
import { toast } from 'sonner'
import { z } from 'zod'

const schema = z.object({
  image: z
    .string()
    .trim()
    .min(1, "Enter the plugin's image.")
    .regex(/^\S+$/, 'An image reference has no spaces.'),
  name: z
    .string()
    .trim()
    .min(1, 'Name the service the plugin runs as.')
    .max(
      PLUGIN_SERVICE_NAME_MAX,
      `A service name has at most ${PLUGIN_SERVICE_NAME_MAX} characters.`
    )
    .regex(
      /^[a-z0-9]([a-z0-9-]*[a-z0-9])?$/,
      'Use lowercase letters, digits and hyphens.'
    ),
  port: z
    .number({ message: 'Enter the port the plugin listens on.' })
    .int('A port is a whole number.')
    .min(1, 'A port is between 1 and 65535.')
    .max(65535, 'A port is between 1 and 65535.'),
  database: z.enum(['none', ...PLUGIN_DATABASE_ENGINES, 'existing']),
  /** The id of the service to link, as a radio value. */
  existingService: z.string(),
})

type Values = z.infer<typeof schema>
type DatabaseChoice = Values['database']

/**
 * The choice as the flow takes it. Undefined while "an existing service" is
 * chosen and none of them is picked yet.
 */
function chosenDatabase(
  choice: DatabaseChoice,
  existingService: string,
  services: ExternalServiceInfo[]
): PluginDatabase | undefined {
  if (choice === 'none') return { kind: 'none' }
  if (choice !== 'existing') return { kind: 'new', engine: choice }
  const service = services.find((entry) => String(entry.id) === existingService)
  return service
    ? { kind: 'existing', serviceId: service.id, name: service.name }
    : undefined
}

function databaseChoices(serviceName: string): Choice<DatabaseChoice>[] {
  const named = /^[a-z0-9]([a-z0-9-]*[a-z0-9])?$/.test(serviceName)
    ? `Created as ${pluginDatabaseName(serviceName)} and linked`
    : 'Created and linked'
  return [
    {
      value: 'none',
      label: 'None',
      description:
        "Every update replaces the plugin's container and the files in it.",
    },
    ...PLUGIN_DATABASE_ENGINES.map((engine) => ({
      value: engine,
      label: PLUGIN_DATABASE_ENGINE_NAMES[engine],
      description: `${named} before the image first runs.`,
    })),
    {
      value: 'existing',
      label: 'An existing service',
      description:
        'A cluster, or a service on another node, that the plugin is linked to.',
    },
  ]
}

/**
 * Add a plugin from its image in one click: the service is created, the
 * image deployed and the service added, with each step shown as it happens.
 * A step that fails says why and is tried again from where it stopped.
 */
export function PluginImageForm({
  configured,
  initial,
  flow,
  onSensitiveError,
  onAdded,
  onCancel,
}: {
  /** Whether this server can run plugins as services. */
  configured: boolean
  initial?: PluginImageChoice
  flow: ReturnType<typeof useAddPluginFromImage>
  onSensitiveError: (error: unknown, retry: () => void) => boolean
  onAdded: (name: string) => void
  onCancel: () => void
}) {
  const id = useId()
  const initialImage = initial?.image ?? ''
  const form = useForm<Values>({
    resolver: zodResolver(schema),
    defaultValues: {
      image: initialImage,
      name: initial?.name || pluginServiceName(initialImage),
      port: PLUGIN_DEFAULT_PORT,
      database: initial?.database ?? 'none',
      existingService: '',
    },
  })
  const { setValue, register } = form

  const image = useWatch({ control: form.control, name: 'image' })
  const name = useWatch({ control: form.control, name: 'name' })
  const port = useWatch({ control: form.control, name: 'port' })
  const databaseChoice = useWatch({ control: form.control, name: 'database' })
  const existingService = useWatch({
    control: form.control,
    name: 'existingService',
  })
  // The database is set up with the service: once that exists, the choice
  // is the one it was created with, whatever was chosen since for a service
  // of another name. Another name is another service, which is created with
  // what is chosen now.
  const created =
    flow.at?.progress.projectId !== undefined &&
    flow.at.progress.name === name.trim()
      ? flow.at.progress
      : undefined
  const serviceCreated = created !== undefined
  const made: PluginDatabase | undefined = created
    ? (created.database ?? { kind: 'none' })
    : undefined
  const shownChoice: DatabaseChoice = !made
    ? databaseChoice
    : made.kind === 'new'
      ? made.engine
      : made.kind
  // Listed only once they are asked for, and not for a service that has its
  // database: what it is linked to is known without them.
  const services = useAllServices(!made && databaseChoice === 'existing')
  // Only what the picker shows can be chosen: a list that could not be read
  // again shows no service, so none of an earlier read is linked.
  const linkable = services.isError
    ? []
    : (services.data ?? []).filter((service) =>
        isPluginDatabaseEngine(service.service_type)
      )
  const database =
    made ?? chosenDatabase(databaseChoice, existingService, linkable)
  // What the form would do, for a terminal: the same service name, port and
  // database, or, once the service exists, the image deployed to it, with a
  // port that was corrected since.
  const command = pluginImageCommand(
    image,
    created?.projectId !== undefined
      ? {
          port,
          service: {
            id: created.projectId,
            name: name.trim(),
            port: created.port,
          },
        }
      : { name, port, database }
  )
  // The deployment Try again goes on with: one of this image, routed to
  // this port, that has not failed. The command knows of none, and deploys
  // the image again.
  const resumed =
    created?.deploymentId !== undefined &&
    created.image === image.trim() &&
    created.port === port
      ? created.deploymentId
      : undefined
  const errors = form.formState.errors
  const nameEdited = form.formState.dirtyFields.name === true
  // Said while it is true: once a service is chosen, or listed again, what
  // was said about there being none is over.
  const unchosen =
    shownChoice === 'existing' &&
    database === undefined &&
    errors.existingService !== undefined

  async function run(values: PluginImageValues) {
    try {
      const { added } = await flow.mutateAsync(values)
      toast.success(
        `${added.display_name ?? added.name} is now a plugin. It can use Temps only as far as you allow.`
      )
      onAdded(added.name)
    } catch (error) {
      // Any other failure is shown by the app-wide mutation error handler
      // with the reason, and repeated below the steps. What is tried again
      // is what was asked for, not what the form shows by then.
      onSensitiveError(error, () => void run(values))
    }
  }

  async function submit(values: Values) {
    // A service that exists keeps its database: trying again needs neither
    // the choice made again nor the services listed again.
    const chosen =
      made ?? chosenDatabase(values.database, values.existingService, linkable)
    if (!chosen) {
      form.setError('existingService', { type: 'required' })
      return
    }
    await run({
      image: values.image,
      name: values.name,
      port: values.port,
      database: chosen,
    })
  }

  return (
    <form className="space-y-8" onSubmit={form.handleSubmit(submit)}>
      <SettingsGroup title="Plugin">
        <fieldset
          disabled={!configured || flow.isPending}
          className="min-w-0 space-y-4"
        >
          <div className="space-y-2">
            <Label htmlFor={`${id}-image`}>Image</Label>
            <Input
              id={`${id}-image`}
              autoComplete="off"
              spellCheck={false}
              placeholder="registry.example.com/acme/reports:1.2.0"
              aria-invalid={errors.image ? true : undefined}
              {...register('image', {
                onChange: (event: React.ChangeEvent<HTMLInputElement>) => {
                  // The service is named after the image until it is named by hand.
                  if (!nameEdited)
                    setValue('name', pluginServiceName(event.target.value), {
                      shouldValidate: form.formState.isSubmitted,
                    })
                },
              })}
            />
            {errors.image ? (
              <p role="alert" className="text-sm text-destructive">
                {errors.image.message}
              </p>
            ) : (
              image.trim() !== '' &&
              !imagePinnedByDigest(image) && (
                <p className="text-xs text-muted-foreground">
                  A tag can be moved to other content. Temps records the content
                  it deploys; name the image by digest to deploy exactly what
                  you reviewed.
                </p>
              )
            )}
          </div>
          <div className="grid grid-cols-1 gap-4 sm:grid-cols-[1fr_8rem]">
            <div className="space-y-2">
              <Label htmlFor={`${id}-name`}>Service name</Label>
              <Input
                id={`${id}-name`}
                autoComplete="off"
                spellCheck={false}
                aria-invalid={errors.name ? true : undefined}
                {...register('name')}
              />
              {errors.name && (
                <p role="alert" className="text-sm text-destructive">
                  {errors.name.message}
                </p>
              )}
            </div>
            <div className="space-y-2">
              <Label htmlFor={`${id}-port`}>Port</Label>
              <Input
                id={`${id}-port`}
                type="number"
                inputMode="numeric"
                min={1}
                max={65535}
                aria-invalid={errors.port ? true : undefined}
                {...register('port', { valueAsNumber: true })}
              />
              {errors.port && (
                <p role="alert" className="text-sm text-destructive">
                  {errors.port.message}
                </p>
              )}
            </div>
          </div>
        </fieldset>
      </SettingsGroup>
      <SettingsGroup title="Database">
        {/* A service's name is one long word: it breaks anywhere, so two
            names that differ at the end are told apart on a narrow screen. */}
        <fieldset
          disabled={!configured || flow.isPending}
          className="min-w-0 space-y-3 [overflow-wrap:anywhere]"
        >
          <Controller
            control={form.control}
            name="database"
            render={({ field }) => (
              <ChoiceList
                label="Database"
                value={shownChoice}
                onValueChange={(value) => {
                  // A service picked under "An existing service" belongs to
                  // that choice: it is not kept, with what was said about
                  // it, for the next time the choice is made.
                  setValue('existingService', '')
                  form.clearErrors('existingService')
                  field.onChange(value)
                }}
                choices={databaseChoices(name.trim())}
                disabled={!configured || flow.isPending || serviceCreated}
              />
            )}
          />
          {made?.kind === 'existing' && (
            <ChoiceList
              label="Service"
              value={String(made.serviceId)}
              onValueChange={() => {}}
              disabled
              choices={[
                {
                  value: String(made.serviceId),
                  label: made.name,
                  description: 'Linked when the service was created.',
                },
              ]}
            />
          )}
          {!made && databaseChoice === 'existing' && (
            <Controller
              control={form.control}
              name="existingService"
              render={({ field }) => (
                <ExistingServices
                  services={linkable}
                  isPending={services.isPending}
                  isError={services.isError}
                  onRetry={() => void services.refetch()}
                  value={field.value}
                  onValueChange={(value) => {
                    form.clearErrors('existingService')
                    field.onChange(value)
                  }}
                  disabled={!configured || flow.isPending || serviceCreated}
                />
              )}
            />
          )}
          {unchosen && (
            <p role="alert" className="text-sm text-destructive">
              {services.isError
                ? 'No service is chosen while they cannot be listed. Retry, or choose another database.'
                : 'Choose the service the plugin is linked to.'}
            </p>
          )}
          {serviceCreated && (
            <p className="text-xs text-muted-foreground">
              The service was created with this choice. What is linked to it is
              changed under its Storage.
            </p>
          )}
        </fieldset>
      </SettingsGroup>
      <SettingsGroup title="From a terminal">
        <div className="flex min-w-0 items-start gap-2 rounded-md border bg-muted/40 py-1.5 pl-3 pr-1.5">
          {/* An image named by digest is one long word: it breaks anywhere. */}
          <code className="min-w-0 flex-1 break-all py-1 font-mono text-xs leading-5">
            {command}
          </code>
          <CopyButton
            value={command}
            label="Copy command"
            className="size-7 shrink-0 rounded-md text-muted-foreground"
          />
        </div>
        {resumed !== undefined && (
          <p className="text-xs text-muted-foreground">
            This command deploys the image again. Try again continues with
            deployment {resumed}.
          </p>
        )}
      </SettingsGroup>
      <div className="flex min-w-0 flex-col gap-4 border-t pt-6">
        <PluginImageSteps
          at={flow.at?.step ?? null}
          // The steps are those of the last run, with the database it
          // set up or asked for, whatever is chosen for the next one.
          database={
            flow.at?.progress.database ?? flow.variables?.database ?? database
          }
          running={flow.isPending}
          failed={flow.isError}
        />
        {flow.isError && (
          <PluginImageFailure
            error={flow.error}
            progress={flow.at?.progress ?? {}}
          />
        )}
        <div className="flex flex-col-reverse gap-2 sm:flex-row sm:justify-end">
          <Button
            type="button"
            variant="outline"
            disabled={flow.isPending}
            onClick={onCancel}
          >
            Cancel
          </Button>
          <Button type="submit" disabled={!configured || flow.isPending}>
            {flow.isPending && <Loader2 className="mr-2 size-4 animate-spin" />}
            {flow.isPending
              ? 'Working…'
              : flow.isError
                ? 'Try again'
                : 'Add plugin'}
          </Button>
        </div>
      </div>
    </form>
  )
}

/**
 * The steps of adding a plugin from an image: which are done, which one runs
 * and which one failed. Nothing before the first run.
 */
export function PluginImageSteps({
  at,
  database,
  running,
  failed,
}: {
  at: PluginImageStep | null
  /** The database the run sets up, which its first step names. */
  database?: PluginDatabase
  running: boolean
  failed: boolean
}) {
  if (at === null) return null
  const steps = pluginImageSteps(database)
  const current = steps.findIndex(({ step }) => step === at)
  // Not running and not failed: the last step finished too.
  const finished = !running && !failed
  return (
    <ol role="status" aria-label="Progress" className="space-y-1 text-sm">
      {steps.map(({ step, label }, index) => {
        const done = finished || index < current
        const state = done
          ? 'Done'
          : index > current
            ? 'Not started'
            : failed
              ? 'Failed'
              : 'In progress'
        return (
          <li key={step} className="flex items-center gap-2">
            {done ? (
              <Check className="size-4 shrink-0 text-emerald-600 dark:text-emerald-400" />
            ) : index > current ? (
              <Circle className="size-4 shrink-0 text-muted-foreground/50" />
            ) : failed ? (
              <AlertCircle className="size-4 shrink-0 text-destructive" />
            ) : (
              <Loader2 className="size-4 shrink-0 animate-spin text-muted-foreground" />
            )}
            <span className={index > current ? 'text-muted-foreground' : ''}>
              {label}
            </span>
            <span className="sr-only">: {state}</span>
          </li>
        )
      })}
    </ol>
  )
}

/**
 * The services a plugin can be linked to, one of which is chosen: loading,
 * unreadable, none, or the list.
 */
function ExistingServices({
  services,
  isPending,
  isError,
  onRetry,
  value,
  onValueChange,
  disabled,
}: {
  services: ExternalServiceInfo[]
  isPending: boolean
  isError: boolean
  onRetry: () => void
  value: string
  onValueChange: (value: string) => void
  disabled: boolean
}) {
  if (isPending)
    return (
      <div className="space-y-2" aria-hidden="true">
        <Skeleton className="h-14 w-full" />
        <Skeleton className="h-14 w-full" />
      </div>
    )
  if (isError)
    return (
      <div role="alert" className="flex flex-wrap items-center gap-2 text-sm">
        <span className="text-destructive">
          The services could not be listed.
        </span>
        <Button type="button" variant="outline" size="sm" onClick={onRetry}>
          Retry
        </Button>
      </div>
    )
  if (services.length === 0)
    return (
      <p className="text-sm text-muted-foreground">
        No PostgreSQL, MariaDB, MongoDB or Redis service exists yet. Choose one
        above to create it with the plugin.
      </p>
    )
  return (
    <div className="max-h-72 overflow-y-auto">
      <ChoiceList
        label="Service"
        value={value}
        onValueChange={onValueChange}
        disabled={disabled}
        choices={services.map((service) => ({
          value: String(service.id),
          label: service.name,
          description: isPluginDatabaseEngine(service.service_type)
            ? PLUGIN_DATABASE_ENGINE_NAMES[service.service_type]
            : service.service_type,
        }))}
      />
    </div>
  )
}

/**
 * Why a step failed and what it left behind: a service that was created
 * stays, and is linked so its logs can be read.
 */
export function PluginImageFailure({
  error,
  progress,
}: {
  error: unknown
  progress: PluginImageProgress
}) {
  return (
    <div role="alert" className="space-y-1 text-sm">
      <p className="break-words text-destructive">{addServiceFailure(error)}</p>
      {progress.projectSlug && (
        <p className="text-muted-foreground">
          The service{' '}
          <Link
            to={`/projects/${progress.projectSlug}`}
            className="font-medium text-foreground underline"
          >
            {progress.projectSlug}
          </Link>{' '}
          was created and is kept. Try again continues with it.
        </p>
      )}
    </div>
  )
}
