// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, test, expect } from "bun:test";
import { mkdtemp, mkdir, rm, stat, symlink } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  TARGETS,
  hostIsMusl,
  hostPlatform,
  parseConfig,
  type PluginConfig,
} from "./model.js";
import { buildPlugin, command, loadConfig } from "./build.js";
import { scaffold } from "./init.js";

const config: PluginConfig = {
  version: "1.0.0",
  temps: {
    name: "pulse",
    entrypoint: "src/index.ts",
    platforms: ["linux-amd64-gnu", "darwin-arm64"],
  },
};

/** A project directory with an entrypoint, removed when `run` ends. */
async function inProject(run: (directory: string) => Promise<void>) {
  const directory = await mkdtemp(join(tmpdir(), "temps-plugin-build-"));
  try {
    await mkdir(join(directory, "src"));
    await Bun.write(join(directory, "src/index.ts"), 'console.log("fixture")');
    await run(directory);
  } finally {
    await rm(directory, { recursive: true, force: true });
  }
}

/** Stands in for the compiler: records the call and writes the output file. */
function compiler(calls: string[][]) {
  return async (argv: string[]) => {
    calls.push(argv);
    await Bun.write(argv[argv.length - 1]!, "executable fixture");
  };
}

describe("plugin build", () => {
  test("subprocesses receive literal arguments and report failed or missing executables", async () => {
    await inProject(async (dir) => {
      const literal = "literal; $(not-a-shell-command)";
      await command(
        [
          process.execPath,
          "-e",
          "await Bun.write('argument.txt', process.argv.at(-1))",
          literal,
        ],
        dir,
      );
      expect(await Bun.file(join(dir, "argument.txt")).text()).toBe(literal);
      await expect(
        command([process.execPath, "-e", "process.exit(7)"], dir),
      ).rejects.toThrow("failed (7)");
      await expect(
        command([join(dir, "missing-executable")], dir),
      ).rejects.toThrow("Could not start");
      await expect(command([], dir)).rejects.toThrow(
        "Missing command executable",
      );
    });
  });

  test("compiles one executable for each listed platform", async () => {
    await inProject(async (dir) => {
      const calls: string[][] = [];
      const binaries = await buildPlugin(dir, config, compiler(calls));
      expect(binaries.map((binary) => binary.split("/").slice(-4))).toEqual([
        [".temps-plugin", "1.0.0", "linux-amd64-gnu", "plugin"],
        [".temps-plugin", "1.0.0", "darwin-arm64", "plugin"],
      ]);
      expect(calls.map((argv) => argv[4])).toEqual([
        `--target=${TARGETS["linux-amd64-gnu"].target}`,
        `--target=${TARGETS["darwin-arm64"].target}`,
      ]);
      for (const binary of binaries)
        expect((await stat(binary)).mode & 0o111).toBe(0o111);
    });
  });

  test("without platforms, compiles for the machine it runs on", async () => {
    await inProject(async (dir) => {
      const calls: string[][] = [];
      const { platforms: _, ...temps } = config.temps;
      const binaries = await buildPlugin(
        dir,
        { ...config, temps },
        compiler(calls),
      );
      expect(binaries).toHaveLength(1);
      expect(binaries[0]).toEndWith(join(hostPlatform(), "plugin"));
      expect(calls[0]![4]).toBe(`--target=${TARGETS[hostPlatform()].target}`);
    });
  });

  test("a new TypeScript project is one plugin build can compile", async () => {
    await inProject(async (dir) => {
      const files = scaffold({
        language: "typescript",
        packageName: "@example/route-checker",
      });
      await Bun.write(join(dir, "package.json"), files["package.json"]!);
      const loaded = await loadConfig(dir);
      expect(loaded.temps.name).toBe("route-checker");
      expect(loaded.temps.platforms).toBeUndefined();
      const calls: string[][] = [];
      expect(await buildPlugin(dir, loaded, compiler(calls))).toHaveLength(1);
    });
  });

  test("refuses an entrypoint or an output that leaves the project", async () => {
    await inProject(async (dir) => {
      const outside = await mkdtemp(join(tmpdir(), "temps-plugin-outside-"));
      try {
        await Bun.write(join(outside, "entry.ts"), "");
        await symlink(join(outside, "entry.ts"), join(dir, "src/linked.ts"));
        await expect(
          buildPlugin(
            dir,
            { ...config, temps: { ...config.temps, entrypoint: "src/linked.ts" } },
            compiler([]),
          ),
        ).rejects.toThrow("must stay inside the project");
        await symlink(outside, join(dir, ".temps-plugin"));
        await expect(buildPlugin(dir, config, compiler([]))).rejects.toThrow(
          "Refusing non-directory or symlink",
        );
      } finally {
        await rm(outside, { recursive: true, force: true });
      }
    });
  });

  test("maps this machine to a platform, and says so when it has none", () => {
    expect(hostPlatform("darwin", "arm64")).toBe("darwin-arm64");
    expect(hostPlatform("darwin", "x64")).toBe("darwin-amd64");
    expect(hostPlatform("linux", "x64", false)).toBe("linux-amd64-gnu");
    expect(hostPlatform("linux", "arm64", false)).toBe("linux-arm64-gnu");
    expect(() => hostPlatform("win32", "x64")).toThrow(
      "no target for win32 on x64",
    );
  });

  // A glibc executable does not start on Alpine: plugin dev could not run
  // what the default build made there.
  test("compiles for musl on a machine that runs musl executables", () => {
    expect(hostPlatform("linux", "x64", true)).toBe("linux-amd64-musl");
    expect(hostPlatform("linux", "arm64", true)).toBe("linux-arm64-musl");
    expect(TARGETS[hostPlatform("linux", "x64", true)].target).toBe(
      "bun-linux-x64-musl-baseline",
    );
    // Only Linux has the choice.
    expect(hostPlatform("darwin", "arm64", true)).toBe("darwin-arm64");

    const machine = (...files: string[]) => (path: string) =>
      files.includes(path);
    // Alpine: the musl loader and no glibc one.
    expect(hostIsMusl("x64", machine("/lib/ld-musl-x86_64.so.1"))).toBe(true);
    expect(hostIsMusl("arm64", machine("/lib/ld-musl-aarch64.so.1"))).toBe(
      true,
    );
    // A glibc machine, with or without musl installed beside it.
    expect(hostIsMusl("x64", machine("/lib64/ld-linux-x86-64.so.2"))).toBe(
      false,
    );
    expect(
      hostIsMusl(
        "x64",
        machine("/lib/ld-musl-x86_64.so.1", "/lib64/ld-linux-x86-64.so.2"),
      ),
    ).toBe(false);
    expect(
      hostIsMusl(
        "arm64",
        machine("/lib/ld-musl-aarch64.so.1", "/lib/ld-linux-aarch64.so.1"),
      ),
    ).toBe(false);
    expect(hostIsMusl("x64", machine())).toBe(false);
    // Alpine with its glibc compatibility package: a loader under glibc's
    // name is there, and the machine still runs musl executables.
    expect(
      hostIsMusl(
        "x64",
        machine(
          "/lib/ld-musl-x86_64.so.1",
          "/lib64/ld-linux-x86-64.so.2",
          "/etc/alpine-release",
        ),
      ),
    ).toBe(true);
    expect(
      hostIsMusl(
        "arm64",
        machine(
          "/lib/ld-musl-aarch64.so.1",
          "/lib/ld-linux-aarch64.so.1",
          "/etc/alpine-release",
        ),
      ),
    ).toBe(true);
  });

  test("reads what it needs from package.json and nothing about publication", () => {
    expect(parseConfig(config)).toEqual(config);
    expect(Object.keys(TARGETS)).toHaveLength(6);
    // A plain package name and no description are fine: nothing is published.
    expect(parseConfig({ name: "pulse", ...config })).toMatchObject(config);
    expect(() => parseConfig({ version: "1.0.0" })).toThrow("temps manifest");
    expect(() => parseConfig({ ...config, version: "latest" })).toThrow(
      "exact version",
    );
    expect(() =>
      parseConfig({ ...config, temps: { ...config.temps, name: "Not Valid" } }),
    ).toThrow("temps.name");
    for (const name of ["plugins", "pulse-", "-pulse"])
      expect(() =>
        parseConfig({ ...config, temps: { ...config.temps, name } }),
      ).toThrow("temps.name");
    for (const platforms of [
      [],
      ["darwin-arm64", "darwin-arm64"],
      ["plan9"],
      "all",
      // Not a name, though it reads as one when made into text.
      [["darwin-arm64"]],
      [{ toString: () => "darwin-arm64" }],
    ])
      expect(() =>
        parseConfig({ ...config, temps: { ...config.temps, platforms } }),
      ).toThrow("temps.platforms");
    // Every version the publish workflow takes is one a local build takes.
    for (const version of [
      "1.2.0",
      "1.2.0-rc.1",
      "1.2.0+build.7",
      "1.2.0-rc.1+exp.sha.5114f85",
    ])
      expect(parseConfig({ ...config, version }).version).toBe(version);
    for (const version of ["1.2.0+", "1.2.0+build/7", "1.2.0+a..b", "1.2"])
      expect(() => parseConfig({ ...config, version })).toThrow(
        "exact version",
      );
  });

  test.each(["../escape.ts", "src/../../escape.ts", "/tmp/entry.ts"])(
    "rejects unsafe entrypoint %s",
    (entrypoint) =>
      expect(() =>
        parseConfig({ ...config, temps: { ...config.temps, entrypoint } }),
      ).toThrow("within src/"),
  );

  test("says where to start when there is no package.json", async () => {
    await inProject(async (dir) => {
      await expect(loadConfig(dir)).rejects.toThrow("Run plugin init");
    });
  });
});
