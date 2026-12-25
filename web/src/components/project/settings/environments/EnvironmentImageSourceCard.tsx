// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  deleteImageSource,
  putImageSource,
  syncImageSource,
  type ImageSourceResponse,
  type ImageSourceStatusResponse,
} from '@/api/client'
import {
  getImageSourceOptions,
  getImageSourceQueryKey,
} from '@/api/client/@tanstack/react-query.gen'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import { ConfirmDeleteDialog } from '@/components/ui/confirm-delete-dialog'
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
import { Label } from '@/components/ui/label'
import { RadioGroup, RadioGroupItem } from '@/components/ui/radio-group'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { SettingsSection } from '@/components/ui/settings-section'
import { Skeleton } from '@/components/ui/skeleton'
import { Switch } from '@/components/ui/switch'
import { ErrorAlert } from '@/components/utils/ErrorAlert'
import { TimeAgo } from '@/components/utils/TimeAgo'
import { problemDetail } from '@/lib/api-problem'
import {
  POLICIES,
  describeDeployment,
  describeFollowed,
  formValuesOf,
  imageSourceSchema,
  intervalOptions,
  isPausedByRollback,
  isSourceChanged,
  NO_SOURCE_VERSION,
  nextPoll,
  requestOf,
  requestedOutcome,
  scanSummary,
  shortDigest,
  type ImageSourceFormValues,
  type ScanSummary,
  type ScanWatch,
} from '@/lib/image-source'
import { cn } from '@/lib/utils'
import { zodResolver } from '@hookform/resolvers/zod'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { AlertTriangle, Container, Loader2 } from 'lucide-react'
import { useRef, useState } from 'react'
import { useForm, useWatch } from 'react-hook-form'
import { toast } from 'sonner'

const TONE: Record<ScanSummary['tone'], string> = {
  neutral: 'text-muted-foreground',
  ok: '',
  warning: 'text-warning-strong',
  error: 'text-destructive',
}

/**
 * The image an environment follows in a registry: Temps reads the registry on
 * an interval and deploys the image when it changes. Nothing is shown for an
 * environment that cannot follow one (a preview, a project hosted elsewhere)
 * and follows none.
 */
export function EnvironmentImageSourceCard({
  projectId,
  environmentId,
}: {
  projectId: number
  environmentId: number
}) {
  const path = { project_id: projectId, environment_id: environmentId }
  // A scan that is due is watched until its result is in (see `nextPoll`).
  const scanWatch = useRef<ScanWatch | null>(null)
  const query = useQuery({
    ...getImageSourceOptions({ path }),
    refetchInterval: (current) => {
      const next = nextPoll(current.state.data?.source, scanWatch.current)
      scanWatch.current = next.watch
      return next.interval
    },
  })

  if (query.data && !query.data.available && !query.data.configured) return null

  return (
    <SettingsSection
      id="setting-environment-image-source"
      title="Image source"
      icon={Container}
      description="Follow an image in a registry and deploy it when it changes."
    >
      {query.isPending && (
        <div className="space-y-3" aria-busy="true">
          <Skeleton className="h-9 w-full" />
          <Skeleton className="h-24 w-full" />
          <Skeleton className="h-9 w-32" />
        </div>
      )}
      {query.isError && (
        <ErrorAlert
          title="Could not load the image source"
          description={problemDetail(query.error, 'Try again.')}
          retry={() => void query.refetch()}
        />
      )}
      {query.data && (
        <ImageSourceForm
          key={environmentId}
          projectId={projectId}
          environmentId={environmentId}
          status={query.data}
        />
      )}
    </SettingsSection>
  )
}

function ImageSourceForm({
  projectId,
  environmentId,
  status,
}: {
  projectId: number
  environmentId: number
  status: ImageSourceStatusResponse
}) {
  const path = { project_id: projectId, environment_id: environmentId }
  const source = status.source ?? null
  const queryClient = useQueryClient()
  // The source the removal dialog was opened for. A refetch while it is open
  // may bring another configuration of the same image; confirming then
  // removes what the dialog was opened for, or nothing.
  const [removing, setRemoving] = useState<{
    image: string
    version: string
  } | null>(null)

  // The saved source the form holds. It follows what the server saved while
  // nothing is being edited. While something is, the edits stay whatever a
  // refetch brings, and saving them names this version, so the server
  // refuses them rather than replace a change somebody else made meanwhile.
  const [loaded, setLoaded] = useState(source)
  const form = useForm<ImageSourceFormValues>({
    resolver: zodResolver(imageSourceSchema),
    values: formValuesOf(loaded),
  })
  const dirty = form.formState.isDirty
  const changedElsewhere =
    (source?.version ?? null) !== (loaded?.version ?? null)
  if (changedElsewhere && !dirty) setLoaded(source)

  // A read that started before the change would put the old state back when
  // it lands, so it is cancelled before the answer to the change is stored.
  const store = async (next: ImageSourceStatusResponse) => {
    const queryKey = getImageSourceQueryKey({ path })
    await queryClient.cancelQueries({ queryKey })
    queryClient.setQueryData(queryKey, next)
  }

  // A write was refused because the source is not the one this page read.
  // Read it again, show it, and say that nothing was written.
  const reloadAfterConflict = async (what: string) => {
    const queryKey = getImageSourceQueryKey({ path })
    await queryClient.invalidateQueries({ queryKey })
    const fresh = queryClient.getQueryData<ImageSourceStatusResponse>(queryKey)
    setLoaded(fresh?.source ?? null)
    setRemoving(null)
    toast.error('The image source was changed elsewhere', {
      description: `${what} The page now shows what is saved.`,
    })
  }

  const save = useMutation({
    mutationFn: async (values: ImageSourceFormValues) =>
      (
        await putImageSource({
          path,
          body: requestOf(values, loaded?.version ?? NO_SOURCE_VERSION),
          throwOnError: true,
        })
      ).data,
    onSuccess: async (saved) => {
      setLoaded(saved)
      await store({ ...status, configured: true, source: saved })
      toast.success(
        source
          ? 'Image source saved'
          : `Following ${saved.image}. The first scan deploys it.`
      )
    },
    onError: (error) =>
      isSourceChanged(error)
        ? reloadAfterConflict(
            'Your changes were not saved; make them again if they still apply.'
          )
        : toast.error('Could not save the image source', {
            description: problemDetail(error, 'Nothing was changed.'),
          }),
  })

  const scan = useMutation({
    mutationFn: async (redeploy: boolean) =>
      (
        await syncImageSource({
          path,
          body: { version: source?.version ?? '', redeploy },
          throwOnError: true,
        })
      ).data,
    onSuccess: async (synced, redeploy) => {
      await store({ ...status, configured: true, source: synced })
      toast.success(
        redeploy
          ? "Scan requested. The registry's image is deployed unless it is already running and nothing else is being deployed."
          : 'Scan requested. A new image is deployed when found.'
      )
    },
    onError: (error) =>
      isSourceChanged(error)
        ? reloadAfterConflict('No scan was requested.')
        : toast.error('Could not request a scan', {
            description: problemDetail(error, 'Try again.'),
          }),
  })

  const remove = useMutation({
    mutationFn: async () => {
      await deleteImageSource({
        path,
        query: { version: removing?.version ?? '' },
        throwOnError: true,
      })
    },
    onSuccess: async () => {
      setLoaded(null)
      await store({ ...status, configured: false, source: null })
      // Whether an image can be followed here is not in the answer to a
      // removal, and nothing polls once the source is gone: ask again, so a
      // project that stopped deploying images meanwhile is not offered the form.
      void queryClient.invalidateQueries({
        queryKey: getImageSourceQueryKey({ path }),
      })
      setRemoving(null)
      toast.success('The environment no longer follows an image')
    },
    onError: (error) =>
      isSourceChanged(error)
        ? reloadAfterConflict('It was not removed.')
        : toast.error('Could not remove the image source', {
            description: problemDetail(error, 'It was left in place.'),
          }),
  })

  const policy = useWatch({ control: form.control, name: 'policy' })
  const busy = save.isPending || scan.isPending || remove.isPending
  const editable = status.available
  // The answer to a save replaces what the form holds. Typing while it is
  // on its way would be thrown away by it, so the fields wait for it.
  const locked = !editable || save.isPending
  // A scan reads what is saved, not what is typed.
  const saved = source ? describeFollowed(source) : ''

  return (
    <div className="space-y-4">
      {!status.available && status.unavailable_reason && (
        <Alert variant="warning">
          <AlertTriangle className="h-4 w-4" />
          <AlertTitle>This environment cannot follow an image</AlertTitle>
          <AlertDescription className="[overflow-wrap:anywhere]">
            {status.unavailable_reason}
          </AlertDescription>
        </Alert>
      )}

      {source && isPausedByRollback(source) && (
        <Alert variant="warning">
          <AlertTriangle className="h-4 w-4" />
          <AlertTitle>Paused after a rollback</AlertTitle>
          <AlertDescription className="space-y-2 [overflow-wrap:anywhere]">
            <p>
              This environment was rolled back, so new images are not deployed.
              Resuming does not undo the rollback: the next new image is
              deployed.
            </p>
            <Button
              type="button"
              variant="outline"
              size="sm"
              disabled={!editable || busy || dirty}
              title={
                dirty
                  ? 'Save or discard your changes first'
                  : 'Check the registry again and deploy the next new image'
              }
              onClick={() =>
                save.mutate({ ...formValuesOf(source), paused: false })
              }
            >
              {save.isPending && (
                <Loader2 className="mr-2 h-4 w-4 animate-spin" />
              )}
              Resume
            </Button>
          </AlertDescription>
        </Alert>
      )}

      {source && <ImageSourceState source={source} />}

      {changedElsewhere && dirty && (
        <Alert variant="warning">
          <AlertTriangle className="h-4 w-4" />
          <AlertTitle>The image source was changed elsewhere</AlertTitle>
          <AlertDescription className="space-y-2">
            <p className="[overflow-wrap:anywhere]">
              {source
                ? `It now follows ${saved}. Your edits were made on an earlier version and cannot be saved over it.`
                : 'It was removed. Your edits were made on it and cannot be saved.'}
            </p>
            <Button
              type="button"
              variant="outline"
              size="sm"
              onClick={() => setLoaded(source)}
            >
              Load saved
            </Button>
          </AlertDescription>
        </Alert>
      )}

      <Form {...form}>
        <form
          onSubmit={form.handleSubmit((values) => save.mutate(values))}
          className="space-y-4"
        >
          <FormField
            control={form.control}
            name="image"
            render={({ field }) => (
              <FormItem>
                <FormLabel>Image</FormLabel>
                <FormControl>
                  <Input
                    placeholder="ghcr.io/org/app"
                    autoComplete="off"
                    spellCheck={false}
                    disabled={locked}
                    {...field}
                  />
                </FormControl>
                <FormMessage />
              </FormItem>
            )}
          />

          <FormField
            control={form.control}
            name="policy"
            render={({ field }) => (
              <FormItem>
                <FormLabel>Which tag to deploy</FormLabel>
                <RadioGroup
                  value={field.value}
                  onValueChange={field.onChange}
                  aria-label="Which tag to deploy"
                  disabled={locked}
                  className="grid-cols-1 gap-2 md:grid-cols-2"
                >
                  {POLICIES.map((option) => (
                    <div
                      key={option.id}
                      className="flex items-start gap-3 rounded-lg border p-3"
                    >
                      <RadioGroupItem
                        id={`image-source-policy-${option.id}`}
                        value={option.id}
                        className="mt-0.5"
                      />
                      <div className="min-w-0 space-y-0.5">
                        <Label htmlFor={`image-source-policy-${option.id}`}>
                          {option.label}
                        </Label>
                        <p className="text-xs text-muted-foreground">
                          {option.description}
                        </p>
                      </div>
                    </div>
                  ))}
                </RadioGroup>
              </FormItem>
            )}
          />

          <div className="grid gap-4 sm:grid-cols-2">
            {policy === 'tag' && (
              <FormField
                control={form.control}
                name="tag"
                render={({ field }) => (
                  <FormItem>
                    <FormLabel>Tag</FormLabel>
                    <FormControl>
                      <Input
                        placeholder="latest"
                        autoComplete="off"
                        spellCheck={false}
                        disabled={locked}
                        {...field}
                      />
                    </FormControl>
                    <FormMessage />
                  </FormItem>
                )}
              />
            )}
            {policy === 'semver' && (
              <FormField
                control={form.control}
                name="semverRange"
                render={({ field }) => (
                  <FormItem>
                    <FormLabel>Version range</FormLabel>
                    <FormControl>
                      <Input
                        placeholder=">=1.0.0, <2.0.0"
                        autoComplete="off"
                        spellCheck={false}
                        disabled={locked}
                        {...field}
                      />
                    </FormControl>
                    <FormMessage />
                  </FormItem>
                )}
              />
            )}
            {policy !== 'tag' && (
              <FormField
                control={form.control}
                name="tagPattern"
                render={({ field }) => (
                  <FormItem>
                    <FormLabel>Tag pattern (optional)</FormLabel>
                    <FormControl>
                      <Input
                        placeholder="main-[0-9a-f]+-(\d+)"
                        autoComplete="off"
                        spellCheck={false}
                        disabled={locked}
                        {...field}
                      />
                    </FormControl>
                    <FormDescription>
                      Only tags matching this expression count. A group in
                      parentheses is the part that is compared.
                    </FormDescription>
                    <FormMessage />
                  </FormItem>
                )}
              />
            )}
            <FormField
              control={form.control}
              name="intervalSeconds"
              render={({ field }) => (
                <FormItem>
                  <FormLabel>Check the registry</FormLabel>
                  <Select
                    value={field.value}
                    onValueChange={field.onChange}
                    disabled={locked}
                  >
                    <FormControl>
                      <SelectTrigger aria-label="Check the registry">
                        <SelectValue />
                      </SelectTrigger>
                    </FormControl>
                    <SelectContent>
                      {intervalOptions(Number(field.value)).map((option) => (
                        <SelectItem key={option.value} value={option.value}>
                          {option.label}
                        </SelectItem>
                      ))}
                    </SelectContent>
                  </Select>
                </FormItem>
              )}
            />
          </div>

          {source && (
            <FormField
              control={form.control}
              name="paused"
              render={({ field }) => (
                <FormItem className="flex flex-row items-start justify-between gap-4 space-y-0 rounded-md border px-4 py-3">
                  <div className="space-y-0.5">
                    <FormLabel>Paused</FormLabel>
                    <FormDescription>
                      Keep this configuration and stop checking the registry.
                    </FormDescription>
                    {loaded && field.value !== loaded.paused && (
                      <p className="text-xs text-warning-strong">
                        {field.value
                          ? 'Not paused yet: the registry is still checked until you save.'
                          : 'Still paused: the registry is not checked until you save.'}
                      </p>
                    )}
                  </div>
                  <FormControl>
                    <Switch
                      checked={field.value}
                      onCheckedChange={field.onChange}
                      disabled={locked}
                      aria-label="Paused"
                    />
                  </FormControl>
                </FormItem>
              )}
            />
          )}

          <div className="flex flex-col gap-2 sm:flex-row sm:flex-wrap sm:items-center">
            <Button
              type="submit"
              size="sm"
              disabled={
                !editable || busy || !dirty || (changedElsewhere && dirty)
              }
            >
              {save.isPending && (
                <Loader2 className="mr-2 h-4 w-4 animate-spin" />
              )}
              {source ? 'Save' : 'Follow image'}
            </Button>
            {source && dirty && (
              <Button
                type="button"
                variant="ghost"
                size="sm"
                disabled={busy}
                onClick={() => form.reset()}
              >
                Discard
              </Button>
            )}
            {source && (
              <>
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  disabled={!editable || busy || source.paused || dirty}
                  aria-describedby={dirty ? 'image-source-unsaved' : undefined}
                  title={`Read the registry now for ${saved}, instead of waiting for the next check`}
                  onClick={() => scan.mutate(false)}
                >
                  {scan.isPending && scan.variables === false && (
                    <Loader2 className="mr-2 h-4 w-4 animate-spin" />
                  )}
                  Scan now
                </Button>
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  disabled={!editable || busy || source.paused || dirty}
                  aria-describedby={dirty ? 'image-source-unsaved' : undefined}
                  title={`Deploy what the registry serves now for ${saved}, even if it was deployed before: after a failed deployment, or to return to it after a rollback. Nothing happens if it is already running and no other deployment is on its way.`}
                  onClick={() => scan.mutate(true)}
                >
                  {scan.isPending && scan.variables === true && (
                    <Loader2 className="mr-2 h-4 w-4 animate-spin" />
                  )}
                  Deploy again
                </Button>
                <Button
                  type="button"
                  variant="ghost"
                  size="sm"
                  className="text-destructive sm:ml-auto"
                  disabled={busy}
                  onClick={() =>
                    source &&
                    setRemoving({
                      image: source.image,
                      version: source.version,
                    })
                  }
                >
                  Stop following
                </Button>
              </>
            )}
          </div>
          {source && dirty && (
            <p
              id="image-source-unsaved"
              className="text-xs text-muted-foreground [overflow-wrap:anywhere]"
            >
              Scan now and Deploy again read the saved image, {saved}, not what
              is typed here. Save or discard your changes to use them.
            </p>
          )}
        </form>
      </Form>

      <ConfirmDeleteDialog
        open={removing !== null}
        onOpenChange={(open) => {
          if (!open) setRemoving(null)
        }}
        verb="Stop following"
        confirmLabel="Stop following"
        resourceType="image"
        resourceName={removing?.image ?? ''}
        consequences="The environment keeps running its current deployment. It is no longer redeployed when the registry changes."
        irreversible={false}
        isPending={remove.isPending}
        onConfirm={() => remove.mutate()}
      />
    </div>
  )
}

/**
 * What the source resolved last, the image it last asked to be deployed and
 * how that went, what went live and what failed last, and when it is read
 * next.
 */
function ImageSourceState({ source }: { source: ImageSourceResponse }) {
  const summary = scanSummary(source)
  const outcome = requestedOutcome(source)
  return (
    <section
      aria-label="Image source state"
      className="rounded-md border px-4 py-3 text-sm"
    >
      <dl className="grid grid-cols-1 gap-x-6 gap-y-2 sm:grid-cols-[auto_1fr]">
        <dt className="text-muted-foreground">Last scan</dt>
        <dd
          className={cn('min-w-0 [overflow-wrap:anywhere]', TONE[summary.tone])}
        >
          {summary.text}
          {source.last_scan_at && (
            <>
              {' · '}
              <TimeAgo
                date={source.last_scan_at}
                className="text-muted-foreground"
              />
            </>
          )}
        </dd>

        <dt className="text-muted-foreground">Deploy requested</dt>
        <dd className="min-w-0 [overflow-wrap:anywhere]">
          {source.last_attempted_digest ? (
            <>
              {source.last_attempted_tag}{' '}
              <span
                className="font-mono text-xs"
                title={source.last_attempted_digest}
              >
                {shortDigest(source.last_attempted_digest)}
              </span>
              {source.last_attempted_at && (
                <>
                  {' · '}
                  <TimeAgo
                    date={source.last_attempted_at}
                    className="text-muted-foreground"
                  />
                </>
              )}
            </>
          ) : (
            <span className="text-muted-foreground">Nothing yet</span>
          )}
          {outcome && (
            <span className={TONE[outcome.tone]}>
              {' · '}
              {outcome.text}
            </span>
          )}
        </dd>

        {source.last_deployed && (
          <>
            <dt className="text-muted-foreground">Last went live</dt>
            <dd className="min-w-0 [overflow-wrap:anywhere]">
              {describeDeployment(source.last_deployed)}
            </dd>
          </>
        )}

        {source.last_failed && (
          <>
            <dt className="text-muted-foreground">Last failed</dt>
            <dd className="min-w-0 [overflow-wrap:anywhere]">
              {describeDeployment(source.last_failed)}
            </dd>
          </>
        )}

        <dt className="text-muted-foreground">Next scan</dt>
        <dd className="min-w-0">
          {source.paused ? (
            <span className="text-muted-foreground">Paused</span>
          ) : (
            <TimeAgo date={source.next_scan_at} />
          )}
        </dd>
      </dl>
    </section>
  )
}
