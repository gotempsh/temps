// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { zodResolver } from '@hookform/resolvers/zod'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Loader2 } from 'lucide-react'
import { useEffect, useId, useRef, useState } from 'react'
import { useForm } from 'react-hook-form'
import { toast } from 'sonner'
import { Callout } from '@temps-sdk/ds'
import {
  checkRegistryLogin,
  createRegistryLogin,
  getRegistryLogin,
  updateRegistryLogin,
} from '@/api/client/sdk.gen'
import { getProjectsOptions } from '@/api/client/@tanstack/react-query.gen'
import type { RegistryLoginResponse } from '@/api/client/types.gen'
import { PluginServicePicker } from '@/components/plugins/PluginServicePicker'
import { Button } from '@/components/ui/button'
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
import { useDebounce } from '@/hooks/useDebounce'
import { problemDetail } from '@/lib/api-problem'
import { httpStatusOf } from '@/lib/http-error-status'
import {
  createBody,
  MAX_LOGIN_SERVICES,
  rebasedValues,
  refreshRegistryLogins,
  registryLoginSchema,
  registryLoginValues,
  updateBody,
  type RegistryLoginValues,
} from '@/lib/registry-logins'

/** Which services may use the login: every one, or those chosen. */
function LoginServices({
  chosen,
  onChange,
}: {
  chosen: number[] | null
  onChange: (chosen: number[] | null) => void
}) {
  const id = useId()
  const [search, setSearch] = useState('')
  const term = useDebounce(search.trim(), 300)
  const services = useQuery({
    ...getProjectsOptions({
      query: { page: 1, per_page: 50, search: term || undefined },
    }),
    enabled: chosen !== null,
  })
  return (
    <fieldset className="space-y-2">
      <legend className="text-sm font-medium">Used by</legend>
      <RadioGroup
        value={chosen === null ? 'all' : 'some'}
        onValueChange={(next) => onChange(next === 'some' ? [] : null)}
      >
        <div className="flex items-center gap-3">
          <RadioGroupItem id={`${id}-all`} value="all" />
          <Label htmlFor={`${id}-all`}>Every service</Label>
        </div>
        <div className="flex items-center gap-3">
          <RadioGroupItem id={`${id}-some`} value="some" />
          <Label htmlFor={`${id}-some`}>Only chosen services</Label>
        </div>
      </RadioGroup>
      {chosen !== null && (
        <div className="space-y-2 pl-7">
          <PluginServicePicker
            chosen={chosen}
            onChange={onChange}
            max={MAX_LOGIN_SERVICES}
            services={services.data?.projects ?? []}
            servicesLoading={services.isPending}
            servicesFailed={services.isError}
            servicesTotal={services.data?.total}
            servicesSearch={search}
            onServicesSearch={setSearch}
          />
        </div>
      )}
    </fieldset>
  )
}

/** What is saved, and the login it changes. */
interface SavedDraft {
  login: RegistryLoginResponse | null
  values: RegistryLoginValues
}

/**
 * Add a login, or change `login`. Saving also tries it at the registry. Opening
 * it, or giving it another login, starts a new draft.
 */
export function RegistryLoginForm({
  open,
  login: opened,
  onDone,
}: {
  open: boolean
  login: RegistryLoginResponse | null
  onDone: () => void
}) {
  const queryClient = useQueryClient()
  // What the draft is an edit of: moves on when someone else's change is loaded.
  const [login, setLogin] = useState(opened)
  const [newer, setNewer] = useState<RegistryLoginResponse | null>(null)
  const [draft, setDraft] = useState({ open, opened })
  if (draft.open !== open || draft.opened !== opened) {
    setDraft({ open, opened })
    setLogin(opened)
    setNewer(null)
  }
  const form = useForm<RegistryLoginValues>({
    resolver: zodResolver(registryLoginSchema(login)),
    defaultValues: registryLoginValues(login),
  })
  const { reset } = form
  // Counts the drafts: an answer that arrives after another login was opened
  // belongs to none that is on screen.
  const draftNumber = useRef(0)
  useEffect(() => {
    draftNumber.current += 1
    reset(registryLoginValues(opened))
  }, [open, opened, reset])
  const save = useMutation({
    onMutate: () => draftNumber.current,
    mutationFn: async ({ login, values }: SavedDraft) => {
      const { data: saved } = login
        ? await updateRegistryLogin({
            path: { login_id: login.id },
            body: updateBody(login, values),
            throwOnError: true,
          })
        : await createRegistryLogin({
            body: createBody(values),
            throwOnError: true,
          })
      if (!saved.enabled) return saved
      // It is saved: a check that fails to run is not a failed save.
      const { data: checked } = await checkRegistryLogin({
        path: { login_id: saved.id },
      })
      return checked ?? saved
    },
    onSuccess: (saved, _, number) => {
      if (saved.status === 'rejected') {
        toast.warning('Saved, but the registry does not accept this login', {
          description: saved.status_detail ?? undefined,
        })
      } else {
        toast.success('Registry login saved')
      }
      if (draftNumber.current === number) onDone()
    },
    onError: async (error, { login }, number) => {
      toast.error('The registry login was not saved', {
        description: problemDetail(error, 'Try again in a moment.'),
      })
      // Another conflict, such as a second login for one registry, is not
      // solved by loading this one again.
      if (!login || httpStatusOf(error) !== 409) return
      const { data: current } = await getRegistryLogin({
        path: { login_id: login.id },
      })
      if (
        current &&
        current.revision !== login.revision &&
        draftNumber.current === number
      )
        setNewer(current)
    },
    onSettled: () => refreshRegistryLogins(queryClient),
  })
  const loadNewer = () => {
    if (!login || !newer) return
    const values = rebasedValues(login, newer, form.getValues())
    setLogin(newer)
    setNewer(null)
    reset(values)
  }
  if (!open) return null
  return (
    <Form {...form}>
      <form
        className="space-y-4 rounded-lg border p-4"
        onSubmit={form.handleSubmit((values) => save.mutate({ login, values }))}
      >
        {newer && (
          <Callout
            tone="warning"
            title="This login changed while you edited it"
          >
            <p>
              Load it as it is now to save over it. What you changed here stays.
            </p>
            <Button
              type="button"
              variant="outline"
              size="sm"
              className="mt-2"
              onClick={loadNewer}
            >
              Load and keep my changes
            </Button>
          </Callout>
        )}
        <div className="grid grid-cols-1 gap-4 md:grid-cols-2">
          <FormField
            control={form.control}
            name="registry"
            render={({ field }) => (
              <FormItem>
                <FormLabel>Registry</FormLabel>
                <FormControl>
                  <Input autoComplete="off" placeholder="ghcr.io" {...field} />
                </FormControl>
                <FormDescription>
                  Host only. Docker Hub is <code>docker.io</code>.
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
                <FormLabel>Name (optional)</FormLabel>
                <FormControl>
                  <Input autoComplete="off" {...field} />
                </FormControl>
                <FormMessage />
              </FormItem>
            )}
          />
          <FormField
            control={form.control}
            name="username"
            render={({ field }) => (
              <FormItem>
                <FormLabel>Username</FormLabel>
                <FormControl>
                  <Input
                    autoComplete="off"
                    data-lpignore="true"
                    data-1p-ignore="true"
                    {...field}
                  />
                </FormControl>
                <FormMessage />
              </FormItem>
            )}
          />
          <FormField
            control={form.control}
            name="password"
            render={({ field }) => (
              <FormItem>
                <FormLabel>Password or token</FormLabel>
                <FormControl>
                  <Input
                    type="password"
                    autoComplete="new-password"
                    data-lpignore="true"
                    data-1p-ignore="true"
                    placeholder={login ? 'Unchanged' : undefined}
                    {...field}
                  />
                </FormControl>
                {!login?.from_settings && (
                  <FormDescription>Stored encrypted.</FormDescription>
                )}
                <FormMessage />
              </FormItem>
            )}
          />
          <FormField
            control={form.control}
            name="expires"
            render={({ field }) => (
              <FormItem>
                <FormLabel>Expires (optional)</FormLabel>
                <FormControl>
                  <Input type="date" {...field} />
                </FormControl>
                <FormDescription>
                  You are notified a week before.
                </FormDescription>
                <FormMessage />
              </FormItem>
            )}
          />
        </div>
        <FormField
          control={form.control}
          name="projectIds"
          render={({ field }) => (
            <FormItem>
              <LoginServices chosen={field.value} onChange={field.onChange} />
              <FormMessage />
            </FormItem>
          )}
        />
        <div className="flex flex-wrap gap-2">
          <Button type="submit" disabled={save.isPending}>
            {save.isPending && (
              <Loader2 className="mr-2 h-4 w-4 animate-spin" />
            )}
            Save login
          </Button>
          <Button type="button" variant="ghost" onClick={onDone}>
            Cancel
          </Button>
        </div>
      </form>
    </Form>
  )
}
