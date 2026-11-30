// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, test, expect } from "bun:test";
import { mkdtemp, rm, stat } from "node:fs/promises";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { Command } from "commander";
import { registerPluginCommands, PUBLISH_REMOVED } from "./index.js";
import { FIRST_SERVICE_SDK, pluginName, scaffold } from "./init.js";

const REPOSITORY = resolve(import.meta.dir, "../../../../..");
const NODE_SDK = join(REPOSITORY, "sdks/node/packages/plugin-sdk");
const RUST_SDK = join(REPOSITORY, "crates/temps-plugin-sdk");
const CLI = join(REPOSITORY, "apps/temps-cli");

/** The SDK a new project names: this repository's, once it runs as a service. */
const namedSdk = (version: string) =>
  Bun.semver.order(version, FIRST_SERVICE_SDK) < 0 ? FIRST_SERVICE_SDK : version;

async function init(...args: string[]) {
  const command = new Command();
  registerPluginCommands(command);
  await command.parseAsync(["plugin", "init", ...args], { from: "user" });
}

/** A new directory that is removed when `run` ends. */
async function inTemporaryDirectory(run: (directory: string) => Promise<void>) {
  const directory = await mkdtemp(join(tmpdir(), "temps-plugin-init-"));
  try {
    await run(directory);
  } finally {
    await rm(directory, { recursive: true, force: true });
  }
}

async function freePort(): Promise<number> {
  return new Promise((done, fail) => {
    const server = createServer();
    server.once("error", fail);
    server.listen(0, "127.0.0.1", () => {
      const address = server.address();
      server.close(() =>
        address && typeof address === "object"
          ? done(address.port)
          : fail(new Error("no port")),
      );
    });
  });
}

/** Whether anything is at `path`, file or directory. */
const exists = (path: string) =>
  stat(path).then(
    () => true,
    () => false,
  );

/**
 * Whether Docker leaves `path` out of an image built with this
 * `.dockerignore`: a line matches it, or a folder above it. A line without a
 * slash names the top of the project only, which is how Docker reads it.
 */
function leftOut(dockerignore: string, path: string): boolean {
  const patterns = dockerignore.split("\n").filter(Boolean);
  const parts = path.split("/");
  return parts.some((_, depth) => {
    const above = parts.slice(0, depth + 1).join("/");
    return patterns.some((pattern) => new Bun.Glob(pattern).match(above));
  });
}

/**
 * Runs the workflow's own tag check for a pushed tag, as the runner does,
 * and answers how it ended and the image tag it gave the later steps.
 */
async function checkTag(
  workflow: string,
  version: string,
  pushed: string,
  directory: string,
) {
  const steps = workflow.split("\n");
  const start = steps.indexOf("      - name: Check the tag names this version");
  const end = steps.findIndex(
    (line, at) => at > start && line.startsWith("      - "),
  );
  const run = steps.indexOf("        run: |", start);
  expect(start).toBeGreaterThan(0);
  expect(run).toBeLessThan(end);
  const script = steps
    .slice(run + 1, end)
    .map((line) => line.slice(10))
    // The version is given here: reading it is the project's own tooling.
    .map((line) =>
      line.startsWith('version="$(') ? 'version="$PROJECT_VERSION"' : line,
    )
    .join("\n");
  expect(script).toContain('version="$PROJECT_VERSION"');
  const output = join(directory, `output-${crypto.randomUUID()}`);
  await Bun.write(output, "");
  const child = Bun.spawn(["bash", "-e", "-c", script], {
    env: {
      PATH: process.env.PATH ?? "",
      PROJECT_VERSION: version,
      GITHUB_REF_NAME: pushed,
      GITHUB_OUTPUT: output,
    },
    stdout: "pipe",
    stderr: "pipe",
  });
  const said = await new Response(child.stdout).text();
  return {
    code: await child.exited,
    said,
    output: await Bun.file(output).text(),
  };
}

/** The steps of a workflow that run a third-party action. */
const actions = (workflow: string) =>
  workflow.split("\n").filter((line) => line.includes("uses:"));

function expectsThePublishWorkflow(workflow: string) {
  expect(workflow).toContain('tags: ["v*"]');
  expect(workflow).toContain("packages: write");
  // A tag of an action can be moved; a commit cannot.
  expect(actions(workflow).length).toBe(5);
  for (const step of actions(workflow))
    expect(step).toMatch(/uses: [a-z0-9-]+\/[a-z0-9-]+@[a-f0-9]{40}( |$)/);
  expect(workflow).toContain("platforms: linux/amd64,linux/arm64");
  // The line someone copies starts the CLI with Bun: the `temps` executable
  // installed from npm runs on Node and refuses plugin commands.
  expect(workflow).toContain(
    'echo "bunx --bun @temps-sdk/cli plugin add --image ${IMAGE}@${DIGEST}"',
  );
  expect(workflow).not.toContain('echo "temps plugin');
  // What a catalogue listing names: the image by digest and its commit.
  expect(workflow).toContain(
    'echo "\\"image\\": \\"${IMAGE}:${TAG}@${DIGEST}\\","',
  );
  // The image is tagged with what the check made of the Git tag, never with
  // the Git tag itself: a version's build metadata has a "+", which a
  // registry refuses.
  expect(workflow).toContain(
    "tags: ${{ steps.image.outputs.name }}:${{ steps.version.outputs.tag }}",
  );
  expect(workflow).toContain("TAG: ${{ steps.version.outputs.tag }}");
  expect(workflow).not.toContain("github.ref_name");
  expect(workflow).not.toContain("${IMAGE}:${GITHUB_REF_NAME}");
  expect(workflow).toContain('echo "\\"commit\\": \\"${GITHUB_SHA}\\""');
  expect(workflow).toContain("A new package on ghcr.io starts private");
  // Nothing GitHub expands is pasted into a script: it arrives as a variable.
  const scripts = workflow
    .split("\n")
    .filter((line) => /^\s+(echo|version=|if |run: echo)/.test(line));
  expect(scripts.length).toBeGreaterThan(8);
  for (const line of scripts) expect(line).not.toContain("${{");
}

describe("plugin init, TypeScript", () => {
  test("writes a project that runs as a service, with its image and its workflow", async () => {
    await inTemporaryDirectory(async (directory) => {
      const target = join(directory, "plugin");
      await init(target, "--name", "@example/route-checker");

      const pkg = await Bun.file(join(target, "package.json")).json();
      expect(pkg.name).toBe("@example/route-checker");
      expect(pkg.temps).toEqual({
        name: "route-checker",
        title: "Route checker",
        category: "Development",
        entrypoint: "src/index.ts",
      });
      // No executables are compiled for a release any more.
      expect(pkg.temps).not.toHaveProperty("platforms");
      // The SDK the project depends on is the one in this repository.
      const sdk = await Bun.file(join(NODE_SDK, "package.json")).json();
      expect(pkg.dependencies).toEqual({
        "@temps-sdk/plugin": namedSdk(sdk.version),
      });

      const dockerfile = await Bun.file(join(target, "Dockerfile")).text();
      expect(dockerfile).toContain("FROM oven/bun:");
      expect(dockerfile).toContain("USER bun");
      expect(dockerfile).toContain("/data");
      expect(dockerfile).toContain('CMD ["bun", "run", "src/index.ts"]');
      const ignored = await Bun.file(join(target, ".dockerignore")).text();
      // Docker copies what Git ignores: a registry token in .npmrc or a
      // secret in .env must not reach an image others can pull. `COPY . .`
      // takes every folder, so they are left out in every folder.
      for (const secret of [
        ".env",
        ".env.local",
        ".npmrc",
        "server.pem",
        "signing.key",
        "config/.env",
        "config/.env.local",
        "packages/helper/.npmrc",
        "packages/helper/certs/server.pem",
        "src/keys/signing.key",
        "node_modules/left-pad/index.js",
        "packages/helper/node_modules/left-pad/index.js",
        ".git/config",
        ".temps-plugin/state.json",
      ])
        expect({ secret, leftOut: leftOut(ignored, secret) }).toEqual({
          secret,
          leftOut: true,
        });
      // What the plugin is made of is still copied.
      for (const source of [
        "package.json",
        "bun.lock",
        "src/index.ts",
        "src/environment.ts",
        "packages/helper/package.json",
      ])
        expect({ source, leftOut: leftOut(ignored, source) }).toEqual({
          source,
          leftOut: false,
        });

      const workflow = await Bun.file(
        join(target, ".github/workflows/publish-image.yml"),
      ).text();
      expectsThePublishWorkflow(workflow);
      expect(workflow).toContain('version="$(jq -r .version package.json)"');
      expect(workflow).toContain("timeout-minutes: 45");

      const readme = await Bun.file(join(target, "README.md")).text();
      expect(readme).toStartWith("# Route checker\n");
      expect(readme).toContain("plugin dev --exec bun -- run src/index.ts");
      expect(readme).toContain("bunx --bun @temps-sdk/cli plugin add --build");
      expect(readme).toContain(
        "bunx --bun @temps-sdk/cli plugin add --image ghcr.io/",
      );
      // No command in it is one the npm-installed executable refuses.
      expect(readme).not.toMatch(/^temps plugin/m);
      expect(readme).toContain("registry/route-checker.json");
      expect(await Bun.file(join(target, ".gitignore")).text()).toContain(
        ".temps-plugin/",
      );
    });
  });

  test("the page escapes its title and the root keeps answering JSON", async () => {
    await inTemporaryDirectory(async (directory) => {
      const target = join(directory, "plugin");
      await init(target, "--name", "@example/hello");

      const source = await Bun.file(join(target, "src/index.ts")).text();
      expect(source).toContain(
        '.addNav(pkg.temps.title, "puzzle", "/ui/", { section: "platform", order: 50 })',
      );
      expect(source).toContain('.ui({ entry_js: "/ui/app.js"');
      expect(source).toContain("createEmbeddedUiHandler(assets)");
      expect(source).toContain("embeddedUiAssets: () => assets");
      expect(source).not.toContain("fetch('../')");
      // The script is a string in this source, which is a string in the CLI:
      // an escape is lost on the way, so the script has none.
      expect(source).toContain(
        "fetch(new URL('../', location.href).pathname.slice(0, -1))",
      );
      expect(source).toContain(
        'res.end(JSON.stringify({ message: "Hello from " + pkg.temps.title }))',
      );
      expect(source).toContain("if (import.meta.main) await runPlugin(plugin)");
      expect(source).toStartWith("// SPDX-FileCopyrightText:");

      const pageSource = await Bun.file(join(target, "src/page.ts")).text();
      expect(pageSource).toStartWith("// SPDX-FileCopyrightText:");
      const { page } = await import(join(target, "src/page.ts"));
      const html = page('<script>alert("x")</script>');
      expect(html).toContain(
        "&lt;script&gt;alert(&quot;x&quot;)&lt;/script&gt;",
      );
      expect(html).not.toContain('<script>alert("x")</script>');
      expect(html).toContain('<script src="./app.js" defer></script>');
    });
  });

  // The project is checked and started against the SDK source of this
  // repository, so an SDK change that breaks a new author's first run fails
  // here. It needs the SDK's own dependencies: `bun install` in sdks/node.
  test("typechecks and starts as a service against the SDK in this repository", async () => {
    await inTemporaryDirectory(async (directory) => {
      const target = join(directory, "plugin");
      await init(target, "--name", "@example/route-checker");
      const tsconfig = await Bun.file(join(target, "tsconfig.json")).json();
      tsconfig.compilerOptions.paths = {
        "@temps-sdk/plugin": [join(NODE_SDK, "src/index.ts")],
      };
      tsconfig.compilerOptions.typeRoots = [join(CLI, "node_modules/@types")];
      await Bun.write(join(target, "tsconfig.json"), JSON.stringify(tsconfig));

      const check = Bun.spawn(
        [join(CLI, "node_modules/.bin/tsc"), "--noEmit", "-p", target],
        { stdout: "pipe", stderr: "pipe" },
      );
      const problems = await new Response(check.stdout).text();
      expect({ code: await check.exited, problems }).toEqual({
        code: 0,
        problems: "",
      });

      // Started the way its container starts it: no arguments, the port and
      // the deployment's secret in the environment.
      const port = await freePort();
      const origin = `http://127.0.0.1:${port}`;
      const child = Bun.spawn(["bun", "run", "src/index.ts"], {
        cwd: target,
        env: {
          ...process.env,
          PORT: String(port),
          TEMPS_PLUGIN_SECRET: "fixture-secret",
          TEMPS_PLUGIN_DATA_DIR: join(directory, "data"),
        },
        stdout: "ignore",
        stderr: "pipe",
      });
      try {
        let status = 0;
        for (let attempt = 0; attempt < 100 && status === 0; attempt++) {
          status = await fetch(`${origin}/_temps/plugin/hello`).then(
            (response) => response.status,
            () => 0,
          );
          if (status === 0) await Bun.sleep(50);
        }
        // Without the secret Temps gave this deployment, nobody is told
        // what the plugin is.
        expect(status).toBe(401);
        const hello = await fetch(`${origin}/_temps/plugin/hello`, {
          headers: { "x-temps-auth-signature": "fixture-secret" },
        });
        expect(hello.status).toBe(200);
        const body = (await hello.json()) as {
          manifest: { name: string; version: string };
        };
        expect(body.manifest.name).toBe("route-checker");
        expect(body.manifest.version).toBe("0.1.0");

        // The plugin serves its page once Temps has connected to it.
        const platform = new WebSocket(`ws://127.0.0.1:${port}/_temps/channel`, {
          headers: { "x-temps-auth-signature": "fixture-secret" },
        } as unknown as string[]);
        await new Promise<void>((open, fail) => {
          platform.addEventListener("open", () => open());
          platform.addEventListener("error", () =>
            fail(new Error("the plugin refused the platform channel")),
          );
        });
        // The script the page loads, as a browser gets it: it has to parse,
        // and it asks the plugin's root, one level above the page.
        const script = () =>
          fetch(`${origin}/ui/app.js`, {
            headers: { "x-temps-auth-signature": "fixture-secret" },
          });
        let served = await script();
        for (let wait = 0; wait < 100 && served.status === 503; wait++) {
          await Bun.sleep(20);
          served = await script();
        }
        platform.close();
        expect(served.status).toBe(200);
        expect(served.headers.get("content-type")).toContain("javascript");
        const asked: string[] = [];
        const message = { textContent: "Checking API…" };
        new Function("fetch", "location", "document", await served.text())(
          (address: string) => {
            asked.push(address);
            return Promise.resolve({
              ok: true,
              json: () => Promise.resolve({ message: "Hello" }),
            });
          },
          { href: "https://console.example/api/x/route-checker/~ticket/ui/" },
          { querySelector: () => message },
        );
        expect(asked).toEqual(["/api/x/route-checker/~ticket"]);
        for (let wait = 0; wait < 50 && message.textContent !== "Hello"; wait++)
          await Bun.sleep(10);
        expect(message.textContent).toBe("Hello");
      } finally {
        child.kill();
        await child.exited;
      }
    });
  }, 60_000);
});

describe("plugin init --rust", () => {
  test("writes a crate on the SDK with catalogue metadata, its image and its workflow", async () => {
    await inTemporaryDirectory(async (directory) => {
      const target = join(directory, "plugin");
      await init(target, "--name", "route-checker", "--rust");

      const cargo = Bun.TOML.parse(
        await Bun.file(join(target, "Cargo.toml")).text(),
      ) as {
        package: Record<string, unknown> & {
          metadata: { temps: Record<string, unknown> };
        };
        dependencies: Record<string, unknown>;
        "dev-dependencies": Record<string, unknown>;
      };
      expect(cargo.package.name).toBe("route-checker");
      expect(cargo.package.version).toBe("0.1.0");
      // What the catalogue reads for a plugin that has no package.json.
      expect(cargo.package.description).toBeString();
      expect(cargo.package.authors).toEqual(["Your team"]);
      expect(cargo.package.metadata.temps).toEqual({
        name: "route-checker",
        title: "Route checker",
        permissions: [],
      });
      // One number names both SDKs: they are released together.
      const sdk = Bun.TOML.parse(
        await Bun.file(join(RUST_SDK, "Cargo.toml")).text(),
      ) as { package: { version: string } };
      const nodeSdk = await Bun.file(join(NODE_SDK, "package.json")).json();
      expect(sdk.package.version).toBe(nodeSdk.version);
      expect(cargo.dependencies["temps-plugin-sdk"]).toBe(
        namedSdk(sdk.package.version),
      );
      // What the source uses: a typed response, and JSON only in its tests.
      expect(cargo.dependencies.serde).toEqual({
        version: "1",
        features: ["derive"],
      });
      expect(cargo.dependencies).not.toHaveProperty("serde_json");
      expect(cargo["dev-dependencies"]).toHaveProperty("serde_json");

      const dockerfile = await Bun.file(join(target, "Dockerfile")).text();
      expect(dockerfile).toContain("FROM rust:1-bookworm AS build");
      expect(dockerfile).toContain(
        "COPY --from=build /src/target/release/route-checker /usr/local/bin/plugin",
      );
      expect(dockerfile).toContain("USER plugin");
      expect(dockerfile).toContain("/data");
      const ignored = await Bun.file(join(target, ".dockerignore")).text();
      expect(ignored.split("\n")).toContain("target");
      // The image copies `src`, so a secret kept beside the source is left
      // out there too.
      for (const secret of [
        ".env",
        "src/.env",
        "src/.env.local",
        "src/keys/signing.key",
        "src/certs/server.pem",
        ".npmrc",
        "target/release/route-checker",
      ])
        expect({ secret, leftOut: leftOut(ignored, secret) }).toEqual({
          secret,
          leftOut: true,
        });
      for (const source of ["Cargo.toml", "Cargo.lock", "src/main.rs"])
        expect({ source, leftOut: leftOut(ignored, source) }).toEqual({
          source,
          leftOut: false,
        });

      const workflow = await Bun.file(
        join(target, ".github/workflows/publish-image.yml"),
      ).text();
      expectsThePublishWorkflow(workflow);
      expect(workflow).toContain("cargo metadata --no-deps");
      // Compiling the arm64 image under emulation takes longer than a copy.
      expect(workflow).toContain("timeout-minutes: 120");

      const readme = await Bun.file(join(target, "README.md")).text();
      expect(readme).toContain("plugin dev target/debug/route-checker");
      expect(readme).toContain("Commit `Cargo.lock`");
      expect(await exists(join(target, "package.json"))).toBe(false);
    });
  });

  test("the source is the SDK's example, named after the project", async () => {
    const example = await Bun.file(
      join(RUST_SDK, "examples/service-plugin.rs"),
    ).text();
    const source = scaffold({
      language: "rust",
      packageName: "route-checker",
    })["src/main.rs"]!;
    expect(source).toContain('const NAME: &str = "route-checker";');
    expect(source).toContain('const TITLE: &str = "Route checker";');
    expect(source).not.toContain("my-plugin");
    expect(source).not.toContain("temps plugin init");
    expect(source).toContain("temps_plugin_sdk::main!(Plugin);");
    // The route answers a typed struct, and the manifest declares the page.
    expect(source).toContain("async fn hello() -> axum::Json<Greeting>");
    expect(source).not.toContain("serde_json::Value");
    expect(source).toContain(".ui(UiManifest {");
    // `UiRoute` is named by the path every SDK release has it under. The
    // prelude of the first release a project can name may not carry it, and
    // the project has to compile with the SDK version its Cargo.toml names.
    expect(source).toContain("use temps_plugin_sdk::manifest::UiRoute;");
    expect(source).toContain("routes: vec![UiRoute {");
    // Everything else is the file the workspace compiles against the SDK.
    const changed = source
      .split("\n")
      .filter((line) => !example.split("\n").includes(line));
    expect(changed).toEqual([
      'const NAME: &str = "route-checker";',
      'const TITLE: &str = "Route checker";',
    ]);
  });

  test("a name a crate cannot have is refused before anything is written", async () => {
    await inTemporaryDirectory(async (directory) => {
      const target = join(directory, "plugin");
      await expect(init(target, "--name", "2fa-helper", "--rust")).rejects.toThrow(
        "start the name with a letter",
      );
      expect(await exists(target)).toBe(false);
    });
  });

  test("a name Cargo keeps for its build directories is refused", async () => {
    await inTemporaryDirectory(async (directory) => {
      const target = join(directory, "plugin");
      for (const name of ["build", "deps", "examples", "incremental"]) {
        await expect(init(target, "--name", name, "--rust")).rejects.toThrow(
          `"${name}" cannot name a Rust project`,
        );
        expect(await exists(target)).toBe(false);
        // The same name is fine for a TypeScript project.
        expect(() =>
          scaffold({ language: "typescript", packageName: name }),
        ).not.toThrow();
      }
    });
  });
});

describe("plugin init", () => {
  test("names the plugin from a plain or a scoped name, and refuses others", () => {
    expect(pluginName("my-plugin")).toBe("my-plugin");
    expect(pluginName("@your-scope/my.plugin_two")).toBe("my-plugin-two");
    for (const name of ["My Plugin", "", "@scope", "-leading", "a".repeat(65)])
      expect(() => pluginName(name)).toThrow();
    expect(pluginName("a")).toBe("a");
    expect(pluginName("a".repeat(64))).toHaveLength(64);
  });

  // Temps refuses these when the deployed plugin says its name, which is
  // after the project was written, built and published.
  test("refuses a name Temps would not add the plugin under", async () => {
    for (const name of ["plugins", "route-"])
      expect(() => pluginName(name)).toThrow("inner dashes");
    // A scoped name is a fine package name whose last part is not.
    for (const name of ["@your-scope/plugins", "@scope/x_"])
      expect(() => pluginName(name)).toThrow("cannot be a plugin name");
    await inTemporaryDirectory(async (directory) => {
      const target = join(directory, "plugin");
      for (const language of [[], ["--rust"]]) {
        await expect(
          init(target, "--name", "plugins", ...language),
        ).rejects.toThrow('"plugins" is taken by Temps');
        expect(await exists(target)).toBe(false);
      }
    });
  });

  // A released SDK older than this only starts on a socket Temps passes it:
  // its image builds and publishes, then never answers.
  test("never names an SDK that cannot run as a service", () => {
    for (const language of ["typescript", "rust"] as const) {
      const named = (sdkVersion: string) => {
        const files = scaffold({ language, packageName: "probe", sdkVersion });
        return language === "rust"
          ? (
              Bun.TOML.parse(files["Cargo.toml"]!) as {
                dependencies: Record<string, unknown>;
              }
            ).dependencies["temps-plugin-sdk"]
          : JSON.parse(files["package.json"]!).dependencies[
              "@temps-sdk/plugin"
            ];
      };
      expect(named("0.1.0-beta.65")).toBe(FIRST_SERVICE_SDK);
      expect(named("0.1.0-beta.9")).toBe(FIRST_SERVICE_SDK);
      expect(named(FIRST_SERVICE_SDK)).toBe(FIRST_SERVICE_SDK);
      expect(named("0.1.0-beta.70")).toBe("0.1.0-beta.70");
      expect(named("0.1.0")).toBe("0.1.0");
    }
  });

  // A version with build metadata is a fine version and a Git tag, and no
  // registry takes its "+" in an image tag.
  test("the workflow tags the image with a name a registry accepts", async () => {
    await inTemporaryDirectory(async (directory) => {
      for (const language of ["typescript", "rust"] as const) {
        const workflow = scaffold({ language, packageName: "probe" })[
          ".github/workflows/publish-image.yml"
        ]!;
        const tagged = async (version: string, pushed = `v${version}`) =>
          checkTag(workflow, version, pushed, directory);

        expect(await tagged("1.2.3")).toEqual({
          code: 0,
          said: "",
          output: "tag=v1.2.3\n",
        });
        expect(await tagged("1.2.3-beta.4")).toMatchObject({
          code: 0,
          output: "tag=v1.2.3-beta.4\n",
        });
        expect(await tagged("1.2.3+build.7")).toMatchObject({
          code: 0,
          output: "tag=v1.2.3_build.7\n",
        });
        expect(await tagged("1.2.3-rc.1+exp.sha.5114f85")).toMatchObject({
          code: 0,
          output: "tag=v1.2.3-rc.1_exp.sha.5114f85\n",
        });

        // A tag that names another version publishes nothing.
        const other = await tagged("1.2.3", "v1.2.4");
        expect(other.code).toBe(1);
        expect(other.said).toContain(
          "Tag v1.2.4 does not name version 1.2.3",
        );
        expect(other.output).toBe("");
        // Neither does a version no registry tag can be made of.
        const long = await tagged(`1.0.0-${"a".repeat(130)}`);
        expect(long.code).toBe(1);
        expect(long.said).toContain("cannot tag an image");
        expect(long.output).toBe("");
        const odd = await tagged("1.0.0~1");
        expect(odd.code).toBe(1);
        expect(odd.said).toContain("Version 1.0.0~1 cannot tag an image");
      }
    });
  });

  // The `temps` executable installed from npm refuses plugin commands, so a
  // command the reference shows has to be one that runs.
  test("the SDK reference starts the commands it shows with Bun", async () => {
    const reference = await Bun.file(
      join(REPOSITORY, "docs/reference/external-plugin-sdk/page.mdx"),
    ).text();
    const shown = (command: string) => ({
      command,
      shown: reference.includes("`" + command + "`"),
    });
    for (const command of [
      "plugin init my-plugin --name my-plugin",
      "plugin init my-plugin --name my-plugin --rust",
      "plugin add --build",
      "plugin add --image <image>@sha256:<digest>",
    ]) {
      const started = `bunx --bun @temps-sdk/cli ${command}`;
      expect(shown(started)).toEqual({ command: started, shown: true });
    }
    for (const command of [
      "temps plugin init my-plugin --name my-plugin",
      "temps plugin init my-plugin --name my-plugin --rust",
    ])
      expect(shown(command)).toEqual({ command, shown: false });
  });

  test("never overwrites an existing directory", async () => {
    await inTemporaryDirectory(async (directory) => {
      const target = join(directory, "plugin");
      await init(target, "--name", "@example/hello");
      await expect(
        init(target, "--name", "@example/replacement"),
      ).rejects.toThrow();
      await expect(init(target, "--name", "other", "--rust")).rejects.toThrow();
      expect((await Bun.file(join(target, "package.json")).json()).name).toBe(
        "@example/hello",
      );
      expect(await exists(join(target, "Cargo.toml"))).toBe(false);
    });
  });
});

describe("plugin publish", () => {
  test("publishes nothing and says how a plugin is published now", async () => {
    const command = new Command();
    registerPluginCommands(command);
    const requests: string[] = [];
    const realFetch = globalThis.fetch;
    globalThis.fetch = (async (input: RequestInfo | URL) => {
      requests.push(String(input));
      return new Response(null, { status: 500 });
    }) as typeof fetch;
    try {
      for (const args of [[], ["-y"], ["--yes", "extra"]])
        await expect(
          command.parseAsync(["plugin", "publish", ...args], { from: "user" }),
        ).rejects.toThrow(PUBLISH_REMOVED);
    } finally {
      globalThis.fetch = realFetch;
    }
    expect(requests).toEqual([]);
    expect(PUBLISH_REMOVED).toContain("Push a version tag");
    expect(PUBLISH_REMOVED).toContain(
      "bunx --bun @temps-sdk/cli plugin add --image",
    );
    // What an older project needs, so its image carries no local file and
    // starts as a service.
    expect(PUBLISH_REMOVED).toContain(".dockerignore");
    expect(PUBLISH_REMOVED).toContain("@temps-sdk/plugin version");
    // It is no longer offered: only running it by name reaches the notice.
    const plugin = command.commands.find((c) => c.name() === "plugin")!;
    expect(plugin.helpInformation()).not.toMatch(/^\s+publish\b/m);
    expect(plugin.helpInformation()).toMatch(/^\s+init\b/m);
  });

  // The `temps` executable installed from npm runs on Node, where plugin
  // commands answer "run it with Bun". The removed command has to say that it
  // was removed there too, or its author is sent to install Bun for nothing.
  test("says so on Node as well, where other plugin commands ask for Bun", async () => {
    const onNode = () => {
      const command = new Command();
      registerPluginCommands(command, { bun: false });
      return command;
    };
    await expect(
      onNode().parseAsync(["plugin", "publish", "-y"], { from: "user" }),
    ).rejects.toThrow(PUBLISH_REMOVED);
    await expect(
      onNode().parseAsync(["plugin", "build"], { from: "user" }),
    ).rejects.toThrow("Plugin commands require Bun");
  });
});
