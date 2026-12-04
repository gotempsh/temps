// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * TempsClient -- typed async client for querying platform data over
 * the WebSocket data channel.
 *
 * Mirrors: crates/temps-plugin-sdk/src/client.rs
 *
 * The client maintains a monotonically increasing request ID and a map
 * of pending requests. Each request sends a `ChannelRequest` frame over
 * the WebSocket and waits for a matching `ChannelResponse` by ID.
 */

import type {
  ApiAnswer,
  ChannelMessage,
  ChannelRequest,
  ChannelResponse,
  ProjectInfo,
  EnvironmentInfo,
  DeploymentInfo,
  PluginEvent,
  PluginHostCapabilities,
  PluginAiRequest,
  PluginAiResponse,
} from "./types.js";
import {
  ChannelClosedError,
  ChannelTimeoutError,
  PlatformError,
  PluginSdkError,
} from "./errors.js";

const DEFAULT_TIMEOUT_MS = 10_000;
/** A little longer than the platform allows itself, so its answer wins. */
const API_READ_TIMEOUT_MS = 35_000;

/**
 * Minimal WebSocket-like interface accepted by TempsClient.
 * Compatible with both the `ws` package and the Bun WebSocket adapter.
 */
export interface WsLike {
  on(event: string, fn: (...args: unknown[]) => void): void;
  send(data: string, cb?: (err?: Error) => void): void;
  close(): void;
}

interface PendingRequest {
  method: string;
  resolve: (value: unknown) => void;
  reject: (reason: Error) => void;
  timer: ReturnType<typeof setTimeout>;
}

export class TempsClient {
  private ws: WsLike;
  private nextId = 1;
  private pending = new Map<number, PendingRequest>();
  private closed = false;
  private eventHandler?: (event: PluginEvent) => void;
  private timeoutMs: number;

  constructor(ws: WsLike, options?: { timeoutMs?: number }) {
    this.ws = ws;
    this.timeoutMs = options?.timeoutMs ?? DEFAULT_TIMEOUT_MS;

    this.ws.on("message", (data: unknown) => {
      this.handleMessage(data);
    });

    // A channel the platform can connect again says so; requests made while
    // it was closed have already failed, new ones go over the new connection.
    this.ws.on("open", () => {
      this.closed = false;
    });

    this.ws.on("close", () => {
      this.closed = true;
      // Reject all pending requests
      for (const [id, pending] of this.pending) {
        clearTimeout(pending.timer);
        pending.reject(new ChannelClosedError());
        this.pending.delete(id);
      }
    });

    this.ws.on("error", (err: unknown) => {
      const msg = err instanceof Error ? err.message : String(err);
      console.error("[temps-plugin] WebSocket error:", msg);
    });
  }

  /**
   * Register a handler for platform events pushed over the channel.
   */
  onEvent(handler: (event: PluginEvent) => void): void {
    this.eventHandler = handler;
  }

  // -------------------------------------------------------------------------
  // Platform Data Queries
  // -------------------------------------------------------------------------

  async getProject(projectId: number): Promise<ProjectInfo> {
    return this.request<ProjectInfo>("get_project", { project_id: projectId });
  }

  async listProjects(limit?: number): Promise<ProjectInfo[]> {
    return this.request<ProjectInfo[]>("list_projects", { limit });
  }

  async getEnvironment(environmentId: number): Promise<EnvironmentInfo> {
    return this.request<EnvironmentInfo>("get_environment", {
      environment_id: environmentId,
    });
  }

  async listEnvironments(projectId: number): Promise<EnvironmentInfo[]> {
    return this.request<EnvironmentInfo[]>("list_environments", {
      project_id: projectId,
    });
  }

  async getDeployment(deploymentId: number): Promise<DeploymentInfo> {
    return this.request<DeploymentInfo>("get_deployment", {
      deployment_id: deploymentId,
    });
  }

  async getLastDeployment(
    projectId: number,
    environmentId?: number,
  ): Promise<DeploymentInfo> {
    return this.request<DeploymentInfo>("get_last_deployment", {
      project_id: projectId,
      environment_id: environmentId,
    });
  }

  async listDeployments(
    projectId: number,
    options?: { environmentId?: number; limit?: number },
  ): Promise<DeploymentInfo[]> {
    return this.request<DeploymentInfo[]>("list_deployments", {
      project_id: projectId,
      environment_id: options?.environmentId,
      limit: options?.limit,
    });
  }

  /**
   * Read any platform endpoint this plugin was granted, as the user who called
   * the plugin.
   *
   * `path` is the one in the API reference, without `/api`. The manifest must
   * request the permission the endpoint needs, an administrator must have
   * granted it for the project, and the user must hold it too; a refusal
   * rejects with a `PlatformError` whose `reason` says which is missing.
   * `actorToken` is `extractAuthContext(req)?.actorToken`.
   *
   * @example
   * ```ts
   * const { status, body } = await ctx.temps.readApi<Scan>(
   *   auth.actorToken,
   *   "/deployments/90/vulnerability-scan",
   * );
   * ```
   */
  async readApi<T = unknown>(
    actorToken: string,
    path: string,
    query?: Record<string, string | number | boolean | undefined>,
  ): Promise<ApiAnswer<T>> {
    const answer = await this.readApiText(actorToken, path, query);
    if (!answer.body) return { status: answer.status, body: null as T };
    try {
      return { status: answer.status, body: JSON.parse(answer.body) as T };
    } catch {
      throw new PluginSdkError(
        `GET ${path} answered with ${answer.body.length} characters that are not JSON; read it with readApiText`,
      );
    }
  }

  /**
   * Read an endpoint that answers with text rather than JSON, such as a text
   * blob, under the same rules as {@link readApi}. The body is returned as the
   * platform sent it.
   */
  async readApiText(
    actorToken: string,
    path: string,
    query?: Record<string, string | number | boolean | undefined>,
  ): Promise<ApiAnswer<string>> {
    const search = new URLSearchParams();
    for (const [name, value] of Object.entries(query ?? {})) {
      if (value !== undefined) search.set(name, String(value));
    }
    const answer = await this.request<{ status: number; body: string }>(
      "api_call",
      {
        method: "GET",
        path,
        query: search.size > 0 ? search.toString() : undefined,
        actor: actorToken,
      },
      API_READ_TIMEOUT_MS,
    );
    return { status: answer.status, body: answer.body };
  }

  // -------------------------------------------------------------------------
  // Low-level request/response
  // -------------------------------------------------------------------------

  /**
   * Send a typed channel request and wait for the response.
   */
  private request<T>(
    method: string,
    params: Record<string, unknown>,
    timeoutMs = this.timeoutMs,
  ): Promise<T> {
    if (this.closed) {
      return Promise.reject(new ChannelClosedError());
    }

    const id = this.nextId++;

    // Filter out undefined values from params
    const cleanParams: Record<string, unknown> = {};
    for (const [key, value] of Object.entries(params)) {
      if (value !== undefined) {
        cleanParams[key] = value;
      }
    }

    const msg: ChannelRequest = {
      type: "request",
      id,
      call: { method, params: cleanParams },
    };

    return new Promise<T>((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pending.delete(id);
        reject(new ChannelTimeoutError(method, timeoutMs));
      }, timeoutMs);

      this.pending.set(id, {
        method,
        resolve: resolve as (value: unknown) => void,
        reject,
        timer,
      });

      try {
        this.ws.send(JSON.stringify(msg), (err) => {
          if (err) {
            clearTimeout(timer);
            this.pending.delete(id);
            reject(err);
          }
        });
      } catch (error) {
        clearTimeout(timer);
        this.pending.delete(id);
        reject(error);
      }
    });
  }

  private handleMessage(data: unknown): void {
    let msg: ChannelMessage;
    try {
      const str = typeof data === "string" ? data : String(data);
      msg = JSON.parse(str) as ChannelMessage;
    } catch {
      console.error("[temps-plugin] Failed to parse channel message");
      return;
    }

    switch (msg.type) {
      case "response":
        this.handleResponse(msg as ChannelResponse);
        break;
      case "event":
        if (this.eventHandler) {
          this.eventHandler(msg.event);
        }
        break;
      case "request":
        // Plugins don't handle inbound requests from the host (yet)
        console.warn(
          `[temps-plugin] Received unexpected request: ${msg.call.method}`,
        );
        break;
    }
  }

  private handleResponse(msg: ChannelResponse): void {
    const pending = this.pending.get(msg.id);
    if (!pending) {
      console.warn(
        `[temps-plugin] Received response for unknown request ID: ${msg.id}`,
      );
      return;
    }

    clearTimeout(pending.timer);
    this.pending.delete(msg.id);

    if (msg.outcome && "err" in msg.outcome) {
      pending.reject(
        new PlatformError(
          msg.outcome.err.code,
          msg.outcome.err.message,
          msg.outcome.err.reason,
        ),
      );
    } else if (
      msg.outcome &&
      "ok" in msg.outcome &&
      msg.outcome.ok.method === pending.method
    ) {
      pending.resolve(msg.outcome.ok.result);
    } else {
      pending.reject(
        new Error(
          `Platform channel response does not match ${pending.method}; rebuild the plugin against this Temps version`,
        ),
      );
    }
  }

  /**
   * Close the WebSocket connection.
   */
  close(): void {
    this.closed = true;
    for (const pending of this.pending.values()) {
      clearTimeout(pending.timer);
      pending.reject(new ChannelClosedError());
    }
    this.pending.clear();
    this.ws.close();
  }
  /** Read live host grants. Do not cache this as an authorization decision. */
  async getHostCapabilities(): Promise<PluginHostCapabilities> {
    return this.request<PluginHostCapabilities>("get_host_capabilities", {});
  }

  /** Generate through the host's configured AI provider, without exposing its credentials. */
  async generateAi(input: PluginAiRequest): Promise<PluginAiResponse> {
    // Explicit fields prevent accidental forwarding of credentials or actor identifiers.
    return this.request<PluginAiResponse>(
      "generate_ai",
      {
        purpose: input.purpose,
        prompt: input.prompt,
        system: input.system,
        max_tokens: input.max_tokens,
        temperature: input.temperature,
      },
      65_000,
    );
  }
}
