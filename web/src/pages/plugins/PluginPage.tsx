// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { INPUT_ELSEWHERE } from '@/lib/session-activity'
import { PluginConnectAgent } from '@/components/plugins/PluginConnectAgent'
import { PluginAiTools } from '@/components/plugins/PluginAiTools'
import { PluginUnavailable } from '@/components/plugins/PluginUnavailable'
import { usePluginsContext } from '@/contexts/PluginsContext'
import { usePluginPagePath } from '@/hooks/usePlugins'
import { pluginPageProblem } from '@/lib/plugin-frame'
import { PLUGIN_AI_TOOLS_ANCHOR } from '@/lib/project-settings-index'
import { resolvePluginIcon } from '@/lib/pluginIcons'
import { Button } from '@/components/ui/button'
import { Card, CardContent } from '@/components/ui/card'
import { Loader2, Puzzle } from 'lucide-react'
import { createElement, useCallback, useEffect, useRef, useState } from 'react'
import { cn } from '@/lib/utils'
import {
  useLocation,
  useNavigate,
  useNavigationType,
  useParams,
} from 'react-router'

/**
 * Renders an external plugin's UI inside an iframe.
 *
 * ## A page that is not the console
 *
 * A plugin's page is code its author wrote, served through this origin at
 * `/api/x/{pluginName}/ui/`. The frame has no `allow-same-origin`, so the
 * page gets an origin of its own: it cannot read the console, and no request
 * it makes carries the reader's session cookie. Whatever the plugin was or
 * was not allowed, its page cannot act as the person who opened it anywhere
 * but in the plugin itself.
 *
 * A page without the cookie still has to load from its plugin as that
 * person, so the console first asks Temps for the page's address
 * (`usePluginPagePath`). The address carries a ticket that works below this
 * plugin only. When the plugin cannot serve its page (it is disabled, waits
 * for an update, cannot be reached) that request says why, and the reason is
 * shown in place of the frame: the console cannot look into the frame to
 * find out afterwards.
 *
 * ## Deep linking
 *
 * A plugin's own route is mirrored into the console's address bar, so
 * `/plugins/builder/app/21` is a real, copyable link that reopens the
 * plugin exactly where it was.
 *
 * The page is opened at `#/{route}`, which a hash router picks up when it
 * starts. From then on the two sides talk over `postMessage`, the only
 * channel between origins: the plugin posts
 * `{ type: 'temps:route', path: 'app/21' }` when its route changes and
 * receives `{ type: 'temps:navigate', path }` when the user goes back or
 * forward. It posts `{ type: 'temps:input' }` while somebody types or clicks
 * in it, which the console cannot see and an idle limit would otherwise miss.
 *
 * Both directions are guarded against feedback loops by `syncedPathRef`:
 * whichever side moved last records the path, and the opposite direction
 * ignores it.
 */
export function PluginPage() {
  const { pluginName } = useParams<{ pluginName: string }>()
  // Another plugin is another page: what the previous one answered, and
  // where it was, are not carried over to the next.
  return <PluginFrame key={pluginName} />
}

function PluginFrame() {
  const { pluginName, '*': pluginPath } = useParams<{
    pluginName: string
    '*': string
  }>()
  const { getPlugin, isLoading: pluginsLoading } = usePluginsContext()
  const navigate = useNavigate()
  const location = useLocation()
  const navigationType = useNavigationType()
  const iframeRef = useRef<HTMLIFrameElement>(null)
  const [isLoading, setIsLoading] = useState(true)
  const [hasError, setHasError] = useState(false)
  const [connecting, setConnecting] = useState(false)
  const plugin = pluginName ? getPlugin(pluginName) : undefined
  // Asked only for a plugin that is listed: anything else is "not loaded".
  const pagePath = usePluginPagePath(plugin?.name)

  /**
   * The path last propagated in either direction.
   *
   * Both syncs write it before acting, so the change they cause arrives back
   * as a no-op instead of bouncing forever between the console's router and
   * the plugin's.
   */
  const syncedPathRef = useRef<string | undefined>(pluginPath)

  /**
   * The address the page is framed at, and the sub-route the console was at
   * when Temps gave that address.
   *
   * The iframe `src` is derived from it and must never be recomputed as the
   * route changes: assigning `src` reloads the document, so mirroring a
   * navigation back into it would restart the plugin — losing an in-flight
   * chat, a half-filled form, a running build — on every click. Later
   * navigation goes through `postMessage`, which does not reload.
   *
   * The route is taken again only with a new address, which reloads the
   * page anyway: a renewed ticket opens the plugin where the reader was,
   * not where they first came in.
   *
   * State rather than a ref because reading a ref during render is what
   * actually renders the `src`; set while rendering, when the address
   * changes, so no render frames the new address at the old route.
   */
  const [opened, setOpened] = useState<{ address: string; path: string }>()
  if (pagePath.data && opened?.address !== pagePath.data)
    setOpened({ address: pagePath.data, path: pluginPath ?? '' })

  /** The console URL for a path inside this plugin. */
  const consoleUrlFor = useCallback(
    (path: string) =>
      path ? `/plugins/${pluginName}/${path}` : `/plugins/${pluginName}`,
    [pluginName]
  )

  /**
   * Plugin → console. Mirror the plugin's route into the address bar.
   *
   * `replace`, not `push`: an iframe navigation already contributes to the
   * joint session history, so pushing here would make the browser's back
   * button need two presses for one step inside the plugin.
   */
  const adoptPluginPath = useCallback(
    (path: string) => {
      if (path === syncedPathRef.current) return
      syncedPathRef.current = path
      navigate(consoleUrlFor(path), { replace: true })
    },
    [consoleUrlFor, navigate]
  )

  // ---- Plugin → console ---------------------------------------------------
  useEffect(() => {
    const onMessage = (event: MessageEvent) => {
      // Only this page's frame may steer the console's address bar. The
      // sender is told apart by its window, not by `event.origin`: a page
      // with an origin of its own reports the origin `null`, which is what
      // every other sandboxed page reports too.
      if (event.source !== iframeRef.current?.contentWindow) return

      const data = event.data as { type?: string; path?: string } | null
      if (data?.type === 'temps:input') {
        window.dispatchEvent(new Event(INPUT_ELSEWHERE))
        return
      }
      if (data?.type !== 'temps:route' || typeof data.path !== 'string') return

      adoptPluginPath(data.path.replace(/^\/+/, ''))
    }

    window.addEventListener('message', onMessage)
    return () => window.removeEventListener('message', onMessage)
  }, [adoptPluginPath])

  // ---- Console → plugin: back, forward, and pasted links ------------------
  useEffect(() => {
    const path = pluginPath ?? ''
    if (path === (syncedPathRef.current ?? '')) return
    syncedPathRef.current = path

    // `*`: the page's origin has no name to address it by. What is sent is
    // a route inside the plugin, to the one window the console framed.
    iframeRef.current?.contentWindow?.postMessage(
      { type: 'temps:navigate', path },
      '*'
    )
  }, [pluginPath, location.key])

  // Declared here, not inline in the JSX below: everything after this point is
  // past the `if (!plugin)` early return, and a hook called there runs only on
  // the renders where a plugin happens to be resolved. React counts hooks
  // positionally, so the first render that finds one blows up the whole tree —
  // which shows up as a blank page, not an error boundary.
  const handleLoad = useCallback(() => setIsLoading(false), [])
  const refetchPagePath = pagePath.refetch
  const handleRetry = useCallback(() => {
    setIsLoading(true)
    void refetchPagePath()
  }, [refetchPagePath])
  const handleError = useCallback(() => {
    setIsLoading(false)
    setHasError(true)
  }, [])

  if (pluginsLoading) {
    return (
      <div className="flex min-h-[400px] items-center justify-center">
        <Loader2 className="h-6 w-6 animate-spin text-muted-foreground" />
      </div>
    )
  }

  if (!plugin) {
    return (
      // The content box does not scroll for a plugin page, so this does, at
      // the height there is: a minimum height would be clipped by the box on
      // a short screen with nothing left to scroll. `m-auto` centres the card
      // when it fits and leaves its top reachable when it does not.
      <div data-plugin-missing className="flex h-full overflow-y-auto p-4">
        <Card className="m-auto w-full max-w-lg">
          <CardContent className="flex flex-col items-center px-6 py-10 text-center">
            <div className="mb-4 flex size-12 items-center justify-center rounded-full bg-muted">
              <Puzzle className="size-6 text-muted-foreground" />
            </div>
            <h1 className="text-lg font-semibold">Plugin isn&apos;t loaded</h1>
            <p className="mt-2 max-w-sm text-sm text-muted-foreground">
              No plugin with this name is added. Add it, or check the state of
              its service, in Settings &gt; Plugins.
            </p>
            <div className="mt-6 flex flex-col gap-2 sm:flex-row">
              <Button onClick={() => navigate('/settings/plugins')}>
                Manage plugins
              </Button>
              <Button variant="outline" onClick={() => navigate('/projects')}>
                All projects
              </Button>
            </div>
          </CardContent>
        </Card>
      </div>
    )
  }

  const displayName = plugin.display_name ?? plugin.name
  const iframeSrc =
    opened && opened.path
      ? `${opened.address}#/${opened.path}`
      : opened?.address
  // Shown while the address is asked for, again on a retry, and until the
  // page it leads to has loaded.
  const opening = pagePath.isFetching || (Boolean(iframeSrc) && isLoading)

  // The plugin draws its own title, so only the controls are shown: see
  // `PluginManifest::hide_header`.
  const ownHeader = plugin.hide_header === true

  return (
    // `h-full`, not `h-[calc(100vh-4rem)]`. The old value assumed exactly
    // one 4rem strip of console chrome above; the disk-space and
    // update-available banners are dismissible and stack, so whenever one
    // showed, the frame ran past the bottom of the window and the plugin
    // lost its last rows — for a chat UI, that is the composer.
    <div className="flex flex-col h-full min-h-0">
      {/* One header element for both kinds of plugin, with AI access always
          the same child of it: a manifest that starts or stops hiding the
          header while the access dialog is open (the list of plugins is
          read again when the window gets focus) must not remount the
          control, which would close the dialog and drop an unsaved choice.
          AI access sits at the right, so the plugin keeps the height a row
          of its own used to take. */}
      <div
        data-plugin-header
        className={cn(
          'flex shrink-0 items-center gap-2 border-b px-4',
          ownHeader ? 'justify-end py-1' : 'bg-background py-2'
        )}
      >
        {!ownHeader && (
          <div className="flex h-7 w-7 shrink-0 items-center justify-center rounded-md bg-muted">
            {createElement(resolvePluginIcon(plugin.nav[0]?.icon ?? 'puzzle'), {
              className: 'h-4 w-4',
            })}
          </div>
        )}
        {!ownHeader && (
          <h1 className="min-w-0 truncate text-sm font-medium">
            {displayName}
          </h1>
        )}
        {!ownHeader && (
          // A version can be a full commit id. It gives way before the
          // control at its right does, so AI access stays on a narrow screen.
          <span
            data-plugin-version
            title={`v${plugin.version}`}
            className="min-w-0 max-w-[14ch] truncate font-mono text-xs text-muted-foreground sm:max-w-[42ch]"
          >
            v{plugin.version}
          </span>
        )}
        <div className="ml-auto flex shrink-0 items-center gap-2">
          {!ownHeader && opening && (
            <Loader2 className="h-3.5 w-3.5 animate-spin text-muted-foreground" />
          )}
          <PluginConnectAgent
            name={plugin.name}
            displayName={displayName}
            open={connecting}
            onOpenChange={setConnecting}
            // The address that opens AI access, followed as a link is.
            onAiAccess={() => {
              setConnecting(false)
              navigate({ hash: PLUGIN_AI_TOOLS_ANCHOR })
            }}
          />
          <PluginAiTools
            name={plugin.name}
            onConnect={() => setConnecting(true)}
            // Each navigation has a key of its own, so following the link
            // again after closing the dialog opens it again.
            openForLink={
              location.hash === `#${PLUGIN_AI_TOOLS_ANCHOR}`
                ? location.key
                : null
            }
            historyStep={navigationType === 'POP' ? location.key : null}
          />
        </div>
      </div>

      {/* iframe container */}
      {pagePath.isError && !pagePath.isFetching ? (
        // The content box does not scroll for a plugin page, so this does:
        // an update's review, with what it asks for and its Approve button,
        // can be taller than a short screen.
        <div
          data-plugin-unavailable
          className="flex min-h-0 flex-1 flex-col overflow-y-auto"
        >
          <PluginUnavailable
            name={plugin.name}
            problem={pluginPageProblem(pagePath.error)}
            onRetry={handleRetry}
          />
        </div>
      ) : !iframeSrc || pagePath.isFetching ? (
        <div className="flex flex-1 items-center justify-center">
          <Loader2 className="h-6 w-6 animate-spin text-muted-foreground" />
        </div>
      ) : hasError ? (
        <div className="flex flex-col items-center justify-center flex-1 text-muted-foreground gap-2">
          <p className="text-sm">
            Failed to load the page of plugin{' '}
            <code className="rounded bg-muted px-1.5 py-0.5 text-xs font-mono">
              {plugin.name}
            </code>
          </p>
          <p className="text-xs">
            Make sure the plugin serves HTML at its <code>/ui/</code> endpoint.
          </p>
        </div>
      ) : (
        <iframe
          ref={iframeRef}
          src={iframeSrc}
          title={`${displayName} plugin`}
          className="flex-1 min-h-0 w-full border-0"
          onLoad={handleLoad}
          onError={handleError}
          // No `allow-same-origin`: the page is not the console. It gets an
          // origin of its own, cannot reach into this window and sends no
          // session cookie. Temps repeats the same policy as a header on
          // everything a plugin answers, for a page opened outside a frame.
          //
          // `allow-top-navigation-by-user-activation` lets a plugin link the
          // user back into the console — a plugin whose feature depends on
          // operator configuration has to be able to say "set it up here"
          // and have the link work. The `-by-user-activation` form, not the
          // blanket one: navigation is only permitted as the direct result
          // of a click, so a plugin cannot redirect the console on its own.
          sandbox="allow-scripts allow-forms allow-popups allow-top-navigation-by-user-activation"
        />
      )}
    </div>
  )
}
