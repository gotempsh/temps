// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import type { Command } from "commander";
import { requireAuth } from "../../config/store.js";
import { client, setupClient, getErrorMessage } from "../../lib/api-client.js";
import { CliError } from "../../utils/errors.js";
import { EXIT_FAILURE } from "../../utils/exit-status.js";

/** A plugin command that cannot run as asked, with the reason to show. */
export class PluginCommandError extends CliError {
  constructor(message: string, exitCode: number = EXIT_FAILURE) {
    super(message, "PLUGIN_ERROR", exitCode);
    this.name = "PluginCommandError";
  }
}

/** A plugin name as Temps accepts it. */
export function pluginName(name: string): string {
  if (!/^[a-z0-9][a-z0-9-]{0,63}$/.test(name))
    throw new PluginCommandError(
      "Enter a plugin name: lowercase letters, digits and hyphens, at most 64 characters.",
    );
  return name;
}

const HOST_PERMISSIONS = [
  "ai_generate",
  "projects_read",
  "environments_read",
  "deployments_read",
  "events_read",
  "api_read",
  "api_write",
] as const;

/** The areas of Temps a permission to change can be narrowed to. */
const WRITE_AREAS = ["projects", "environments", "deployments"] as const;

/** How many services a permission to change can be limited to. */
const MAX_WRITE_PROJECTS = 100;

/** How many services one permission to read can be limited to. */
const MAX_READ_PROJECTS = 1000;

/** A permission and the services it reaches; `null` is every service. */
type PermissionScope = { permission: string; project_ids: number[] | null };

type GrantConfig = {
  permissions: (typeof HOST_PERMISSIONS)[number][];
  ai_daily_call_limit: number;
  ai_max_output_tokens: number;
  /** What `api_write` may change. Empty: nothing. */
  write_areas: (typeof WRITE_AREAS)[number][];
  /** The services its changes are limited to; `null` is every service. */
  write_project_ids: number[] | null;
  /** Platform permissions to read with. Left out: as they are. */
  api_permissions?: PermissionScope[];
  /** Limits of `permissions` to some services. Left out: as they are. */
  permission_projects?: PermissionScope[];
};

export type GrantOptions = {
  grant?: readonly string[];
  api?: readonly string[];
  limit?: readonly string[];
  aiDailyCalls?: string;
  aiMaxTokens?: string;
  write?: readonly string[];
  writeProject?: readonly string[];
  clear?: boolean;
};

/**
 * The permissions of `--api` or `--limit`, each with the services it is
 * limited to: `vulnerability_scans:read=7,9`. The word `none` alone is an
 * empty list.
 */
function permissionScopes(
  flag: "--api" | "--limit",
  values: readonly string[],
): PermissionScope[] {
  if (values.length === 1 && values[0] === "none") return [];
  const scopes = values.map((value): PermissionScope => {
    const [permission = "", ids, ...rest] = value.split("=");
    const projects = ids === undefined ? null : [...new Set(ids.split(","))];
    if (
      rest.length > 0 ||
      !/^[a-z][a-z0-9_]*(:[a-z_]+)?$/.test(permission) ||
      (projects !== null &&
        (projects.length > MAX_READ_PROJECTS ||
          projects.some((id) => !/^[1-9]\d{0,9}$/.test(id))))
    )
      throw new PluginCommandError(
        `${flag} takes a permission, or a permission and at most ${MAX_READ_PROJECTS} service ids: vulnerability_scans:read=7,9. Use "${flag} none" for none.`,
      );
    if (flag === "--limit" && projects === null)
      throw new PluginCommandError(
        `--limit ${permission} needs the service ids it is limited to: ${permission}=7,9. Leave it out to allow every service.`,
      );
    return {
      permission,
      project_ids: projects === null ? null : projects.map(Number),
    };
  });
  if (new Set(scopes.map((scope) => scope.permission)).size !== scopes.length)
    throw new PluginCommandError(`${flag} names a permission more than once.`);
  return scopes;
}

/** Where a permission to change reaches, from `--write` and `--write-project`. */
function writeScope(
  options: GrantOptions,
  permissions: readonly string[],
): Pick<GrantConfig, "write_areas" | "write_project_ids"> {
  const areas = [...new Set(options.write ?? [])];
  if (
    areas.some(
      (area) => !WRITE_AREAS.includes(area as (typeof WRITE_AREAS)[number]),
    )
  )
    throw new PluginCommandError(
      `Supported --write values: ${WRITE_AREAS.join(", ")}.`,
    );
  if (
    (options.write !== undefined || options.writeProject !== undefined) &&
    !permissions.includes("api_write")
  )
    throw new PluginCommandError(
      "--write and --write-project require an explicit --grant api_write.",
    );
  if (options.writeProject === undefined)
    return {
      write_areas: areas as GrantConfig["write_areas"],
      write_project_ids: null,
    };
  const projects = [...new Set(options.writeProject)];
  if (
    projects.length === 0 ||
    projects.length > MAX_WRITE_PROJECTS ||
    projects.some((id) => !/^[1-9]\d*$/.test(id))
  )
    throw new PluginCommandError(
      `--write-project takes 1 to ${MAX_WRITE_PROJECTS} service ids; omit it to allow every service.`,
    );
  return {
    write_areas: areas as GrantConfig["write_areas"],
    write_project_ids: projects.map(Number),
  };
}

/**
 * The grants the flags ask for, or nothing when no flag was given. A plugin
 * is only ever granted what the operator names; AI limits need the AI grant.
 */
export function requestedGrants(options: GrantOptions): GrantConfig | undefined {
  if (
    !options.grant &&
    options.aiDailyCalls === undefined &&
    options.aiMaxTokens === undefined &&
    options.write === undefined &&
    options.writeProject === undefined
  )
    return undefined;
  const permissions = [...new Set(options.grant ?? [])];
  if (
    permissions.some(
      (permission) =>
        !HOST_PERMISSIONS.includes(
          permission as GrantConfig["permissions"][number],
        ),
    )
  )
    throw new PluginCommandError(
      `Supported --grant values: ${HOST_PERMISSIONS.join(", ")}.`,
    );
  function limit(
    value: string | undefined,
    fallback: number,
    min: number,
    max: number,
    flag: string,
  ): number {
    if (value === undefined) return fallback;
    if (!/^\d+$/.test(value) || Number(value) < min || Number(value) > max)
      throw new PluginCommandError(
        `${flag} must be an integer between ${min} and ${max}.`,
      );
    return Number(value);
  }
  if (
    (options.aiDailyCalls !== undefined || options.aiMaxTokens !== undefined) &&
    !permissions.includes("ai_generate")
  )
    throw new PluginCommandError(
      "AI limits require an explicit --grant ai_generate.",
    );
  return {
    permissions: permissions as GrantConfig["permissions"],
    ai_daily_call_limit: limit(
      options.aiDailyCalls,
      100,
      0,
      10000,
      "--ai-daily-calls",
    ),
    ai_max_output_tokens: limit(
      options.aiMaxTokens,
      1024,
      1,
      4096,
      "--ai-max-tokens",
    ),
    ...writeScope(options, permissions),
    ...readScopes(options),
  };
}

/** What `--api` and `--limit` ask for. One that was not given is left out. */
function readScopes(
  options: GrantOptions,
): Pick<GrantConfig, "api_permissions" | "permission_projects"> {
  return {
    ...(options.api
      ? { api_permissions: permissionScopes("--api", options.api) }
      : {}),
    ...(options.limit
      ? { permission_projects: permissionScopes("--limit", options.limit) }
      : {}),
  };
}

/**
 * What to send when only `--api` or `--limit` was given: the rest stays as it
 * is. Without this, a change of what a plugin may read would take away what
 * else it was allowed. The revision read is sent back, so Temps refuses the
 * change if someone changed the grants in between, rather than this putting
 * back what they took away.
 */
export function readScopesOver(
  options: GrantOptions,
  current: PluginGrantsResponse,
): GrantConfig & { revision?: string } {
  return {
    ...(current.revision ? { revision: current.revision } : {}),
    permissions: current.permissions as GrantConfig["permissions"],
    ai_daily_call_limit: current.ai.daily_call_limit,
    ai_max_output_tokens: current.ai.max_output_tokens,
    write_areas: current.write_areas as GrantConfig["write_areas"],
    write_project_ids: current.write_project_ids ?? null,
    ...readScopes(options),
  };
}

/**
 * Whether a change could give a plugin more to read: it names a platform
 * permission, or it replaces the services host permissions are limited to
 * while some stay granted (a limit it leaves out is removed). Temps accepts
 * such a change only with the revision of the grants it was decided on, so
 * it cannot put back what another administrator took away.
 */
export const needsRevision = (
  config: Pick<
    GrantConfig,
    "permissions" | "api_permissions" | "permission_projects"
  >,
) =>
  (config.api_permissions?.length ?? 0) > 0 ||
  (config.permission_projects !== undefined && config.permissions.length > 0);

/** A replacement sent with the revision it replaces. */
export function withRevision<T extends object>(
  replacement: T,
  current: Pick<PluginGrantsResponse, "revision">,
): T & { revision?: string } {
  return current.revision
    ? { ...replacement, revision: current.revision }
    : replacement;
}

/** Whether only what a plugin may read, or where, was given. */
const onlyReadScopes = (options: GrantOptions) =>
  (options.api !== undefined || options.limit !== undefined) &&
  !options.clear &&
  requestedGrants({ ...options, api: undefined, limit: undefined }) ===
    undefined;

// Plugin APIs intentionally use local interfaces, outside the canonical core SDK.
interface PluginGrantsResponse {
  actor: { id: string; name: string; active: boolean };
  /** Absent from a Temps that predates it. */
  revision?: string;
  ai: {
    configured: boolean;
    daily_call_limit: number;
    max_output_tokens: number;
    max_prompt_bytes: number;
    reason?: string | null;
    setup_path: string;
  };
  permissions: string[];
  requested_permissions: string[];
  write_areas: string[];
  write_project_ids?: number[] | null;
  /** Absent from a Temps that predates them. */
  api_permissions?: Array<{
    permission: string;
    reason: string;
    kind: string;
    unavailable_reason?: string | null;
    granted: boolean;
    project_ids?: number[] | null;
  }>;
  permission_projects?: PermissionScope[];
  limitable_permissions?: string[];
  public_paths: string[];
  events: string[];
  outbound_network: { profile: string; detail: string; settings_path: string };
}


export function grantReplacement(options: GrantOptions) {
  if (options.clear) {
    if (
      options.grant ||
      options.aiDailyCalls ||
      options.aiMaxTokens ||
      options.write ||
      options.writeProject ||
      options.api ||
      options.limit
    )
      throw new PluginCommandError(
        "Use --clear by itself to revoke all host permissions.",
      );
    return {
      permissions: [],
      ai_daily_call_limit: 0,
      ai_max_output_tokens: 1024,
      write_areas: [],
      write_project_ids: null,
      api_permissions: [],
      permission_projects: [],
    };
  }
  const grants = requestedGrants(options);
  if (!grants)
    throw new PluginCommandError(
      "Specify --grant, --api, --limit or --clear. Grants replace the complete permission list.",
    );
  return grants;
}

export function registerPluginGrantCommands(plugin: Command) {
  const grants = plugin
    .command("grants")
    .description(
      "Inspect or replace a plugin's host API permissions and AI limits",
    );
  grants
    .command("get <name>")
    .description(
      "Show what a plugin asks for, what it is allowed, and what it can reach",
    )
    .action(async (name: string) => {
      pluginName(name);
      await requireAuth();
      await setupClient();
      try {
        const result = await client.get<
          { 200: PluginGrantsResponse },
          unknown,
          true
        >({
          url: `/x/plugins/${name}/grants`,
          throwOnError: true,
        });
        console.log(JSON.stringify(result.data, null, 2));
      } catch (error) {
        throw new PluginCommandError(getErrorMessage(error));
      }
    });
  grants
    .command("set <name>")
    .description(
      "Replace a plugin's grants; --api and --limit alone keep the rest, and --clear revokes everything immediately",
    )
    .option("--grant <permissions...>", "Complete list of permissions to grant")
    .option(
      "--api <permissions...>",
      "Complete list of platform permissions to read with, each for every service or for some: vulnerability_scans:read=7,9. Omitted: as they are",
    )
    .option(
      "--limit <permissions...>",
      "Complete list of host permissions limited to some services: deployments_read=7,9. Omitted: as they are",
    )
    .option("--ai-daily-calls <count>", "Daily AI call limit (0–10000)")
    .option(
      "--ai-max-tokens <count>",
      "Maximum AI output tokens per call (1–4096)",
    )
    .option(
      "--write <areas...>",
      "With api_write: what may change (projects, environments, deployments). Omitted: nothing",
    )
    .option(
      "--write-project <ids...>",
      "With api_write: the only services that may change. Omitted: every service",
    )
    .option("--clear", "Revoke everything the plugin was granted")
    .action(async (name: string, options: GrantOptions) => {
      pluginName(name);
      const partial = onlyReadScopes(options);
      // Refuses what is not valid before anything is sent.
      if (partial) readScopes(options);
      const replacement = partial ? undefined : grantReplacement(options);
      await requireAuth();
      await setupClient();
      try {
        let body: object | undefined = replacement;
        if (!replacement || needsRevision(replacement)) {
          const current = await client.get<
            { 200: PluginGrantsResponse },
            unknown,
            true
          >({ url: `/x/plugins/${name}/grants`, throwOnError: true });
          body = replacement
            ? withRevision(replacement, current.data)
            : readScopesOver(options, current.data);
        }
        const result = await client.put<
          { 200: PluginGrantsResponse },
          unknown,
          true
        >({
          url: `/x/plugins/${name}/grants`,
          headers: { "Content-Type": "application/json" },
          body,
          throwOnError: true,
        });
        console.log(JSON.stringify(result.data, null, 2));
      } catch (error) {
        throw new PluginCommandError(getErrorMessage(error));
      }
    });
}
