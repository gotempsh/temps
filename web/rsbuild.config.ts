// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { readFileSync } from 'node:fs'
import path from 'node:path'
import { defaultAllowedOrigins, defineConfig } from '@rsbuild/core'
import { pluginReact } from '@rsbuild/plugin-react'
import {
  parseChangelog,
  selectReleaseNotes,
  type ReleaseNotes,
} from './src/lib/whats-new/changelog'

const rsbuildOutputPath = process.env.RSBUILD_OUTPUT_PATH as string | undefined
const nodeEnv = process.env.NODE_ENV as string | undefined
const tempsVersion = process.env.TEMPS_VERSION || 'dev'
const apiTarget = process.env.TEMPS_API_TARGET || 'http://localhost:8080'
// The public proxy handles ordinary Console API requests, but it does not
// tunnel Console WebSocket upgrades. Keep the normal API path realistic while
// sending every API WebSocket (deployment job log tails, container logs and
// exec, the chat live-wire, sandbox terminals, …) to the Console listener, the
// way the production binary serves them. Dev slots allocate the Console
// listener immediately after the public API port, so derive it from
// TEMPS_API_TARGET instead of silently falling back to slot zero whenever only
// the documented API override is supplied.
export const deriveConsoleTarget = (target: string) => {
  const url = new URL(target)
  const port = Number(url.port || (url.protocol === 'https:' ? 443 : 80))
  url.port = String(port + 1)
  url.pathname = ''
  url.search = ''
  url.hash = ''
  return url.origin
}
const consoleTarget =
  process.env.TEMPS_CONSOLE_TARGET || deriveConsoleTarget(apiTarget)

type ProxyRequest = { headers: Record<string, string | string[] | undefined> }

const isApiPath = (pathname: string) =>
  pathname === '/api' || pathname.startsWith('/api/')

// Classify by the request itself rather than by an allow-list of socket
// paths: a new WebSocket route then works in development without touching
// this file, instead of hanging in CONNECTING until someone notices.
export const isWebSocketUpgrade = (req: ProxyRequest) => {
  const upgrade = req.headers.upgrade
  const value = Array.isArray(upgrade) ? upgrade[0] : upgrade
  return value?.toLowerCase() === 'websocket'
}
/**
 * The MCP endpoint, mounted at the server root rather than under /api
 * (`crates/temps-mcp-server`). A production console serves it on its own
 * origin, and the Claude app extension the console builds defaults to that
 * origin, so the dev server forwards it too. `/mcp-servers` is a console page
 * and stays here.
 */
export const isMcpPath = (pathname: string) =>
  pathname === '/mcp' || pathname.startsWith('/mcp/')
export const isApiWebSocket = (pathname: string, req: ProxyRequest) =>
  isApiPath(pathname) && isWebSocketUpgrade(req)
export const isApiHttpRequest = (pathname: string, req: ProxyRequest) =>
  isApiPath(pathname) && !isWebSocketUpgrade(req)
/**
 * `changeOrigin` rewrites Host to the API target, so the server expects that
 * origin, but the browser's Origin/Referer still name this dev server, and
 * same-origin guards on unsafe session requests (e.g. email-domain project
 * access) reject them with 403. Map those headers onto the target only when
 * they name this dev server; any other origin passes through unchanged, so a
 * cross-site request is still refused.
 */
export const rewriteDevServerOrigin = (
  value: string | undefined,
  devOrigin: string,
  targetOrigin: string
) => {
  if (value === devOrigin) return targetOrigin
  if (value?.startsWith(`${devOrigin}/`)) {
    return targetOrigin + value.slice(devOrigin.length)
  }
  return undefined
}

/**
 * A local Console listener has no router in front of it and compares Origin
 * with Host, so it gets the browser's own Host. A remote instance routes by
 * Host, and answers 404 for `localhost:3000`, so a socket to it carries the
 * target's Host and, to match, the target's Origin.
 */
export const isLocalTarget = (target: string) => {
  const { hostname } = new URL(target)
  return (
    hostname === 'localhost' ||
    hostname === '[::1]' ||
    /^127(\.\d+){3}$/.test(hostname)
  )
}

/**
 * How a socket reaches the Console: Host and Origin must name the same
 * authority, whichever it is (see `isLocalTarget`). A foreign Origin is left
 * alone, so a cross-site socket is still refused.
 */
export const consoleSocketProxy = (target: string) => {
  const local = isLocalTarget(target)
  return {
    changeOrigin: !local,
    on: {
      proxyReqWs: (
        proxyReq: { setHeader(name: string, value: string): unknown },
        req: { headers: { origin?: string; host?: string } }
      ) => {
        if (local) return
        const rewritten = rewriteDevServerOrigin(
          req.headers.origin,
          `http://${req.headers.host}`,
          new URL(target).origin
        )
        if (rewritten) proxyReq.setHeader('origin', rewritten)
      },
    },
  }
}

/**
 * Which pages may call the dev server from another origin.
 *
 * The dev server would answer every preflight itself, for the local origins
 * it allows. A plugin's page runs in a sandboxed frame whose origin is `null`
 * and is none of them, so its calls to its own plugin were refused before they
 * reached the API, which is what knows the page's ticket and answers that
 * preflight. Preflights are passed on instead: the API answers the ones under
 * `/api`, as it does behind the production binary.
 */
export const devServerCors = {
  origin: defaultAllowedOrigins,
  preflightContinue: true,
}

/** The repository's changelog, which the console's "What's new" page shows. */
export const changelogPath = path.resolve(
  import.meta.dirname,
  '../CHANGELOG.md'
)

/**
 * The release notes bundled into the console, newest first.
 *
 * A build without the changelog (a source archive of `web/` alone) still
 * succeeds: the page then says it has no notes and links to the published
 * ones. Any other read failure is a broken build and stops it.
 */
export const loadReleaseNotes = (file: string): ReleaseNotes[] => {
  let markdown: string
  try {
    markdown = readFileSync(file, 'utf8')
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code !== 'ENOENT') throw error
    console.warn(
      `[whats-new] ${file} not found: the console is built without release notes`
    )
    return []
  }
  return selectReleaseNotes(parseChangelog(markdown))
}
const releaseNotes = loadReleaseNotes(changelogPath)

/** HTML shell for the console; carries `<html lang="en">`. */
export const htmlTemplatePath = path.resolve(import.meta.dirname, 'index.html')
/**
 * The licence of the Geist fonts the console serves (`src/fonts/geist`). The
 * SIL Open Font License asks for it with every copy, so the built console
 * carries it next to the font files the bundler emits.
 */
export const fontLicence = {
  from: path.resolve(import.meta.dirname, 'src/fonts/geist/OFL.txt'),
  to: 'static/font/geist-OFL.txt',
}
const consoleKitEntry = path.resolve(
  import.meta.dirname,
  'packages/console-kit/src/index.ts'
)

export default defineConfig({
  plugins: [pluginReact()],
  resolve: {
    // Workspace packages can retain their own node_modules trees (especially
    // after a dependency update). Always resolve React from the application
    // root so contexts and hooks share the renderer's singleton runtime.
    dedupe: ['react', 'react-dom'],
    alias: {
      // Local workspace package — pin explicitly so rsbuild resolves it even
      // when node_modules/@temps-sdk/console-kit is missing or stale.
      '@temps-sdk/console-kit': consoleKitEntry,
    },
  },
  source: {
    define: {
      'import.meta.env.TEMPS_VERSION': JSON.stringify(tempsVersion),
      // The notes are read on one page and stay in its chunk; the sidebar's
      // unread mark needs only the newest version, on every page.
      'import.meta.env.TEMPS_RELEASE_NOTES': JSON.stringify(releaseNotes),
      'import.meta.env.TEMPS_RELEASE_NOTES_VERSION': JSON.stringify(
        releaseNotes[0]?.version ?? ''
      ),
    },
  },
  html: {
    title: 'Temps',
    favicon: './src/favicon.png',
    // Rsbuild's built-in shell is a bare `<html>`; this one declares the
    // document language so assistive technology reads it correctly
    // (WCAG 3.1.1).
    template: htmlTemplatePath,
  },
  server: {
    cors: devServerCors,
    // API WebSockets go to the Console listener, the remaining /api surface
    // to the API listener. Use the native http-proxy-middleware filter: its
    // WebSocket upgrade handler evaluates every configured proxy, so a broad
    // unfiltered entry corrupts the socket after the Console handler has
    // accepted it.
    proxy: [
      {
        pathFilter: isApiWebSocket,
        target: consoleTarget,
        ws: true,
        ...consoleSocketProxy(consoleTarget),
      },
      {
        // Ordinary API requests are HTTP-only. Registering this broad proxy as
        // WebSocket-capable makes http-proxy-middleware attach a second upgrade
        // handler; depending on handler order it can consume/corrupt a socket
        // even though the path filter excludes upgrades.
        pathFilter: isApiHttpRequest,
        // Override to point the dev server at a different backend (e.g. the
        // dev-cluster control plane on :80): TEMPS_API_TARGET=http://localhost:80
        target: apiTarget,
        headers: {},
        changeOrigin: true,
        ws: false,
        on: {
          proxyReq: (proxyReq, req) => {
            const devOrigin = `http://${req.headers.host}`
            const targetOrigin = new URL(apiTarget).origin
            for (const name of ['origin', 'referer']) {
              const header = proxyReq.getHeader(name)
              const rewritten = rewriteDevServerOrigin(
                typeof header === 'string' ? header : undefined,
                devOrigin,
                targetOrigin
              )
              if (rewritten) proxyReq.setHeader(name, rewritten)
            }
          },
        },
      },
      {
        // MCP clients authenticate with a bearer key, not the session cookie,
        // so the Origin rewrite above does not apply; plain HTTP only.
        pathFilter: (pathname: string) => isMcpPath(pathname),
        target: apiTarget,
        changeOrigin: true,
        ws: false,
      },
    ],
    headers: {
      'Cache-Control': 'no-cache, no-store, must-revalidate',
      Pragma: 'no-cache',
      Expires: '0',
    },
  },
  output: {
    copy: [fontLicence],
    // Allow custom output path from environment variable (used by Rust build.rs)
    ...(rsbuildOutputPath && {
      distPath: {
        root: rsbuildOutputPath,
      },
    }),
    // Add contenthash to filenames for cache busting
    filename: {
      js: '[name].[contenthash:8].js',
      css: '[name].[contenthash:8].css',
    },
    // Disable caching in development
    ...(nodeEnv === 'development' && {
      filename: {
        js: '[name].js?v=[hash:8]',
        css: '[name].css?v=[hash:8]',
      },
    }),
  },
  dev: {
    lazyCompilation: false,
  },
})
