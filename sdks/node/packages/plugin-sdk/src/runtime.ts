// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Readable } from "node:stream";

/**
 * Plugin runtime -- handles the full lifecycle of a Temps external plugin.
 *
 * Mirrors: crates/temps-plugin-sdk/src/runtime.rs
 *
 * Built for Bun -- compiled to a single binary via `bun build --compile`.
 *
 * A plugin runs as an ordinary Temps service: with no `--socket-path` it
 * listens on the service port and waits for Temps to attach (see
 * `runAsService`). The lifecycle below is the older one, where Temps starts
 * the plugin as a child process and hands it a socket.
 *
 * Lifecycle:
 * 1. Parse non-secret CLI arguments (--socket-path, --data-dir)
 * 2. Emit protocol-2 hello and receive private launch configuration on stdin
 * 3. Start Bun.serve on Unix domain socket
 * 4. Emit ready to stdout (handshake phase 2)
 * 5. Accept WebSocket connection from host on /_temps/channel
 * 6. Create PluginContext with TempsClient
 * 7. Call plugin.onStart()
 * 8. Serve plugin routes, health, events, and embedded UI
 * 9. Handle SIGTERM for graceful shutdown
 */

import { existsSync, mkdirSync, unlinkSync } from "node:fs";
import { dirname } from "node:path";
import type { TempsPlugin, PluginArgs, PluginEvent } from "./types.js";
import { TempsClient, type WsLike } from "./client.js";
import { PluginContext } from "./context.js";
import {
  emitManifest,
  emitReady,
  PLUGIN_CHANNEL_PATH,
  extractAuthContext,
} from "./protocol.js";
import {
  createEmbeddedUiHandler,
  uiDirectoryResponse,
  type EmbeddedAssets,
} from "./ui.js";
import { ArgsError, InitializationError } from "./errors.js";
import {
  readLaunchConfig,
  authenticatedHostRequest,
  requiresHostAuthentication,
  validateHealthPath,
} from "./launch.js";
import {
  PLUGIN_HELLO_PATH,
  PlatformChannel,
  serviceDataDir,
  serviceEnvironment,
  startedAsChildProcess,
} from "./service.js";

/**
 * Run a Temps plugin. This is the main entry point.
 *
 * @example
 * ```ts
 * import { runPlugin, createManifest } from "@temps-sdk/plugin";
 *
 * runPlugin({
 *   manifest: () => createManifest("my-plugin", "0.1.0")
 *     .displayName("My Plugin")
 *     .addNav("Dashboard", "layout-dashboard", "/dashboard")
 *     .build(),
 *
 *   handler: (ctx) => async (req, res) => {
 *     res.writeHead(200, { "Content-Type": "application/json" });
 *     res.end(JSON.stringify({ hello: "world" }));
 *   },
 * });
 * ```
 */
export async function runPlugin(plugin: TempsPlugin): Promise<void> {
  const argv = process.argv.slice(2);
  if (!startedAsChildProcess(argv)) return runAsService(plugin);

  // 1. Parse CLI arguments
  const args = parseArgs(argv);

  // Ensure data directory exists
  mkdirSync(args.dataDir, { recursive: true });

  const manifest = plugin.manifest();
  validateHealthPath(manifest.health_path, manifest.name);

  // 2. Emit manifest (handshake phase 1)
  emitManifest(manifest);
  const launch = await readLaunchConfig(Bun.stdin.stream(), manifest.name);

  // Ensure socket directory exists and clean up stale socket
  const socketDir = dirname(args.socketPath);
  mkdirSync(socketDir, { recursive: true });
  if (existsSync(args.socketPath)) {
    unlinkSync(args.socketPath);
  }

  // Channel connection promise -- resolved when the host connects
  let resolveChannel: ((client: TempsClient) => void) | undefined;
  const channelReady = new Promise<TempsClient>((resolve) => {
    resolveChannel = resolve;
  });

  // Track state
  let currentContext: PluginContext | undefined;
  let pluginReady = false;
  let channelAccepted = false;

  // Embedded UI
  const embeddedAssets = plugin.embeddedUiAssets?.();
  // Embedded files take priority over a directory of them.
  const uiDistPath = embeddedAssets ? undefined : plugin.uiDistPath?.();
  const hasUi = embeddedAssets !== undefined || uiDistPath !== undefined;

  // Build embedded UI handler if available
  const embeddedUiHandler = embeddedAssets
    ? createEmbeddedUiHandler(embeddedAssets)
    : undefined;

  // Active plugin fetch handler -- set once plugin is initialized
  let pluginFetch: ((req: Request) => Response | Promise<Response>) | undefined;

  // Bun WebSocket adapter plumbing
  const wsMessageListeners = new Map<unknown, Set<(data: string) => void>>();
  const wsCloseListeners = new Map<unknown, Set<() => void>>();

  // 3. Start Bun.serve on Unix socket
  const server = Bun.serve({
    unix: args.socketPath,

    fetch(req: Request, server) {
      const url = new URL(req.url);

      // Health discloses no caller data. Every other route, including public
      // plugin routes forwarded by Temps, must carry the host assertion.
      if (
        requiresHostAuthentication(url.pathname, manifest.health_path) &&
        !authenticatedHostRequest(req.headers, launch.auth_secret)
      ) {
        return new Response("Unauthorized", { status: 401 });
      }

      // WebSocket upgrade for platform channel
      if (url.pathname === PLUGIN_CHANNEL_PATH) {
        if (channelAccepted)
          return new Response("Channel already connected", { status: 409 });
        if (server.upgrade(req)) {
          channelAccepted = true;
          return undefined as unknown as Response;
        }
        return new Response("WebSocket upgrade failed", { status: 500 });
      }

      // Health endpoint -- always available
      if (url.pathname === manifest.health_path || url.pathname === "/health") {
        return Response.json({ status: "ok", plugin: manifest.name });
      }

      // Event delivery endpoint
      if (url.pathname === "/_events" && req.method === "POST") {
        return handleEventDelivery(req, plugin, currentContext);
      }

      // Not initialized yet
      if (!pluginReady || !pluginFetch) {
        return new Response("Plugin initializing", { status: 503 });
      }

      // Try embedded UI
      if (embeddedUiHandler) {
        const uiResponse = handleEmbeddedUi(url, embeddedAssets!);
        if (uiResponse) return uiResponse;
      } else if (uiDistPath !== undefined) {
        const uiResponse = uiDirectoryResponse(uiDistPath, url.pathname);
        if (uiResponse) return uiResponse;
      }

      // Delegate to plugin
      return pluginFetch(req);
    },

    websocket: {
      open(ws) {
        wsMessageListeners.set(ws, new Set());
        wsCloseListeners.set(ws, new Set());

        const adapter = createWsAdapter(
          ws,
          wsMessageListeners,
          wsCloseListeners,
        );
        const client = new TempsClient(adapter);
        resolveChannel?.(client);
      },
      message(ws, message) {
        const msgStr =
          typeof message === "string" ? message : message.toString();
        const listeners = wsMessageListeners.get(ws);
        if (listeners) {
          for (const fn of listeners) fn(msgStr);
        }
      },
      close(ws) {
        const listeners = wsCloseListeners.get(ws);
        if (listeners) {
          for (const fn of listeners) fn();
        }
        wsMessageListeners.delete(ws);
        wsCloseListeners.delete(ws);
      },
    },
  });

  // 4. Emit ready (handshake phase 2)
  emitReady(hasUi, plugin.openapi?.());

  // 5. Wait for the host to connect via WebSocket channel (with timeout)
  const channelTimeoutMs = 30_000;
  let client: TempsClient;
  try {
    client = await Promise.race([
      channelReady,
      new Promise<never>((_, reject) =>
        setTimeout(
          () => reject(new Error("Channel connection timeout")),
          channelTimeoutMs,
        ),
      ),
    ]);
  } catch {
    console.error(
      "[temps-plugin] Warning: platform channel not connected, running without platform data access",
    );
    client = null as unknown as TempsClient;
  }

  // 6. Create PluginContext
  const ctx = new PluginContext({
    pluginName: manifest.name,
    dataDir: args.dataDir,
    authSecret: launch.auth_secret,
    client,
  });
  currentContext = ctx;

  if (client) {
    client.onEvent((event: PluginEvent) => {
      plugin.onEvent?.(ctx, event);
    });
  }

  // 7. Call plugin.onStart()
  try {
    await plugin.onStart?.(ctx);
  } catch (err) {
    throw new InitializationError(
      manifest.name,
      err instanceof Error ? err.message : String(err),
    );
  }

  // 8. Mount the plugin handler
  const nodeHandler = await plugin.handler(ctx);

  // Wrap the Node-style (req, res) handler into a Bun fetch handler
  pluginFetch = (req: Request) => nodeRequestBridge(req, nodeHandler);
  pluginReady = true;

  // 9. Graceful shutdown
  const shutdown = async () => {
    console.error(`[temps-plugin] Shutting down ${manifest.name}...`);
    try {
      await plugin.onShutdown?.();
    } catch (err) {
      console.error("[temps-plugin] Error during shutdown:", err);
    }
    client?.close();
    server.stop();

    if (existsSync(args.socketPath)) {
      try {
        unlinkSync(args.socketPath);
      } catch {
        /* ignore */
      }
    }
    process.exit(0);
  };

  process.on("SIGTERM", shutdown);
  process.on("SIGINT", shutdown);

  console.error(
    `[temps-plugin] ${manifest.display_name ?? manifest.name} v${manifest.version} running on ${args.socketPath}`,
  );
}

// ---------------------------------------------------------------------------
// Running as a Temps service
// ---------------------------------------------------------------------------

/**
 * Run the plugin as a Temps service.
 *
 * The plugin listens on the port its deployment was given and answers only
 * its health route until Temps presents the secret both sides derive from the
 * deployment token. Temps reads the manifest from the hello route, then opens
 * the platform channel; the plugin's own routes are served from then on.
 *
 * Temps opens the channel again after it restarts or the network breaks, and
 * the same client carries on over the new connection. The plugin waits for
 * the first connection for as long as it takes: its container starts it, not
 * Temps, and an administrator may add the service as a plugin much later.
 */
async function runAsService(plugin: TempsPlugin): Promise<void> {
  const manifest = plugin.manifest();
  validateHealthPath(manifest.health_path, manifest.name);

  // A service is never given the control-plane database or the instance data
  // directory. Say so here instead of starting a plugin that would fail on
  // its first query.
  const asksForHostData = (manifest as { requires_host_data_access?: boolean })
    .requires_host_data_access;
  if (manifest.requires_db || asksForHostData) {
    throw new InitializationError(
      manifest.name,
      "the manifest asks for the control-plane database or the instance data directory, which a plugin running as a Temps service never receives. Remove requires_db and requires_host_data_access; link a database to the service for the plugin's own data and use the platform API for everything else.",
    );
  }

  const environment = serviceEnvironment(process.env);
  const dataDir = serviceDataDir(manifest.name, environment.dataDir);

  const embeddedAssets = plugin.embeddedUiAssets?.();
  // Embedded files take priority over a directory of them.
  const uiDistPath = embeddedAssets ? undefined : plugin.uiDistPath?.();
  const hello = {
    protocol_version: 2,
    manifest,
    has_ui: embeddedAssets !== undefined || uiDistPath !== undefined,
    openapi: plugin.openapi?.(),
  };

  // The client exists before the platform connects, and outlives every
  // connection the platform makes.
  const channel = new PlatformChannel();
  const client = new TempsClient(channel);
  const ctx = new PluginContext({
    pluginName: manifest.name,
    dataDir,
    authSecret: environment.authSecret,
    client,
  });
  client.onEvent((event: PluginEvent) => {
    plugin.onEvent?.(ctx, event);
  });

  let platformConnected: (() => void) | undefined;
  const connected = new Promise<void>((resolve) => {
    platformConnected = resolve;
  });
  let pluginFetch: ((req: Request) => Response | Promise<Response>) | undefined;
  const sockets = new Map<unknown, BunSocketListeners>();

  const server = Bun.serve({
    port: environment.port,
    hostname: "0.0.0.0",

    fetch(req: Request, server) {
      const url = new URL(req.url);

      // Health discloses no caller data, and the deployment's own health
      // check has no secret to present. Everything else must carry it.
      if (
        requiresHostAuthentication(url.pathname, manifest.health_path) &&
        !authenticatedHostRequest(req.headers, environment.authSecret)
      ) {
        return new Response("Unauthorized", { status: 401 });
      }

      if (url.pathname === PLUGIN_HELLO_PATH && req.method === "GET") {
        return Response.json(hello);
      }

      // The platform connects whenever it needs to; a new connection
      // replaces the one in use.
      if (url.pathname === PLUGIN_CHANNEL_PATH) {
        if (server.upgrade(req)) return undefined as unknown as Response;
        return new Response("WebSocket upgrade failed", { status: 500 });
      }

      if (url.pathname === manifest.health_path || url.pathname === "/health") {
        return Response.json({ status: "ok", plugin: manifest.name });
      }

      if (!pluginFetch) {
        return new Response(
          "Plugin is waiting for Temps to connect the platform channel",
          { status: 503 },
        );
      }

      if (url.pathname === "/_events" && req.method === "POST") {
        return handleEventDelivery(req, plugin, ctx);
      }

      if (embeddedAssets) {
        const uiResponse = handleEmbeddedUi(url, embeddedAssets);
        if (uiResponse) return uiResponse;
      } else if (uiDistPath !== undefined) {
        const uiResponse = uiDirectoryResponse(uiDistPath, url.pathname);
        if (uiResponse) return uiResponse;
      }

      return pluginFetch(req);
    },

    websocket: {
      open(ws) {
        const listeners: BunSocketListeners = {
          message: new Set(),
          close: new Set(),
        };
        sockets.set(ws, listeners);
        channel.attach(bunSocket(ws, listeners));
        platformConnected?.();
      },
      message(ws, message) {
        const text = typeof message === "string" ? message : message.toString();
        for (const fn of sockets.get(ws)?.message ?? []) fn(text);
      },
      close(ws) {
        for (const fn of sockets.get(ws)?.close ?? []) fn();
        sockets.delete(ws);
      },
    },
  });

  console.error(
    `[temps-plugin] ${manifest.display_name ?? manifest.name} v${manifest.version} listening on port ${server.port}; waiting for Temps to connect`,
  );

  let stopping = false;
  const shutdown = async () => {
    if (stopping) return;
    stopping = true;
    console.error(`[temps-plugin] Shutting down ${manifest.name}...`);
    try {
      await plugin.onShutdown?.();
    } catch (err) {
      console.error("[temps-plugin] Error during shutdown:", err);
    }
    client.close();
    server.stop(true);
    process.exit(0);
  };
  process.on("SIGTERM", shutdown);
  process.on("SIGINT", shutdown);

  await connected;

  try {
    await plugin.onStart?.(ctx);
  } catch (err) {
    server.stop(true);
    throw new InitializationError(
      manifest.name,
      err instanceof Error ? err.message : String(err),
    );
  }

  const nodeHandler = await plugin.handler(ctx);
  pluginFetch = (req: Request) => nodeRequestBridge(req, nodeHandler);

  console.error(
    `[temps-plugin] ${manifest.display_name ?? manifest.name} v${manifest.version} connected to Temps and serving requests`,
  );
}

interface BunSocketListeners {
  message: Set<(data: string) => void>;
  close: Set<() => void>;
}

/** One accepted Bun WebSocket as the connection a `PlatformChannel` uses. */
function bunSocket(
  ws: { send: (msg: string | Buffer) => unknown; close: () => void },
  listeners: BunSocketListeners,
): WsLike {
  return {
    on(event: string, fn: (...args: unknown[]) => void) {
      if (event === "message")
        listeners.message.add(fn as (data: string) => void);
      else if (event === "close") listeners.close.add(fn as () => void);
    },
    send(data: string, cb?: (err?: Error) => void) {
      try {
        ws.send(data);
        cb?.();
      } catch (err) {
        cb?.(err as Error);
      }
    },
    close() {
      ws.close();
    },
  };
}

// ---------------------------------------------------------------------------
// Embedded UI serving (pure Bun Response)
// ---------------------------------------------------------------------------

function handleEmbeddedUi(
  url: URL,
  assets: EmbeddedAssets,
): Response | undefined {
  const pathname = url.pathname;

  // Redirect /ui to /ui/
  if (pathname === "/ui") {
    return new Response(null, {
      status: 302,
      headers: { Location: "/ui/" },
    });
  }

  if (!pathname.startsWith("/ui/")) {
    return undefined;
  }

  const relativePath = pathname.slice("/ui/".length) || "index.html";

  if (relativePath.includes("..")) {
    return new Response("Forbidden", { status: 403 });
  }

  // Exact match
  const file = assets.get(relativePath);
  if (file) {
    return new Response(new Uint8Array(file.content), {
      headers: {
        "Content-Type": file.contentType,
        "Content-Length": String(file.content.byteLength),
        "Cache-Control": file.immutable
          ? "public, max-age=31536000, immutable"
          : "no-cache, no-store, must-revalidate",
      },
    });
  }

  // SPA fallback for paths without file extensions
  const hasExt = (relativePath.split("/").pop() ?? "").includes(".");
  if (!hasExt) {
    const index = assets.get("index.html");
    if (index) {
      return new Response(new Uint8Array(index.content), {
        headers: {
          "Content-Type": index.contentType,
          "Content-Length": String(index.content.byteLength),
          "Cache-Control": "no-cache, no-store, must-revalidate",
        },
      });
    }
  }

  return new Response("Not Found", { status: 404 });
}

// ---------------------------------------------------------------------------
// Bun WebSocket -> WsLike adapter
// ---------------------------------------------------------------------------

function createWsAdapter(
  ws: { send: (msg: string | Buffer) => void; close: () => void },
  messageListeners: Map<unknown, Set<(data: string) => void>>,
  closeListeners: Map<unknown, Set<() => void>>,
): WsLike {
  return {
    on(event: string, fn: (...args: unknown[]) => void) {
      if (event === "message") {
        messageListeners.get(ws)?.add(fn as (data: string) => void);
      } else if (event === "close") {
        closeListeners.get(ws)?.add(fn as () => void);
      }
    },
    send(data: string, cb?: (err?: Error) => void) {
      try {
        ws.send(data);
        cb?.();
      } catch (err) {
        cb?.(err as Error);
      }
    },
    close() {
      ws.close();
    },
  };
}

// ---------------------------------------------------------------------------
// Node (req, res) handler -> Bun fetch bridge
// ---------------------------------------------------------------------------

import type { IncomingMessage, ServerResponse } from "node:http";

async function nodeRequestBridge(
  req: Request,
  handler: (req: IncomingMessage, res: ServerResponse) => void | Promise<void>,
): Promise<Response> {
  const url = new URL(req.url);

  return new Promise<Response>((resolve) => {
    // A real readable supports both event-based plugins and async iteration.
    const fakeReq = Readable.from(
      (async function* () {
        const reader = req.body?.getReader();
        if (!reader) return;
        try {
          while (true) {
            const { done, value } = await reader.read();
            if (done) break;
            yield Buffer.from(value);
          }
        } finally {
          reader.releaseLock();
        }
      })(),
    ) as IncomingMessage;
    fakeReq.url = url.pathname + url.search;
    fakeReq.method = req.method;
    fakeReq.headers = {};
    req.headers.forEach((value, name) => {
      fakeReq.headers[name] = value;
    });
    fakeReq.on("error", () =>
      resolve(new Response("Plugin request failed", { status: 500 })),
    );

    // Response collector shim
    let statusCode = 200;
    const resHeaders: Record<string, string> = {};
    const chunks: Buffer[] = [];

    const fakeRes = Object.create(null) as ServerResponse;
    fakeRes.writeHead = ((code: number, h?: Record<string, string>) => {
      statusCode = code;
      if (h) Object.assign(resHeaders, h);
      return fakeRes;
    }) as typeof fakeRes.writeHead;

    fakeRes.end = ((data?: string | Buffer) => {
      if (data)
        chunks.push(typeof data === "string" ? Buffer.from(data) : data);
      const body = Buffer.concat(chunks);
      resolve(
        new Response(body.length > 0 ? body : null, {
          status: statusCode,
          headers: resHeaders,
        }),
      );
    }) as typeof fakeRes.end;

    fakeRes.write = ((data: string | Buffer) => {
      chunks.push(typeof data === "string" ? Buffer.from(data) : data);
      return true;
    }) as typeof fakeRes.write;

    // Catch asynchronous plugin failures as well as synchronous exceptions.
    Promise.resolve()
      .then(() => handler(fakeReq, fakeRes))
      .catch(() => {
        resolve(new Response("Plugin handler failed", { status: 500 }));
      });
  });
}

// ---------------------------------------------------------------------------
// Event delivery handler (POST /_events)
// ---------------------------------------------------------------------------

async function handleEventDelivery(
  req: Request,
  plugin: TempsPlugin,
  ctx?: PluginContext,
): Promise<Response> {
  try {
    const event = (await req.json()) as PluginEvent;
    if (ctx) {
      plugin.onEvent?.(ctx, event);
    }
    return Response.json({ ok: true });
  } catch (err) {
    return Response.json(
      {
        error: "Invalid event payload",
        detail: err instanceof Error ? err.message : String(err),
      },
      { status: 400 },
    );
  }
}

// ---------------------------------------------------------------------------
// CLI argument parsing
// ---------------------------------------------------------------------------

function parseArgs(argv: string[]): Pick<PluginArgs, "socketPath" | "dataDir"> {
  const args: Partial<Pick<PluginArgs, "socketPath" | "dataDir">> = {};

  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i]!;
    const next = argv[i + 1];

    switch (arg) {
      case "--socket-path":
        args.socketPath = next;
        i++;
        break;
      case "--database-url":
      case "--auth-secret":
        throw new ArgsError(
          "Privileged launch values must arrive over the protocol 2 stdin handshake; update Temps",
        );
      case "--data-dir":
        args.dataDir = next;
        i++;
        break;
    }
  }

  if (!args.socketPath) {
    throw new ArgsError("--socket-path is required");
  }
  if (!args.dataDir) {
    throw new ArgsError("--data-dir is required");
  }

  return { socketPath: args.socketPath, dataDir: args.dataDir };
}
