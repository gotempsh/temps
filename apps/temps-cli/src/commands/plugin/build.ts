// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import { chmod, lstat, mkdir, realpath } from "node:fs/promises";
import { join, sep } from "node:path";
import {
  TARGETS,
  hostPlatform,
  parseConfig,
  PluginProjectError,
  type PluginConfig,
} from "./model.js";

/** Run a program with its arguments as given: no shell reads them. */
export async function command(argv: string[], cwd: string) {
  const executable = argv[0];
  if (!executable) throw new PluginProjectError("Missing command executable.");
  let child: ReturnType<typeof Bun.spawn>;
  try {
    child = Bun.spawn(argv, {
      cwd,
      stdin: "inherit",
      stdout: "inherit",
      stderr: "inherit",
    });
  } catch {
    throw new PluginProjectError(
      `Could not start ${executable}. Install it and retry.`,
    );
  }
  const code = await child.exited;
  if (code !== 0)
    throw new PluginProjectError(`${executable} failed (${code}).`);
}

export async function loadConfig(cwd: string) {
  let value: unknown;
  try {
    value = await Bun.file(join(cwd, "package.json")).json();
  } catch {
    throw new PluginProjectError(
      `Could not read valid package.json in ${cwd}. Run plugin init in a new directory or correct the file.`,
    );
  }
  return parseConfig(value);
}

async function directory(path: string) {
  await mkdir(path, { recursive: true, mode: 0o700 });
  const stat = await lstat(path);
  if (!stat.isDirectory() || stat.isSymbolicLink())
    throw new PluginProjectError(`Refusing non-directory or symlink: ${path}`);
}

/**
 * Compile a TypeScript plugin into one executable per platform, under
 * `.temps-plugin/<version>/<platform>/plugin`: what `plugin dev <binary>`
 * starts. A plugin is deployed from its image, never from these.
 */
export async function buildPlugin(
  cwd: string,
  config: PluginConfig,
  run = command,
) {
  const root = await realpath(cwd);
  const source = await realpath(join(root, config.temps.entrypoint));
  if (!source.startsWith(root + sep))
    throw new PluginProjectError("Plugin source must stay inside the project.");
  const base = join(root, ".temps-plugin");
  await directory(base);
  const out = join(base, config.version);
  await directory(out);
  const binaries: string[] = [];
  for (const platform of config.temps.platforms ?? [hostPlatform()]) {
    const path = join(out, platform);
    await directory(path);
    const binary = join(path, "plugin");
    const stat = await lstat(binary).catch(() => null);
    if (stat && (!stat.isFile() || stat.isSymbolicLink()))
      throw new PluginProjectError(`Refusing unsafe output: ${binary}`);
    await run(
      [
        "bun",
        "build",
        source,
        "--compile",
        `--target=${TARGETS[platform].target}`,
        "--outfile",
        binary,
      ],
      root,
    );
    await chmod(binary, 0o755);
    binaries.push(binary);
  }
  return binaries;
}
