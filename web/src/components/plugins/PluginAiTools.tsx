// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { putPluginAiTools } from '@/api/client/sdk.gen'
import { useEffect, useState } from 'react'
import { useForm, useWatch } from 'react-hook-form'
import { z } from 'zod'
import { zodResolver } from '@hookform/resolvers/zod'
import { SaveRow, StatusDot, type StatusTone } from '@temps-sdk/ds'
import { Checkbox } from '@/components/ui/checkbox'
import { Label } from '@/components/ui/label'
import { Skeleton } from '@/components/ui/skeleton'
import { Button } from '@/components/ui/button'
import { Badge } from '@/components/ui/badge'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { Bot } from 'lucide-react'
import { Link } from 'react-router'
import { toast } from 'sonner'
import { pluginAiToolsOptions } from '@/hooks/usePluginAiTools'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'
import { useSensitiveActionVerification } from '@/hooks/useSensitiveActionVerification'
import { cn } from '@/lib/utils'

const consentSchema = z.object({
  enabled: z.boolean(),
  actor_id: z.string().uuid(),
  installation_revision: z.string().min(1),
})

/** What the header control says about a plugin's AI access, at a glance. */
function accessSummary(
  failed: boolean,
  settings: { enabled: boolean; tools: unknown[] } | undefined
): { tone: StatusTone; label: string; title: string } {
  if (failed || !settings)
    return {
      tone: 'warn',
      label: 'Unavailable',
      title: 'AI tools of this plugin could not be loaded',
    }
  const count = settings.tools.length
  if (count === 0)
    return {
      tone: 'idle',
      label: 'No tools',
      title: 'This plugin declares no AI tools',
    }
  const tools = count === 1 ? '1 tool' : `${count} tools`
  return settings.enabled
    ? {
        tone: 'ok',
        label: 'On',
        title: `AI chat and agents connected through Temps can use ${tools} of this plugin`,
      }
    : {
        tone: 'idle',
        label: 'Off',
        title: `AI chat and agents connected through Temps cannot use the ${tools} of this plugin`,
      }
}

/**
 * Whether AI chat may use a plugin's tools: one compact control for the
 * plugin's header, showing the state, that opens the access dialog.
 * Administrators only; nothing is rendered or requested for anyone else.
 */
export function PluginAiTools({
  name,
  openForLink = null,
  historyStep = null,
  connectUrl,
  dialogOnly = false,
  className,
}: {
  name: string
  /**
   * The navigation that followed a link to this setting, or null when the
   * address is not that link. The access dialog opens for each one: at once
   * when the page is entered by the link, and again every time the link is
   * followed while the control is already shown, also after it was closed.
   */
  openForLink?: string | null
  /**
   * The navigation that was a step through history (Back or Forward), or
   * null for any other. A dialog the link opened closes when such a step
   * leaves the link: Back returns to the plugin, not to its page under the
   * dialog. One opened with the button stays. So does one whose address
   * changes in any other way, as when the plugin reports its route while the
   * dialog is open.
   */
  historyStep?: string | null
  /** Where an agent is connected to these tools. */
  connectUrl?: string
  /**
   * For a page that reads the setting itself and opens this with
   * `openForLink`: the dialog without the control, and no read of its own
   * beside the page's.
   */
  dialogOnly?: boolean
  className?: string
}) {
  const isAdmin = useIsInstanceAdmin()
  // What opened the dialog, or null while it is closed.
  const [open, setOpen] = useState<'link' | 'button' | null>(
    openForLink !== null ? 'link' : null
  )
  // A link followed from the plugin's own page changes the address without
  // remounting this control, so the dialog opens when the link arrives.
  const [followed, setFollowed] = useState(openForLink)
  if (followed !== openForLink) {
    setFollowed(openForLink)
    if (openForLink !== null) setOpen('link')
  }
  const [stepped, setStepped] = useState(historyStep)
  if (stepped !== historyStep) {
    setStepped(historyStep)
    if (historyStep !== null && openForLink === null && open === 'link')
      setOpen(null)
  }
  const client = useQueryClient()
  const { queryKey } = pluginAiToolsOptions(name)
  const { handleSensitiveActionError, verificationDialog } =
    useSensitiveActionVerification()
  const tools = useQuery({
    ...pluginAiToolsOptions(name),
    enabled: isAdmin,
    ...(dialogOnly && {
      refetchOnMount: false,
      retryOnMount: false,
      refetchOnReconnect: false,
    }),
  })
  const form = useForm({
    defaultValues: { enabled: false, actor_id: '', installation_revision: '' },
    resolver: zodResolver(consentSchema),
  })
  const enabled = useWatch({ control: form.control, name: 'enabled' })
  const dirty = form.formState.isDirty
  useEffect(() => {
    if (tools.data && !dirty)
      form.reset({
        enabled: tools.data.enabled,
        actor_id: tools.data.actor_id,
        installation_revision: tools.data.installation_revision,
      })
  }, [tools.data, dirty, form])
  const save = useMutation({
    // Sent like the read it follows, whatever the browser reports of its
    // connection: held back, it would stay on "Saving" and take effect
    // some time later, when nobody is looking.
    networkMode: 'always',
    mutationFn: async (body: z.infer<typeof consentSchema>) => {
      if (!tools.data)
        throw new Error('Load plugin settings before changing AI access.')
      return (
        await putPluginAiTools({
          path: { name },
          body,
          throwOnError: true,
        })
      ).data
    },
    onSuccess: async (data) => {
      // A read that began before the save answered may bring what was there
      // before it (the one made when the connection returns, for one). It
      // is ended first, so it cannot put that back over what was saved.
      await client.cancelQueries({ queryKey })
      client.setQueryData(queryKey, data)
      form.reset({
        enabled: data.enabled,
        actor_id: data.actor_id,
        installation_revision: data.installation_revision,
      })
      toast.success('Plugin AI access updated')
    },
  })
  async function toggle(values: z.infer<typeof consentSchema>) {
    try {
      await save.mutateAsync(values)
    } catch (error) {
      handleSensitiveActionError(error, () => void toggle(values))
    }
  }
  async function reloadSettings() {
    const result = await tools.refetch()
    if (result.isSuccess && result.data) {
      form.reset({
        enabled: result.data.enabled,
        actor_id: result.data.actor_id,
        installation_revision: result.data.installation_revision,
      })
      save.reset()
    }
  }
  if (!isAdmin) return null
  const summary = accessSummary(tools.isError, tools.data)
  const toolCount = tools.data?.tools.length ?? 0
  return (
    <>
      {!dialogOnly && (
        <Button
          // Where the command palette's entry for this setting points.
          id="setting-plugin-ai-tools"
          variant="outline"
          size="sm"
          className={cn('h-7 gap-2 px-2.5', className)}
          title={tools.isPending ? undefined : summary.title}
          onClick={() => setOpen('button')}
        >
          <Bot className="size-3.5" aria-hidden="true" />
          <span className="max-sm:sr-only">AI access</span>
          {tools.isPending ? (
            <Skeleton className="h-3 w-6" />
          ) : (
            <span className="flex items-center gap-1.5 text-xs font-normal text-muted-foreground">
              <StatusDot tone={summary.tone} />
              {summary.label}
            </span>
          )}
        </Button>
      )}
      <Dialog
        open={open !== null}
        // Radix reports only a close here: the dialog has no trigger.
        onOpenChange={(next) => setOpen(next ? 'button' : null)}
      >
        <DialogContent className="max-h-[85dvh] overflow-y-auto">
          <DialogHeader>
            <DialogTitle>Plugin AI access</DialogTitle>
            <DialogDescription>
              Choose whether AI chat and coding agents connected through Temps
              can use the tools declared by this plugin. An agent connected to
              the plugin&apos;s own endpoint keeps access until its API key is
              deleted.
            </DialogDescription>
          </DialogHeader>
          {tools.isPending ? (
            <Skeleton className="h-24 w-full" />
          ) : tools.isError ? (
            <div role="alert" className="space-y-2 text-sm">
              <p>
                Could not load AI tools. A platform administrator can manage
                this access.
              </p>
              <Button variant="outline" onClick={() => void tools.refetch()}>
                Retry
              </Button>
            </div>
          ) : tools.data ? (
            <div className="space-y-4">
              {/* A checkbox, not a switch: this is consent, and it takes
                  effect with Save, not when it is ticked. */}
              <div className="flex items-start gap-3 rounded-md border p-3">
                <Checkbox
                  id={`plugin-ai-${name}`}
                  className="mt-0.5"
                  checked={enabled}
                  aria-disabled={save.isPending}
                  onCheckedChange={(value) => {
                    if (!save.isPending)
                      form.setValue('enabled', value === true, {
                        shouldDirty: true,
                      })
                  }}
                />
                <div className="space-y-1">
                  <Label htmlFor={`plugin-ai-${name}`}>
                    Allow AI to use these tools
                  </Label>
                  <p className="text-sm text-muted-foreground">
                    AI chat reads plugin data as the signed-in user, a connected
                    agent as its API key’s user. Write tools use the existing
                    approval flow. Plugin permissions still apply. Updating the
                    plugin turns access off until you allow it again.
                  </p>
                  {!tools.data.enabled && (
                    <p className="text-sm text-muted-foreground">
                      AI access is off. Enable it to ask questions such as “show
                      my latest reports”.
                    </p>
                  )}
                </div>
              </div>
              {save.isError && (
                <div role="alert" className="space-y-2 text-sm">
                  <p className="text-destructive">
                    Could not update AI access. Reload settings to discard this
                    edit and check the current installation before choosing
                    access again.
                  </p>
                  <Button
                    variant="outline"
                    aria-disabled={tools.isFetching}
                    onClick={() => {
                      if (!tools.isFetching) void reloadSettings()
                    }}
                  >
                    {tools.isFetching
                      ? 'Reloading settings…'
                      : 'Reload settings'}
                  </Button>
                </div>
              )}
              <div className="space-y-2">
                <h3 className="text-sm font-medium">
                  Tools{' '}
                  <span className="font-normal text-muted-foreground">
                    {toolCount}
                  </span>
                </h3>
                {toolCount === 0 ? (
                  <p className="text-sm text-muted-foreground">
                    This plugin declares no AI tools.
                  </p>
                ) : (
                  <ul className="max-h-56 divide-y overflow-y-auto rounded-md border">
                    {tools.data.tools.map((tool) => (
                      <li
                        key={tool.name}
                        className="flex items-start justify-between gap-3 px-3 py-2 text-sm"
                      >
                        <div className="min-w-0 space-y-0.5">
                          <p className="font-mono text-xs [overflow-wrap:anywhere]">
                            {tool.name}
                          </p>
                          <p className="text-muted-foreground [overflow-wrap:anywhere]">
                            {tool.description}
                          </p>
                        </div>
                        <Badge variant="outline" className="shrink-0">
                          {tool.access}
                        </Badge>
                      </li>
                    ))}
                  </ul>
                )}
              </div>
              {toolCount > 0 && (
                <div className="flex flex-col gap-2 text-sm sm:flex-row sm:items-center sm:justify-between">
                  <p className="text-muted-foreground">
                    Claude Code, Codex and other agents use these tools over
                    MCP.
                  </p>
                  {connectUrl &&
                    (dirty ? (
                      // It leaves this page, and a choice not saved yet
                      // would be left behind with it.
                      <Button
                        variant="outline"
                        size="sm"
                        disabled
                        title="Save the change first"
                      >
                        Connect agent
                      </Button>
                    ) : (
                      // A link, so it can be opened elsewhere or copied.
                      // Following it here leaves the page and this dialog
                      // with it; opened in another tab, the dialog stays.
                      <Button asChild variant="outline" size="sm">
                        <Link to={connectUrl}>Connect agent</Link>
                      </Button>
                    ))}
                </div>
              )}
            </div>
          ) : null}
          <SaveRow
            dirty={dirty}
            saving={save.isPending}
            disabled={!tools.data || tools.isError}
            onSave={() => void form.handleSubmit(toggle)()}
          />
          {verificationDialog}
        </DialogContent>
      </Dialog>
    </>
  )
}
