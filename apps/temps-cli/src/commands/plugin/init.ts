// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * `temps plugin init`: a new plugin project, in TypeScript or Rust, that runs
 * as a Temps service and publishes its image when a version tag is pushed.
 */
import type { Command } from "commander";
import { mkdir, rm } from "node:fs/promises";
import { dirname, join, resolve } from "node:path";
// The SDK version both scaffolds depend on is the one this CLI was built
// with: the SDKs and the CLI are released from the same commit.
import sdk from "../../../../../sdks/node/packages/plugin-sdk/package.json";
// The Rust scaffold's source is an example of the Rust SDK, so the workspace
// compiles it against the SDK on every change.
import rustMain from "../../../../../crates/temps-plugin-sdk/examples/service-plugin.rs" with { type: "text" };
import {
  PluginProjectError,
  validPluginName,
  validScopedName,
} from "./model.js";

export type ScaffoldLanguage = "typescript" | "rust";

/**
 * The first SDK release that runs a plugin as a service. An older one only
 * starts when Temps passes it a socket, so its image is built and published
 * and then never answers: a project never names an SDK older than this.
 */
export const FIRST_SERVICE_SDK = "0.1.0-beta.66";

/**
 * How the commands a project prints are written. The `temps` executable
 * installed from npm runs on Node and refuses plugin commands, so the line
 * someone copies has to start the CLI with Bun.
 */
const CLI = "bunx --bun @temps-sdk/cli";

/** Names Cargo refuses for a binary: its own build directories. */
const CARGO_RESERVED = ["build", "deps", "examples", "incremental"];

export interface ScaffoldOptions {
  language: ScaffoldLanguage;
  /** The package name: the plugin's name, or a scoped npm name ending in it. */
  packageName: string;
  /** The SDK version the project depends on, when it can run as a service. */
  sdkVersion?: string;
}

/** The plugin's name from `--name`: `@your-scope/my.plugin` names `my-plugin`. */
export function pluginName(packageName: string): string {
  if (!validScopedName(packageName) && !validPluginName(packageName))
    throw new PluginProjectError(
      'Name the plugin with --name: lowercase letters, digits and inner dashes (my-plugin), or a scoped npm name (@your-scope/my-plugin). "plugins" is taken by Temps.',
    );
  const name = packageName
    .slice(packageName.indexOf("/") + 1)
    .replace(/[._]+/g, "-");
  if (!validPluginName(name))
    throw new PluginProjectError(
      `"${name}" cannot be a plugin name: use lowercase letters, digits and inner dashes, 64 characters at most. "plugins" is taken by Temps.`,
    );
  // Temps adds a plugin under such a name and the catalogue does not list
  // it, which an author finds out after publishing. A new project has no
  // name to keep, so it starts with one both accept.
  if (name.includes("--"))
    throw new PluginProjectError(
      `"${name}" has two dashes in a row, and the plugin catalogue lists names with single dashes only. Name it ${name.replace(/-+/g, "-")}.`,
    );
  return name;
}

/** `route-checker` reads as `Route checker` in the sidebar. */
function titleOf(name: string): string {
  const words = name.replace(/-+/g, " ").trim();
  return words.charAt(0).toUpperCase() + words.slice(1);
}

const lines = (...content: string[]) => content.join("\n") + "\n";

/**
 * The workflow that publishes the plugin's image for a version tag and prints
 * what to share. `version` is the shell command that prints the project's
 * version, which the tag has to name; `compiled` gives a project whose image
 * build compiles it the time that takes.
 */
function publishWorkflow(version: string, compiled = false): string {
  return lines(
    "# Publishes the image Temps runs this plugin as, when a version tag is pushed.",
    "# The run's summary prints the line that adds the plugin to a Temps instance.",
    "name: Publish image",
    "on:",
    "  push:",
    '    tags: ["v*"]',
    "permissions:",
    "  contents: read",
    "jobs:",
    "  publish:",
    "    runs-on: ubuntu-24.04",
    ...(compiled
      ? [
          "    # The arm64 image is compiled under emulation, which is the slow part.",
          "    # To publish for amd64 only, remove linux/arm64 from `platforms` below.",
          "    timeout-minutes: 120",
        ]
      : ["    timeout-minutes: 45"]),
    "    permissions:",
    "      contents: read",
    "      packages: write",
    "    steps:",
    "      - uses: actions/checkout@11d5960a326750d5838078e36cf38b85af677262",
    "        with:",
    "          persist-credentials: false",
    "      - name: Check the tag names this version",
    "        id: version",
    "        run: |",
    `          version="$(${version})"`,
    '          if [ "v$version" != "$GITHUB_REF_NAME" ]; then',
    '            echo "::error::Tag $GITHUB_REF_NAME does not name version $version. Push the tag v$version, or change the version first."',
    "            exit 1",
    "          fi",
    '          # A registry tag has no "+": the build metadata of a version',
    '          # (1.2.0+build.7) is written after "_" in the image\'s tag.',
    '          tag="${GITHUB_REF_NAME//+/_}"',
    '          if ! [[ "$tag" =~ ^[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}$ ]]; then',
    '            echo "::error::Version $version cannot tag an image: a registry tag has letters, digits, dots, dashes and underscores, 128 characters at most. Change the version first."',
    "            exit 1",
    "          fi",
    '          echo "tag=$tag" >> "$GITHUB_OUTPUT"',
    "      - uses: docker/setup-qemu-action@99012661954931238ded8c8b007157a8430204e1 # v4.4.0",
    "        with:",
    "          platforms: arm64",
    "      - uses: docker/setup-buildx-action@f87e5991a6d7451dcb8d9637bfbc97413f497069 # v4.4.1",
    "      - uses: docker/login-action@8aa5831fb8d48d8f76594c7ddde61ae58019f550 # v4.8.0",
    "        with:",
    "          registry: ghcr.io",
    "          username: ${{ github.actor }}",
    "          password: ${{ secrets.GITHUB_TOKEN }}",
    "      - name: Name the image",
    "        id: image",
    '        run: echo "name=ghcr.io/${GITHUB_REPOSITORY,,}" >> "$GITHUB_OUTPUT"',
    "      - uses: docker/build-push-action@c3c9e263c25d99ce0380d002d59b67737d91b0dc # v7.4.0",
    "        id: build",
    "        with:",
    "          context: .",
    "          platforms: linux/amd64,linux/arm64",
    "          push: true",
    "          tags: ${{ steps.image.outputs.name }}:${{ steps.version.outputs.tag }}",
    "      - name: Print how to add and list the plugin",
    "        env:",
    "          IMAGE: ${{ steps.image.outputs.name }}",
    "          TAG: ${{ steps.version.outputs.tag }}",
    "          DIGEST: ${{ steps.build.outputs.digest }}",
    "        run: |",
    "          {",
    '            echo "Add this plugin to a Temps instance:"',
    "            echo",
    "            echo '```'",
    `            echo "${CLI} plugin add --image \${IMAGE}@\${DIGEST}"`,
    "            echo '```'",
    "            echo",
    '            echo "A listing in the plugin catalogue names:"',
    "            echo",
    "            echo '```'",
    '            echo "\\"image\\": \\"${IMAGE}:${TAG}@${DIGEST}\\","',
    '            echo "\\"commit\\": \\"${GITHUB_SHA}\\""',
    "            echo '```'",
    "            echo",
    "            echo \"A new package on ghcr.io starts private. Make it public once, in the package's settings under Change visibility, so others can pull it.\"",
    '          } >> "$GITHUB_STEP_SUMMARY"',
  );
}

function readme(name: string, title: string, language: ScaffoldLanguage) {
  const local =
    language === "typescript"
      ? lines(
          "```sh",
          "bun install",
          "bunx --bun @temps-sdk/cli plugin dev --exec bun -- run src/index.ts",
          "```",
        )
      : lines(
          "```sh",
          "cargo build",
          `bunx --bun @temps-sdk/cli plugin dev target/debug/${name}`,
          "```",
        );
  const manifest = language === "typescript" ? "package.json" : "Cargo.toml";
  const lockfile = language === "typescript" ? "bun.lock" : "Cargo.lock";
  return (
    lines(
      `# ${title}`,
      "",
      "A [Temps](https://temps.sh) plugin. It runs as a Temps service, from the",
      "image built by the `Dockerfile` here.",
      "",
      "## 1. Write it",
      "",
      "Run it on your machine, with a simulated Temps and a preview of its page:",
      "",
    ) +
    local +
    lines(
      "",
      "Try it on a Temps instance. This builds the `Dockerfile`, deploys the image",
      "as a service and adds it as a plugin:",
      "",
      "```sh",
      `${CLI} plugin add --build`,
      "```",
      "",
      "A new plugin has no permissions. An administrator grants what it asks for,",
      "and approves each new build before it runs as the plugin.",
      "",
      "## 2. Publish it",
      "",
      `Commit \`${lockfile}\`, set \`repository\` in \`${manifest}\`, then push a tag that`,
      "names the version:",
      "",
      "```sh",
      "git tag v0.1.0 && git push origin v0.1.0",
      "```",
      "",
      "The **Publish image** workflow builds the image, pushes it to `ghcr.io`",
      "under this repository's name and prints what to share in its summary. A new",
      "package on `ghcr.io` starts private: make it public once, in the package's",
      "settings.",
      "",
      "## 3. Share it",
      "",
      "Anyone can add the plugin with the printed line:",
      "",
      "```sh",
      `${CLI} plugin add --image ghcr.io/<owner>/<repository>@sha256:<digest>`,
      "```",
      "",
      "To list it in the catalogue under Settings > Plugins, open a pull request to",
      "[gotempsh/plugins](https://github.com/gotempsh/plugins/blob/main/registry/README.md)",
      `adding \`registry/${name}.json\` with the \`image\` and \`commit\` the summary`,
      "prints. A new version is another pull request there.",
    )
  );
}

/**
 * Left out of every image. Docker reads the folder, not Git, so a file Git
 * ignores is still copied unless it is named here: `.npmrc` and `.env` are
 * where registry tokens and secrets are kept. A pattern without a slash only
 * matches at the top of the project, so each of these names every folder:
 * `config/.env.local` is left out as well as `.env.local`.
 */
const DOCKERIGNORE_COMMON = [
  ".git",
  ".github",
  ".temps-plugin",
  "**/.env",
  "**/.env.*",
  "**/.npmrc",
  "**/*.pem",
  "**/*.key",
];

function typescriptFiles(
  packageName: string,
  name: string,
  title: string,
  sdkVersion: string,
): Record<string, string> {
  return {
    "package.json":
      JSON.stringify(
        {
          name: packageName,
          version: "0.1.0",
          private: true,
          type: "module",
          description: "Describe what your plugin does",
          author: "Your team",
          repository: "https://github.com/your-org/your-plugin",
          scripts: { start: "bun run src/index.ts", check: "tsc --noEmit" },
          dependencies: { "@temps-sdk/plugin": sdkVersion },
          devDependencies: { "@types/bun": "1.3.3", typescript: "5.9.3" },
          temps: {
            name,
            title,
            category: "Development",
            entrypoint: "src/index.ts",
          },
        },
        null,
        2,
      ) + "\n",
    "tsconfig.json":
      JSON.stringify(
        {
          compilerOptions: {
            target: "ESNext",
            module: "ESNext",
            moduleResolution: "bundler",
            strict: true,
            noEmit: true,
            resolveJsonModule: true,
            types: ["bun"],
            skipLibCheck: true,
          },
          include: ["src/**/*.ts"],
        },
        null,
        2,
      ) + "\n",
    ".gitignore": lines("node_modules/", ".temps-plugin/", ".env", ".env.*"),
    ".dockerignore": lines("**/node_modules", ...DOCKERIGNORE_COMMON),
    Dockerfile: lines(
      "# The image Temps runs this plugin as. `temps plugin add --build` builds it",
      "# from this directory; the publish workflow builds it for a release.",
      "FROM oven/bun:1.4.2",
      "WORKDIR /app",
      "# `bun install` writes bun.lock. Commit it: with it, every build installs the",
      "# same dependencies.",
      "COPY package.json bun.lock* ./",
      "RUN if [ -f bun.lock ]; then bun install --frozen-lockfile --production --ignore-scripts; \\",
      "    else bun install --production --ignore-scripts; fi",
      "COPY . .",
      "# The plugin keeps its files in /data. Mount the service's volume there to",
      "# keep them across deployments.",
      "RUN mkdir -p /data && chown bun:bun /data",
      "USER bun",
      "EXPOSE 8080",
      'CMD ["bun", "run", "src/index.ts"]',
    ),
    ".github/workflows/publish-image.yml": publishWorkflow(
      "jq -r .version package.json",
    ),
    "README.md": readme(name, title, "typescript"),
    "src/index.ts": TYPESCRIPT_INDEX,
    "src/page.ts": TYPESCRIPT_PAGE,
  };
}

/** The SDK example as a project's `src/main.rs`, named after the project. */
function rustSource(name: string, title: string): string {
  const named = rustMain
    .replace(
      /\/\/!\n\/\/! `temps plugin init --rust` writes this file[\s\S]*?\n\nuse /,
      "\nuse ",
    )
    .replace('const NAME: &str = "my-plugin";', `const NAME: &str = "${name}";`)
    .replace('const TITLE: &str = "My plugin";', `const TITLE: &str = "${title}";`);
  if (
    named.includes("temps plugin init") ||
    !named.includes(`const NAME: &str = "${name}";`) ||
    !named.includes(`const TITLE: &str = "${title}";`)
  )
    throw new PluginProjectError(
      "This CLI build cannot write the Rust project: its source no longer has the name and title it replaces. Update the CLI.",
    );
  return named;
}

function rustFiles(
  name: string,
  title: string,
  sdkVersion: string,
): Record<string, string> {
  if (!/^[a-z]/.test(name))
    throw new PluginProjectError(
      `"${name}" cannot name a Rust crate: start the name with a letter.`,
    );
  if (CARGO_RESERVED.includes(name))
    throw new PluginProjectError(
      `"${name}" cannot name a Rust project: Cargo keeps ${CARGO_RESERVED.join(", ")} for its build directories. Choose another name.`,
    );
  return {
    "Cargo.toml": lines(
      "[package]",
      `name = "${name}"`,
      'version = "0.1.0"',
      'edition = "2021"',
      'description = "Describe what your plugin does"',
      'authors = ["Your team"]',
      'repository = "https://github.com/your-org/your-plugin"',
      "publish = false",
      "",
      "# What the Temps plugin catalogue shows for this plugin. `name` is the name the",
      "# plugin declares in its manifest (NAME in src/main.rs). List the host",
      "# permissions the plugin asks for; an empty list says it asks for none.",
      "[package.metadata.temps]",
      `name = "${name}"`,
      `title = "${title}"`,
      "permissions = []",
      "",
      "[dependencies]",
      "# The SDK release this project was written for, and no other: a bare version",
      "# would let Cargo pick a later release on the first build. Raise it to update.",
      `temps-plugin-sdk = "=${sdkVersion}"`,
      'serde = { version = "1", features = ["derive"] }',
      "",
      "[dev-dependencies]",
      'serde_json = "1"',
      'tokio = { version = "1", features = ["macros", "rt"] }',
    ),
    ".gitignore": lines("target/", ".env", ".env.*"),
    ".dockerignore": lines("target", ...DOCKERIGNORE_COMMON),
    Dockerfile: lines(
      "# The image Temps runs this plugin as. `temps plugin add --build` builds it",
      "# from this directory; the publish workflow builds it for a release.",
      "FROM rust:1-bookworm AS build",
      "WORKDIR /src",
      "# `cargo build` writes Cargo.lock. Commit it: with it, every build compiles",
      "# the same dependencies, and fails when it no longer matches Cargo.toml.",
      "COPY Cargo.toml Cargo.lock* ./",
      "COPY src src",
      "RUN if [ -f Cargo.lock ]; then cargo build --release --locked; \\",
      "    else cargo build --release; fi",
      "",
      "FROM debian:bookworm-slim",
      "# The plugin keeps its files in /data. Mount the service's volume there to",
      "# keep them across deployments.",
      "RUN useradd --system --uid 10001 --no-create-home plugin \\",
      "    && mkdir -p /data && chown plugin /data",
      `COPY --from=build /src/target/release/${name} /usr/local/bin/plugin`,
      "USER plugin",
      "EXPOSE 8080",
      'CMD ["plugin"]',
    ),
    ".github/workflows/publish-image.yml": publishWorkflow(
      "cargo metadata --no-deps --format-version 1 | jq -r '.packages[0].version'",
      true,
    ),
    "README.md": readme(name, title, "rust"),
    "src/main.rs": rustSource(name, title),
  };
}

/** Every file of a new plugin project, by its path in the project. */
export function scaffold(options: ScaffoldOptions): Record<string, string> {
  const name = pluginName(options.packageName);
  const title = titleOf(name);
  const built = options.sdkVersion ?? sdk.version;
  const sdkVersion =
    Bun.semver.order(built, FIRST_SERVICE_SDK) < 0 ? FIRST_SERVICE_SDK : built;
  return options.language === "rust"
    ? rustFiles(name, title, sdkVersion)
    : typescriptFiles(options.packageName, name, title, sdkVersion);
}

/** What to run next in a new project, for the closing message. */
function nextSteps(language: ScaffoldLanguage, name: string): string {
  return language === "rust"
    ? `cargo build, then ${CLI} plugin dev target/debug/${name} to run it here`
    : `bun install, then ${CLI} plugin dev --exec bun -- run src/index.ts to run it here`;
}

export function registerPluginInitCommand(plugin: Command) {
  plugin
    .command("init")
    .description(
      "Create a plugin project (TypeScript, or Rust with --rust) with its Dockerfile and the workflow that publishes its image",
    )
    .argument("<directory>", "New plugin directory")
    .requiredOption(
      "--name <name>",
      "Plugin name, e.g. my-plugin; a scoped npm name such as @your-scope/my-plugin also names the TypeScript package",
    )
    .option("--rust", "Write a Rust project instead of a TypeScript one")
    .action(async (dir: string, options: { name: string; rust?: boolean }) => {
      const language: ScaffoldLanguage = options.rust ? "rust" : "typescript";
      const files = scaffold({ language, packageName: options.name });
      const path = resolve(dir);
      await mkdir(path); // Never overwrite an existing project.
      try {
        for (const [file, content] of Object.entries(files)) {
          await mkdir(dirname(join(path, file)), { recursive: true });
          await Bun.write(join(path, file), content);
        }
      } catch (error) {
        // The directory is this run's own. Half a project would make the
        // same command fail as "already exists" once the cause is fixed.
        await rm(path, { recursive: true, force: true });
        throw error;
      }
      console.log(
        `Created ${path}. In that directory: ${nextSteps(language, pluginName(options.name))}; ${CLI} plugin add --build to try it on a Temps instance. README.md says how to publish it.`,
      );
    });
}

const TYPESCRIPT_INDEX = `// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { runPlugin, createManifest, createEmbeddedUiHandler } from "@temps-sdk/plugin";
import type { EmbeddedAssets, RequestHandler, TempsPlugin } from "@temps-sdk/plugin";
import pkg from "../package.json";
import { page } from "./page";

export function manifest() {
  return createManifest(pkg.temps.name, pkg.version)
    .displayName(pkg.temps.title)
    .description(pkg.description)
    .addNav(pkg.temps.title, "puzzle", "/ui/", { section: "platform", order: 50 })
    .ui({ entry_js: "/ui/app.js", css: [], routes: [{ path: "/ui/", title: pkg.temps.title }] })
    .build();
}

const assets: EmbeddedAssets = new Map([
  ["index.html", { content: Buffer.from(page(pkg.temps.title)), contentType: "text/html; charset=utf-8", immutable: false }],
  ["app.js", { content: Buffer.from("fetch(new URL('../', location.href).pathname.slice(0, -1)).then(r => { if (!r.ok) throw new Error('Unavailable'); return r.json(); }).then(data => { document.querySelector('[data-message]').textContent = data.message; }).catch(() => { document.querySelector('[data-message]').textContent = 'The JSON endpoint is unavailable.'; });"), contentType: "application/javascript; charset=utf-8", immutable: false }],
]);

export function handler(): RequestHandler {
  const serveUi = createEmbeddedUiHandler(assets);
  return (req, res) => {
    if (req.method === "GET" && serveUi(req, res)) return;
    if (req.method === "GET" && (req.url === "/" || req.url?.startsWith("/?"))) {
      res.writeHead(200, { "Content-Type": "application/json; charset=utf-8" });
      res.end(JSON.stringify({ message: "Hello from " + pkg.temps.title }));
      return;
    }
    res.writeHead(404, { "Content-Type": "application/json; charset=utf-8" });
    res.end(JSON.stringify({ error: "Not found" }));
  };
}

export const plugin: TempsPlugin = { manifest, handler, embeddedUiAssets: () => assets };

if (import.meta.main) await runPlugin(plugin);
`;

const TYPESCRIPT_PAGE = `// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

function escapeHtml(value: string): string {
  return value.replace(/[&<>"']/g, (character) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[character]!);
}

export function page(title: string): string {
  const safeTitle = escapeHtml(title);
  return \`<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>\${safeTitle} · Temps</title>
  <style>
    :root { color-scheme: light dark; --ink:#18181b; --muted:#71717a; --paper:#fafafa; --surface:#fff; --line:#e4e4e7; --accent:#e85d3f; }
    @media (prefers-color-scheme: dark) { :root { --ink:#f4f4f5; --muted:#a1a1aa; --paper:#09090b; --surface:#18181b; --line:#3f3f46; --accent:#ff8466; } }
    * { box-sizing: border-box; }
    body { margin:0; background:var(--paper); color:var(--ink); font:14px ui-sans-serif,system-ui,-apple-system,BlinkMacSystemFont,"Segoe UI",sans-serif; }
    main { max-width:800px; margin:auto; padding:40px 24px; }
    h1 { margin:8px 0; font-size:30px; letter-spacing:-.03em; }
    p { color:var(--muted); line-height:1.6; }
    .card { margin-top:28px; padding:24px; border:1px solid var(--line); border-radius:12px; background:var(--surface); }
  </style>
</head>
<body>
  <main>
    <p>Temps / Plugin workspace</p>
    <h1>\${safeTitle}</h1>
    <p>Your plugin is installed and ready. This page is served inside Temps.</p>
    <section class="card"><h2>Make this space yours</h2><p>Edit src/page.ts to build your interface. The plugin root still returns JSON.</p><p data-message>Checking API…</p></section>
  </main>
  <script src="./app.js" defer></script>
</body>
</html>\`;
}
`;
