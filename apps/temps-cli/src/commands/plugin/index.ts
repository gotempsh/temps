// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import type { Command } from "commander";
import { spawn } from "node:child_process";
import { registerPluginDevCommands } from "./dev/index.js";
import { TARGETS, PluginProjectError, type Platform } from "./model.js";
import { buildPlugin, loadConfig } from "./build.js";
import { registerPluginInitCommand } from "./init.js";
import { registerPluginGrantCommands } from "./grants.js";
import { registerPluginServiceCommands } from "./services.js";
import { registerPluginUpdateCommands } from "./updates.js";
import { registerPluginControlCommands } from "./controls.js";
import { registerPluginImageCommands } from "./image.js";

export function registerPluginCommands(
  program: Command,
  // Whether the CLI runs on Bun. The `temps` executable installed from npm
  // runs on Node, where plugin commands are refused or started again on Bun.
  runtime: { bun: boolean } = { bun: typeof Bun !== "undefined" },
) {
  const plugin = program
    .command("plugin")
    .description(
      "Add a plugin from its image, approve its updates and manage its permissions; create a plugin project",
    );
  // First: deploying an image is the way to add a plugin.
  registerPluginImageCommands(plugin);
  registerPluginGrantCommands(plugin);
  registerPluginServiceCommands(plugin);
  registerPluginUpdateCommands(plugin);
  registerPluginControlCommands(plugin);
  registerPluginDevCommands(plugin);
  plugin.hook("preAction", async (_command, action) => {
    let current: Command | null = action;
    let localDev = false;
    while (current && current !== plugin) {
      if (current.name() === "dev") localDev = true;
      current = current.parent;
    }
    // The removed command only says what replaced it, which needs no Bun:
    // on Node it would otherwise answer "install Bun" and never say so.
    if (action.name() === "publish" && action.parent === plugin) return;
    if (!runtime.bun && localDev) {
      const child = spawn("bun", [process.argv[1]!, ...process.argv.slice(2)], {
        stdio: "inherit",
      });
      const interrupt = () => {
        child.kill("SIGINT");
      };
      const terminate = () => {
        child.kill("SIGTERM");
      };
      process.on("SIGINT", interrupt);
      process.on("SIGTERM", terminate);
      let code: number;
      try {
        code = await new Promise<number>((resolve, reject) => {
          child.once("error", () =>
            reject(
              new PluginProjectError(
                "Plugin dev requires Bun. Install Bun, then run bunx --bun @temps-sdk/cli plugin dev <binary>.",
              ),
            ),
          );
          child.once("exit", (code) => resolve(code ?? 1));
        });
      } finally {
        process.removeListener("SIGINT", interrupt);
        process.removeListener("SIGTERM", terminate);
      }
      process.exit(code);
    }
    if (!runtime.bun)
      throw new PluginProjectError(
        "Plugin commands require Bun. Run bunx --bun @temps-sdk/cli plugin <command>.",
      );
  });
  registerPluginInitCommand(plugin);
  plugin
    .command("build")
    .description(
      "Compile a TypeScript plugin into an executable for plugin dev; --all compiles every supported platform",
    )
    .option("--all", "Build all supported targets")
    .action(async (options: { all?: boolean }) => {
      const config = await loadConfig(process.cwd());
      if (options.all)
        config.temps.platforms = Object.keys(TARGETS) as Platform[];
      for (const binary of await buildPlugin(process.cwd(), config))
        console.log(binary);
    });
  // Kept so that running the removed command says what replaced it.
  plugin
    .command("publish", { hidden: true })
    .description("Removed: a plugin is published as an image")
    // Help is printed before any action runs, so it says the same.
    .addHelpText("after", `\n${PUBLISH_REMOVED}`)
    .allowUnknownOption()
    .allowExcessArguments()
    .action(() => {
      throw new PluginProjectError(PUBLISH_REMOVED);
    });
}

/** What `temps plugin publish` says now that nothing is published from the CLI. */
export const PUBLISH_REMOVED =
  "temps plugin publish was removed: a plugin is no longer published as npm packages. Push a version tag, v followed by the project's version (for version 0.1.0: git tag v0.1.0 && git push origin v0.1.0); the Publish image workflow that temps plugin init writes builds the plugin's image and prints the line to share, which adds it: bunx --bun @temps-sdk/cli plugin add --image <image>. A project made before that workflow existed needs it first: copy .github/workflows/publish-image.yml, the Dockerfile and .dockerignore from a new temps plugin init project (without .dockerignore the image would carry local files such as .env), depend on the @temps-sdk/plugin version that project names (older ones cannot run as a service), and commit that before pushing the tag.";
