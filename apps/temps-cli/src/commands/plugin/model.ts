// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { existsSync } from "node:fs";

/** The machines `plugin build` compiles a TypeScript plugin's executable for. */
export const TARGETS = {
  "linux-amd64-gnu": {
    target: "bun-linux-x64-baseline",
    os: "linux",
    cpu: "x64",
    libc: "glibc",
  },
  "linux-arm64-gnu": {
    target: "bun-linux-arm64",
    os: "linux",
    cpu: "arm64",
    libc: "glibc",
  },
  "linux-amd64-musl": {
    target: "bun-linux-x64-musl-baseline",
    os: "linux",
    cpu: "x64",
    libc: "musl",
  },
  "linux-arm64-musl": {
    target: "bun-linux-arm64-musl",
    os: "linux",
    cpu: "arm64",
    libc: "musl",
  },
  "darwin-amd64": { target: "bun-darwin-x64", os: "darwin", cpu: "x64" },
  "darwin-arm64": { target: "bun-darwin-arm64", os: "darwin", cpu: "arm64" },
} as const;
export type Platform = keyof typeof TARGETS;

/** A failure of `plugin init` or `plugin build`, worded for the person running it. */
export class PluginProjectError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "PluginProjectError";
  }
}

/**
 * A name Temps adds a plugin under: lowercase letters, digits and inner
 * dashes, 64 characters at most, and not `plugins`, which is Temps' own API
 * for managing plugins. The same rules as the server's
 * (`crates/temps-external-plugins/src/naming.rs`), so a project is never
 * created under a name its plugin is refused with after it is deployed.
 */
export const validPluginName = (value: unknown): value is string =>
  typeof value === "string" &&
  /^[a-z0-9](?:[a-z0-9-]{0,62}[a-z0-9])?$/.test(value) &&
  value !== "plugins";

/** A scoped npm package name, such as `@your-scope/my-plugin`. */
export const validScopedName = (value: unknown): value is string =>
  typeof value === "string" &&
  /^@[a-z0-9][a-z0-9._-]*\/[a-z0-9][a-z0-9._-]*$/.test(value) &&
  value.length <= 190;

/** What `plugin build` reads from a TypeScript plugin's `package.json`. */
export type PluginConfig = {
  version: string;
  temps: {
    name: string;
    entrypoint: string;
    /** The machines to compile for; without it, the one `plugin build` runs on. */
    platforms?: Platform[];
  };
};

function record(value: unknown): value is Record<string, unknown> {
  return !!value && typeof value === "object" && !Array.isArray(value);
}

export function parseConfig(value: unknown): PluginConfig {
  if (!record(value) || !record(value.temps))
    throw new PluginProjectError(
      "package.json needs a temps manifest. Run temps plugin init in a new directory.",
    );
  const temps = value.temps;
  if (
    typeof value.version !== "string" ||
    value.version.length > 100 ||
    // A version, its prerelease and its build metadata (1.2.0-rc.1+build.7):
    // what the publish workflow takes, and only characters a path can hold.
    !/^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$/.test(
      value.version,
    )
  )
    throw new PluginProjectError(
      "package.json version must be an exact version such as 1.2.0.",
    );
  if (!validPluginName(temps.name))
    throw new PluginProjectError(
      'temps.name in package.json must be lowercase letters, digits and inner dashes, and not "plugins".',
    );
  if (
    typeof temps.entrypoint !== "string" ||
    !/^src\/[a-zA-Z0-9_./-]+\.tsx?$/.test(temps.entrypoint) ||
    temps.entrypoint.split("/").includes("..")
  )
    throw new PluginProjectError(
      "temps.entrypoint must be a TypeScript file within src/.",
    );
  if (
    temps.platforms !== undefined &&
    (!Array.isArray(temps.platforms) ||
      !temps.platforms.length ||
      new Set(temps.platforms).size !== temps.platforms.length ||
      temps.platforms.some(
        (platform) =>
          typeof platform !== "string" || !Object.hasOwn(TARGETS, platform),
      ))
  )
    throw new PluginProjectError(
      `temps.platforms must list unique platforms from: ${Object.keys(TARGETS).join(", ")}.`,
    );
  return value as unknown as PluginConfig;
}

/**
 * Whether this Linux machine runs musl executables and not glibc ones, as
 * Alpine does: its musl loader is there and the glibc one is not. A machine
 * with both is a glibc machine with musl installed beside it, unless it is
 * Alpine: there the second loader is the compatibility one (`gcompat`), a
 * file of its own under glibc's name, and the machine still runs musl.
 */
export function hostIsMusl(
  cpu: string = process.arch,
  exists: (path: string) => boolean = existsSync,
): boolean {
  const [musl, glibc] =
    cpu === "x64"
      ? ["/lib/ld-musl-x86_64.so.1", "/lib64/ld-linux-x86-64.so.2"]
      : ["/lib/ld-musl-aarch64.so.1", "/lib/ld-linux-aarch64.so.1"];
  return exists(musl) && (!exists(glibc) || exists("/etc/alpine-release"));
}

/** The platform of the machine the CLI runs on, for an executable `plugin dev` can start. */
export function hostPlatform(
  os: string = process.platform,
  cpu: string = process.arch,
  musl: boolean = os === "linux" && hostIsMusl(cpu),
): Platform {
  const arch = cpu === "x64" ? "amd64" : cpu;
  const platform =
    os === "linux" ? `linux-${arch}-${musl ? "musl" : "gnu"}` : `${os}-${arch}`;
  if (!Object.hasOwn(TARGETS, platform))
    throw new PluginProjectError(
      `plugin build has no target for ${os} on ${cpu}. Set temps.platforms in package.json to one of: ${Object.keys(TARGETS).join(", ")}.`,
    );
  return platform as Platform;
}
