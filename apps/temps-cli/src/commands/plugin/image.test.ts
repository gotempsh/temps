// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import { expect, spyOn, test } from "bun:test";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Command } from "commander";
import { config, credentials } from "../../config/store.js";
import { setQuietMode, startSpinner, stopSpinner } from "../../ui/spinner.js";
import {
  imageDeployment,
  imageReference,
  imageSource,
  pinnedByDigest,
  registerPluginImageCommands,
  serviceNameFor,
} from "./image.js";
import type { ServicePlugin } from "./services.js";
import { handleError } from "../../utils/errors.js";

const IMAGE = "registry.example.com/acme/reports:1.2.0";
const DIGEST = `registry.example.com/acme/reports@sha256:${"a".repeat(64)}`;

test("an image is named by a reference without spaces", () => {
  expect(imageReference(` ${IMAGE} `)).toBe(IMAGE);
  for (const value of [undefined, "", "  ", "two words"])
    expect(() => imageReference(value)).toThrow(/--image/);
});

test("only a digest names exact content", () => {
  expect(pinnedByDigest(DIGEST)).toBe(true);
  expect(pinnedByDigest(IMAGE)).toBe(false);
  expect(pinnedByDigest("reports@sha256:abc")).toBe(false);
});

test("a service is named after the image's repository, without tag or digest", () => {
  expect(serviceNameFor(IMAGE)).toBe("reports");
  expect(serviceNameFor(DIGEST)).toBe("reports");
  expect(serviceNameFor("localhost:5000/Audit_Export")).toBe("audit-export");
  expect(serviceNameFor("reports")).toBe("reports");
  expect(() => serviceNameFor("registry.example.com/___:1")).toThrow(/--name/);
});

test("adding from an image is the first plugin command and says what it does", () => {
  const command = new Command("plugin");
  registerPluginImageCommands(command);
  expect(command.commands.map((c) => c.name())).toEqual(["add"]);
  const help = command.commands[0]?.helpInformation() ?? "";
  expect(help).toContain("--image <image>");
  expect(help).toContain("--local-image <image>");
  expect(help).toContain("--build");
  expect(help).toContain("--project <project>");
  expect(help).toContain("--no-data-volume");
  expect(command.commands[0]?.description()).toContain(
    "an update that waits for approval",
  );
});

const plugin = (overrides: Partial<ServicePlugin>): ServicePlugin => ({
  name: "reports",
  state: "running",
  stops_when_idle: false,
  tier: "community",
  own_storage: [],
  project_id: 7,
  environment_id: 9,
  pinned_deployment_id: 41,
  ...overrides,
});

const waiting = plugin({
  state: "update_waiting",
  pending_update: {
    deployment_id: 42,
    review: "review-42",
    difference: {
      version_from: "1.1.0",
      version_to: "1.2.0",
      added_permissions: [],
      removed_permissions: [],
      added_capabilities: [],
      added_public_paths: [],
      added_events: [],
      asks_for_more: false,
    },
  },
});

interface Fake {
  /** The service found by slug or id, if any. */
  existing?: boolean;
  /** What the plugin list answers, call after call; the last one repeats. */
  lists?: ServicePlugin[][];
  live?: boolean;
  /** The server refuses to say how the deployment is going. */
  refuseStatus?: boolean;
  refuseDeploy?: boolean;
  /** The API cannot list the service's environments. */
  environmentsDown?: boolean;
  /** Images the Docker on this machine has. */
  localImages?: string[];
  /** The upload says why it failed and starts nothing. */
  refuseUpload?: boolean;
  failBuild?: boolean;
  /** The server does not set the service aside for a plugin. */
  refuseReserve?: boolean;
  /**
   * What the environment has at the plugin's data directory: a volume a
   * deployment has mounted (`kept`, unless said otherwise, so a test about
   * something else sees no volume being made), nothing, nothing in an
   * environment whose two replicas cannot mount one, or an answer only for
   * those who may read volumes.
   */
  data?: "kept" | "none" | "unmountable" | "denied";
}

interface FakeVolume {
  id: number;
  name: string;
  environment_id: number;
  backing: string;
  retain_on_delete: boolean;
  node_id: number | null;
  attachment: { mount_path: string; read_only: boolean } | null;
  created_at: string;
  updated_at: string;
}

/** A Temps that knows one service at most, and records every request. */
function server(fake: Fake) {
  const requests: Array<{
    method: string;
    path: string;
    query: string;
    body: unknown;
  }> = [];
  const apiKey = spyOn(credentials, "getApiKey").mockResolvedValue("test-key");
  const apiUrl = spyOn(config, "get").mockImplementation(
    () => "https://temps.invalid" as never,
  );
  const watched: number[] = [];
  // Whether the upload's progress line was ended by the time the deployment
  // was watched, for each deployment that was.
  const watchedWithUploadLineEnded: boolean[] = [];
  let uploadLineRuns = false;
  const watch = spyOn(imageDeployment, "watch").mockImplementation(
    async ({ deploymentId }) => {
      watched.push(deploymentId);
      watchedWithUploadLineEnded.push(!uploadLineRuns);
      if (fake.refuseStatus)
        return { success: false, statusUnknown: true, error: "HTTP 403" };
      return fake.live === false
        ? { success: false, error: "the container exited" }
        : { success: true };
    },
  );
  const uploads: Array<Parameters<typeof imageDeployment.upload>[0]> = [];
  const upload = spyOn(imageDeployment, "upload").mockImplementation(
    async (options) => {
      uploads.push(options);
      if (fake.refuseUpload) return undefined;
      // As the real upload does: its progress line still runs when it
      // returns, for the caller to end.
      setQuietMode(true);
      const line = startSpinner("Uploading image to server...");
      uploadLineRuns = true;
      const ended = () => {
        uploadLineRuns = false;
        return line;
      };
      spyOn(line, "stop").mockImplementation(ended);
      spyOn(line, "succeed").mockImplementation(ended);
      return { id: 43, slug: "deploy-43" };
    },
  );
  const builds: Array<Parameters<typeof imageDeployment.build>[0]> = [];
  const build = spyOn(imageDeployment, "build").mockImplementation(
    async (options) => {
      builds.push(options);
      if (fake.failBuild) throw new Error("docker build failed with code 1");
    },
  );
  const exists = spyOn(imageDeployment, "exists").mockImplementation(
    async (image) => (fake.localImages ?? []).includes(image),
  );
  let listed = 0;
  const project = { id: 7, name: "reports", slug: "reports" };
  const data = fake.data ?? "kept";
  const volume = (id: number, name: string): FakeVolume => ({
    id,
    name,
    environment_id: 9,
    backing: "named",
    retain_on_delete: true,
    node_id: null,
    attachment: null,
    created_at: "2026-01-01T00:00:00Z",
    updated_at: "2026-01-01T00:00:00Z",
  });
  const volumes: FakeVolume[] =
    data === "kept"
      ? [
          {
            ...volume(4, "data"),
            node_id: 0,
            attachment: { mount_path: "/data", read_only: false },
          },
        ]
      : [];
  let mode = data === "kept" ? "enforce" : "legacy";
  const replicas = data === "unmountable" ? 2 : 1;
  /** The volume routes of environment 9, answering as the server does. */
  const volumeRoute = (
    method: string,
    path: string,
    body: unknown,
  ): Response | undefined => {
    const base = "/internal/environments/9";
    if (!path.startsWith(base)) return undefined;
    if (data === "denied") return problem(403, "Insufficient permissions");
    const route = `${method} ${path.slice(base.length)}`;
    if (route === "GET /volumes")
      return Response.json({
        volumes,
        total: volumes.length,
        page: 1,
        page_size: 100,
      });
    if (route === "GET /volumes/status") {
      const attached = volumes.filter((entry) => entry.attachment).length;
      const reason =
        mode !== "enforce"
          ? `Environment 9 has workload_mode '${mode}'; volumes are mounted only through the workload plane. Set workload_mode to enforce, or detach the volumes`
          : replicas !== 1
            ? `Environment 9 runs ${replicas} replicas; a node-local volume can be mounted by one replica only. Set replicas to 1, or detach the volumes`
            : null;
      return Response.json({
        environment_id: 9,
        workload_mode: mode,
        replicas,
        attached,
        active: attached > 0 && reason === null,
        reason,
      });
    }
    if (route === "POST /volumes") {
      const request = body as { name: string; retain_on_delete: boolean };
      const created = {
        ...volume(volumes.length + 1, request.name),
        retain_on_delete: request.retain_on_delete,
      };
      volumes.push(created);
      return Response.json(created, { status: 201 });
    }
    if (route === "PUT /workload-mode") {
      mode = (body as { workload_mode: string }).workload_mode;
      return Response.json({ environment_id: 9, workload_mode: mode });
    }
    const [, id, attachment] =
      /^(?:PUT|DELETE) \/volumes\/(\d+)(\/attachment)?$/.exec(route) ?? [];
    const held = volumes.find((entry) => entry.id === Number(id));
    if (!held) return problem(404, `Unexpected ${route}`);
    if (method === "PUT" && attachment) {
      held.attachment = body as FakeVolume["attachment"];
      return Response.json(held);
    }
    if (method === "DELETE" && attachment) {
      held.attachment = null;
      return Response.json(held);
    }
    if (method === "DELETE") {
      volumes.splice(volumes.indexOf(held), 1);
      return Response.json({ volume: held, backing_removed: false });
    }
    return problem(404, `Unexpected ${route}`);
  };
  const problem = (status: number, detail: string) =>
    new Response(JSON.stringify({ title: "Problem", detail }), {
      status,
      headers: { "content-type": "application/problem+json" },
    });
  const fetch = spyOn(globalThis, "fetch").mockImplementation((async (
    input,
    init,
  ) => {
    const request = new Request(input, init);
    const url = new URL(request.url);
    const path = url.pathname.replace(/^\/api/, "");
    const body =
      request.method === "POST" || request.method === "PUT"
        ? await request.json()
        : null;
    requests.push({ method: request.method, path, query: url.search, body });
    const answered = volumeRoute(request.method, path, body);
    if (answered) return answered;
    if (request.method === "GET" && path === "/x/plugins/services") {
      const lists = fake.lists ?? [[]];
      const all = lists[Math.min(listed, lists.length - 1)] ?? [];
      // A page at a time, like the server: a list is over with its last page.
      const page = Number(url.searchParams.get("page") ?? "1");
      const size = Number(url.searchParams.get("page_size") ?? "20");
      const plugins = all.slice((page - 1) * size, page * size);
      if (page * size >= all.length) listed++;
      return Response.json({
        configured: true,
        plugins,
        total: all.length,
        page,
        page_size: size,
        retired: [],
      });
    }
    if (
      request.method === "GET" &&
      /^\/projects\/(by-slug\/)?[^/]+$/.test(path)
    )
      return fake.existing
        ? Response.json(project)
        : problem(404, "No such project");
    if (
      fake.environmentsDown &&
      request.method === "GET" &&
      path === "/projects/7/environments"
    )
      return problem(503, "The database is unavailable");
    if (request.method === "GET" && path === "/projects/7/environments")
      return Response.json([
        { id: 9, name: "production", is_preview: false },
        { id: 10, name: "staging", is_preview: false },
      ]);
    if (request.method === "POST" && path === "/projects")
      return Response.json(project, { status: 201 });
    if (request.method === "POST" && /\/deploy\/image$/.test(path))
      return fake.refuseDeploy
        ? problem(400, "The image reference is not valid")
        : Response.json(
            { id: 42, slug: "deploy-42", project_id: 7, environment_id: 9 },
            { status: 202 },
          );
    if (request.method === "POST" && path === "/x/plugins/services/reserve")
      return fake.refuseReserve
        ? problem(503, "The reservation could not be saved")
        : Response.json({ project_id: 7, message: "Set aside." });
    if (request.method === "POST" && path === "/x/plugins/services")
      return Response.json(
        { name: "reports", version: "1.2.0", project_id: 7, environment_id: 9 },
        { status: 201 },
      );
    return problem(404, `Unexpected ${request.method} ${path}`);
  }) as typeof globalThis.fetch);
  const log = spyOn(console, "log").mockImplementation(() => {});
  return {
    requests,
    watched,
    watchedWithUploadLineEnded,
    uploads,
    builds,
    posts: () =>
      requests
        .filter(({ method }) => method === "POST")
        .map(({ path }) => path),
    /** Every change asked of the server, in order. */
    writes: () =>
      requests
        .filter(({ method }) => method !== "GET")
        .map(({ method, path }) => `${method} ${path}`),
    volumes,
    mode: () => mode,
    printed: () => log.mock.calls.map((call) => String(call[0])).join("\n"),
    restore() {
      log.mockRestore();
      fetch.mockRestore();
      exists.mockRestore();
      build.mockRestore();
      upload.mockRestore();
      stopSpinner();
      setQuietMode(false);
      watch.mockRestore();
      apiUrl.mockRestore();
      apiKey.mockRestore();
    },
  };
}

function run(args: string[]) {
  const command = new Command("plugin");
  command.exitOverride();
  registerPluginImageCommands(command);
  return command.parseAsync(["add", ...args], { from: "user" });
}

test("an image becomes a new service, is deployed like any image and is added as a plugin", async () => {
  const api = server({});
  try {
    await run(["--image", IMAGE]);
    // Set aside for a plugin before the image first runs in it, so the
    // service's deployment token never works for the plugin's code.
    expect(api.posts()).toEqual([
      "/projects",
      "/x/plugins/services/reserve",
      "/projects/7/environments/9/deploy/image",
      "/x/plugins/services",
    ]);
    const [created, reserved, deployed, added] = api.requests.filter(
      ({ method }) => method === "POST",
    );
    expect(reserved?.body).toEqual({ project_id: 7 });
    expect(created?.body).toMatchObject({
      name: "reports",
      source_type: "docker_image",
      exposed_port: 8080,
    });
    expect(deployed?.body).toEqual({
      image_ref: IMAGE,
      health_check_path: "/health",
    });
    // The deployment that was watched is the one that is added.
    expect(added?.body).toEqual({
      project_id: 7,
      environment_id: 9,
      deployment_id: 42,
    });
    expect(api.watched).toEqual([42]);
    const printed = api.printed();
    expect(printed).toContain("Created the service reports.");
    expect(printed).toContain("named by a tag");
    expect(printed).toContain("pinned to deployment 42");
    expect(printed).toContain("It has no permissions yet");
  } finally {
    api.restore();
  }
});

test("an image named by digest is not warned about", async () => {
  const api = server({});
  try {
    await run(["--image", DIGEST, "--name", "reports"]);
    expect(api.printed()).not.toContain("named by a tag");
  } finally {
    api.restore();
  }
});

test("an image is never deployed over a service that only shares its name", async () => {
  const api = server({ existing: true });
  try {
    await expect(run(["--image", IMAGE])).rejects.toThrow(
      /already exists.*--project reports/,
    );
    expect(api.posts()).toEqual([]);
  } finally {
    api.restore();
  }
});

test("an image deployed to a service that is a plugin is an update that waits", async () => {
  const api = server({
    existing: true,
    lists: [[plugin({})], [plugin({})], [waiting]],
  });
  try {
    await run(["--image", IMAGE, "--project", "reports"]);
    // Deployed, and nothing else: no service is created, none is added,
    // and a service that is a plugin is not set aside again.
    expect(api.posts()).toEqual(["/projects/7/environments/9/deploy/image"]);
    // The list comes a page at a time, so the plugin is asked for by its
    // service and found wherever it sorts.
    expect(
      api.requests
        .filter(({ method }) => method === "GET")
        .filter(({ path }) => path === "/x/plugins/services")
        .map(({ query }) => query),
    ).toEqual(Array(3).fill("?project_id=7&page=1&page_size=100"));
    const printed = api.printed();
    expect(printed).toContain("Deployment 42");
    expect(printed).toContain("waits for approval");
    expect(printed).toContain(
      "temps plugin approve-update reports --deployment 42 --review review-42",
    );
  } finally {
    api.restore();
  }
});

test("the plugin of this environment is found among those of the service's other environments", async () => {
  // The service runs a plugin in each of two environments, and the one that
  // is deployed to sorts last, on the second page of the list.
  const elsewhere = Array.from({ length: 100 }, (_, index) =>
    plugin({ name: `audit-${index}`, environment_id: 100 + index }),
  );
  const api = server({
    existing: true,
    lists: [
      [...elsewhere, plugin({})],
      [...elsewhere, plugin({})],
      [...elsewhere, waiting],
    ],
  });
  try {
    await run(["--image", IMAGE, "--project", "reports"]);
    // An update of the plugin that is there: nothing is set aside or added.
    expect(api.posts()).toEqual(["/projects/7/environments/9/deploy/image"]);
    expect(
      api.requests
        .filter(({ path }) => path === "/x/plugins/services")
        .map(({ query }) => query)
        .slice(0, 2),
    ).toEqual([
      "?project_id=7&page=1&page_size=100",
      "?project_id=7&page=2&page_size=100",
    ]);
    const printed = api.printed();
    expect(printed).toContain("waits for approval");
    expect(printed).toContain(
      "temps plugin approve-update reports --deployment 42 --review review-42",
    );
  } finally {
    api.restore();
  }
});

test("a service that cannot be set aside for a plugin gets no image", async () => {
  const api = server({ refuseReserve: true });
  try {
    await expect(run(["--image", IMAGE])).rejects.toThrow(
      /could not be set aside for a plugin, so nothing was deployed: .*reservation could not be saved.*--project reports/s,
    );
    expect(api.posts()).toEqual(["/projects", "/x/plugins/services/reserve"]);
    expect(api.watched).toEqual([]);
    // It was not set aside, so there is nothing to give back.
    await expect(
      run(["--image", IMAGE, "--name", "other"]),
    ).rejects.not.toThrow(/release-service/);
  } finally {
    api.restore();
  }
});

test("an existing service that is not a plugin yet is set aside before the image is deployed to it", async () => {
  const api = server({ existing: true });
  try {
    await run(["--image", IMAGE, "--project", "reports"]);
    expect(api.posts()).toEqual([
      "/x/plugins/services/reserve",
      "/projects/7/environments/9/deploy/image",
      "/x/plugins/services",
    ]);
  } finally {
    api.restore();
  }
});

test("a deployment that does not become live adds nothing and says how to try again", async () => {
  const api = server({ live: false });
  try {
    // The service was set aside before the image was deployed and stays so:
    // the refusal says that, and how the service is given back.
    await expect(run(["--image", IMAGE])).rejects.toThrow(
      /did not become live: the container exited.*Nothing was added.*--project reports.*stays set aside for a plugin.*temps plugin release-service --project 7/s,
    );
    expect(api.posts()).not.toContain("/x/plugins/services");
  } finally {
    api.restore();
  }
});

test("a deployment whose status is refused adds nothing and ends with exit code 3, not as a failure", async () => {
  const codes: number[] = [];
  const exit = spyOn(process, "exit").mockImplementation(((code: number) => {
    codes.push(code);
    throw new Error("exit");
  }) as typeof process.exit);
  const stderr = spyOn(console, "error").mockImplementation(() => {});
  try {
    for (const fake of [{ refuseStatus: true }, { live: false }]) {
      const api = server(fake);
      try {
        const error = await run(["--image", IMAGE]).catch((e: unknown) => e);
        // What `run()` in cli.ts does with it.
        expect(() => handleError(error)).toThrow("exit");
        expect(api.posts()).not.toContain("/x/plugins/services");
      } finally {
        api.restore();
      }
    }
    expect(codes).toEqual([3, 1]);
    const printed = String(stderr.mock.calls[0]?.[0]);
    expect(printed).toContain(
      "was started, but its status could not be read: HTTP 403",
    );
    expect(printed).toContain("stays set aside for a plugin");
  } finally {
    stderr.mockRestore();
    exit.mockRestore();
  }
});

test("a refused image, an unknown service or environment and bad options stop before anything is added", async () => {
  const refused = server({ refuseDeploy: true });
  try {
    await expect(run(["--image", IMAGE])).rejects.toThrow(
      /could not be deployed to reports: .*not valid/,
    );
    expect(refused.watched).toEqual([]);
  } finally {
    refused.restore();
  }
  const down = server({ existing: true, environmentsDown: true });
  try {
    // The API's own error, never "it has no environments".
    await expect(
      run(["--image", IMAGE, "--project", "reports"]),
    ).rejects.toThrow(
      /environments of the service reports could not be read: .*unavailable/,
    );
    expect(down.posts()).toEqual([]);
  } finally {
    down.restore();
  }
  const api = server({});
  try {
    await expect(
      run(["--image", IMAGE, "--project", "absent"]),
    ).rejects.toThrow(/No service absent was found/);
    await expect(
      run(["--image", IMAGE, "--environment", "preview"]),
    ).rejects.toThrow(
      /no environment named preview. It has: production, staging/,
    );
    const before = api.requests.length;
    await expect(run(["--image", "two words"])).rejects.toThrow(/--image/);
    await expect(
      run(["--image", IMAGE, "--health-check-path", "health"]),
    ).rejects.toThrow(/must start with/);
    for (const timeout of ["soon", "1m", "1.5", "0"]) {
      await expect(
        run(["--image", IMAGE, "--timeout", timeout]),
      ).rejects.toThrow(/number of seconds/);
    }
    expect(api.requests).toHaveLength(before);
    await expect(run(["--image", IMAGE, "--port", "0"])).rejects.toThrow(
      /between 1 and 65535/,
    );
    expect(api.posts()).not.toContain("/x/plugins/services");
  } finally {
    api.restore();
  }
});

test("an image comes from exactly one place", () => {
  expect(imageSource({ image: IMAGE })).toEqual({
    kind: "registry",
    image: IMAGE,
  });
  expect(imageSource({ localImage: "reports:dev" })).toEqual({
    kind: "local",
    image: "reports:dev",
  });
  const built = imageSource({ build: true, context: "/work/reports" });
  expect(built).toEqual({
    kind: "build",
    context: "/work/reports",
    dockerfile: "/work/reports/Dockerfile",
  });
  expect(
    imageSource({
      build: true,
      context: "/work/reports",
      dockerfile: "/work/Dockerfile.plugin",
    }),
  ).toMatchObject({ dockerfile: "/work/Dockerfile.plugin" });
  for (const options of [
    {},
    { image: IMAGE, localImage: "reports:dev" },
    { image: IMAGE, build: true },
    { localImage: "reports:dev", build: true },
  ])
    expect(() => imageSource(options)).toThrow(/exactly one of/);
  expect(() => imageSource({ image: IMAGE, context: "." })).toThrow(/--build/);
  expect(() => imageSource({ localImage: "two words" })).toThrow(
    /--local-image/,
  );
});

test("an image in your Docker is uploaded, deployed and added, with no registry", async () => {
  const api = server({ localImages: ["reports:dev"] });
  try {
    await run(["--local-image", "reports:dev"]);
    // The upload starts the deployment, so nothing is posted to deploy/image.
    expect(api.posts()).toEqual([
      "/projects",
      "/x/plugins/services/reserve",
      "/x/plugins/services",
    ]);
    expect(api.uploads).toEqual([
      {
        imageName: "reports:dev",
        projectId: 7,
        environmentId: 9,
        healthCheckPath: "/health",
        timeoutSecs: 300,
      },
    ]);
    expect(api.builds).toEqual([]);
    expect(api.watched).toEqual([43]);
    // The upload's progress line is ended before the deployment is drawn:
    // left running it writes over the rest and the command never ends.
    expect(api.watchedWithUploadLineEnded).toEqual([true]);
    const printed = api.printed();
    expect(printed).toContain("pinned to deployment 43");
    // What was uploaded is the content itself: there is no tag to move.
    expect(printed).not.toContain("named by a tag");
  } finally {
    api.restore();
  }
});

test("an image your Docker does not have stops before anything is created", async () => {
  const api = server({ localImages: [] });
  try {
    await expect(run(["--local-image", "reports:dev"])).rejects.toThrow(
      /Your Docker has no image reports:dev.*--build/,
    );
    expect(api.requests).toEqual([]);
    expect(api.uploads).toEqual([]);
  } finally {
    api.restore();
  }
});

test("a plugin is built here, uploaded and added in one command", async () => {
  const directory = mkdtempSync(join(tmpdir(), "plugin-build-"));
  const context = join(directory, "Audit_Export");
  const api = server({});
  try {
    await expect(run(["--build", "--context", context])).rejects.toThrow(
      /No Dockerfile at .*Audit_Export\/Dockerfile/,
    );
    expect(api.requests).toEqual([]);

    const dockerfile = join(directory, "Dockerfile.plugin");
    writeFileSync(dockerfile, "FROM scratch\n");
    await run(["--build", "--context", context, "--dockerfile", dockerfile]);
    expect(api.builds).toHaveLength(1);
    const built = api.builds[0];
    expect(built).toMatchObject({ dockerfile, context, buildArgs: [] });
    // Named after the directory, and never the same tag twice.
    expect(built?.tag).toMatch(/^audit-export:plugin-\d+$/);
    const created = api.requests.find(
      ({ method, path }) => method === "POST" && path === "/projects",
    );
    expect(created?.body).toMatchObject({ name: "audit-export" });
    expect(api.uploads[0]).toMatchObject({
      imageName: built?.tag,
      projectId: 7,
      environmentId: 9,
    });
    expect(api.posts()).toEqual([
      "/projects",
      "/x/plugins/services/reserve",
      "/x/plugins/services",
    ]);
  } finally {
    api.restore();
    rmSync(directory, { recursive: true, force: true });
  }
});

test("a build or an upload that fails adds nothing and says what was left", async () => {
  const directory = mkdtempSync(join(tmpdir(), "plugin-build-"));
  writeFileSync(join(directory, "Dockerfile"), "FROM scratch\n");
  const failing = server({ failBuild: true });
  try {
    await expect(
      run(["--build", "--context", directory, "--name", "reports"]),
    ).rejects.toThrow(
      /could not be built, so nothing was created or deployed: docker build failed/,
    );
    expect(failing.posts()).toEqual([]);
    expect(failing.uploads).toEqual([]);
  } finally {
    failing.restore();
    rmSync(directory, { recursive: true, force: true });
  }
  const refused = server({ localImages: ["reports:dev"], refuseUpload: true });
  try {
    await expect(run(["--local-image", "reports:dev"])).rejects.toThrow(
      /was not uploaded to reports.*--project reports/,
    );
    expect(refused.watched).toEqual([]);
    expect(refused.posts()).toEqual([
      "/projects",
      "/x/plugins/services/reserve",
    ]);
  } finally {
    refused.restore();
  }
});

test("an uploaded image deployed to a service that is a plugin is an update that waits", async () => {
  const uploadedUpdate: ServicePlugin = {
    ...waiting,
    pending_update: waiting.pending_update && {
      ...waiting.pending_update,
      deployment_id: 43,
    },
  };
  const api = server({
    existing: true,
    localImages: ["reports:dev"],
    lists: [[plugin({})], [uploadedUpdate]],
  });
  try {
    await run(["--local-image", "reports:dev", "--project", "reports"]);
    expect(api.posts()).toEqual([]);
    expect(api.uploads).toHaveLength(1);
    expect(api.printed()).toContain("waits for approval");
  } finally {
    api.restore();
  }
});

test("a new plugin is given a volume for its files before its image first runs", async () => {
  const api = server({ data: "none" });
  try {
    await run(["--image", IMAGE]);
    // Attached before the first deployment, which mounts it: the plugin
    // never writes a file that its first update then discards.
    expect(api.writes()).toEqual([
      "POST /projects",
      "POST /x/plugins/services/reserve",
      "POST /internal/environments/9/volumes",
      "PUT /internal/environments/9/workload-mode",
      "PUT /internal/environments/9/volumes/1/attachment",
      "POST /projects/7/environments/9/deploy/image",
      "POST /x/plugins/services",
    ]);
    expect(api.volumes).toMatchObject([
      {
        name: "data",
        // Removing the volume record later never removes the plugin's files.
        retain_on_delete: true,
        attachment: { mount_path: "/data", read_only: false },
      },
    ]);
    expect(api.mode()).toBe("enforce");
    const printed = api.printed();
    expect(printed).toContain(
      "Attached the volume data at /data: the files the plugin stores there outlive its updates.",
    );
    // Nothing was stored before: there is no loss to announce.
    expect(printed).not.toContain("discards");
  } finally {
    api.restore();
  }
});

test("an update of a plugin without a volume gets one first and says what the update still discards", async () => {
  const api = server({
    existing: true,
    data: "none",
    lists: [[plugin({})], [waiting]],
  });
  try {
    await run(["--image", IMAGE, "--project", "reports"]);
    expect(api.writes()).toEqual([
      "POST /internal/environments/9/volumes",
      "PUT /internal/environments/9/workload-mode",
      "PUT /internal/environments/9/volumes/1/attachment",
      "POST /projects/7/environments/9/deploy/image",
    ]);
    const printed = api.printed();
    expect(printed).toContain("Attached the volume data at /data");
    expect(printed).toContain(
      "Plugin reports had no volume until now, so this update still discards the files it stored so far.",
    );
  } finally {
    api.restore();
  }
});

test("a plugin whose files are kept is updated without a word about volumes", async () => {
  const api = server({ existing: true, lists: [[plugin({})], [waiting]] });
  try {
    await run(["--image", IMAGE, "--project", "reports"]);
    expect(api.writes()).toEqual([
      "POST /projects/7/environments/9/deploy/image",
    ]);
    expect(api.printed()).not.toMatch(/volume/i);
  } finally {
    api.restore();
  }
});

test("--no-data-volume makes no volume and says what that costs", async () => {
  const fresh = server({ data: "none" });
  try {
    await run(["--image", IMAGE, "--no-data-volume"]);
    expect(
      fresh.requests.filter(({ path }) => path.startsWith("/internal/")),
    ).toEqual([]);
    expect(fresh.printed()).toContain(
      "No volume at /data (--no-data-volume): every update of this plugin starts it with an empty data directory.",
    );
  } finally {
    fresh.restore();
  }

  // An update is the moment the files go: it is said before the deployment.
  const update = server({
    existing: true,
    data: "none",
    lists: [[plugin({})], [waiting]],
  });
  try {
    await run(["--image", IMAGE, "--project", "reports", "--no-data-volume"]);
    expect(update.writes()).toEqual([
      "POST /projects/7/environments/9/deploy/image",
    ]);
    expect(update.printed()).toContain(
      "Plugin reports has no volume at /data: this update discards the files it stored there. Leave --no-data-volume out to give it one.",
    );
  } finally {
    update.restore();
  }

  // Nothing is lost when a volume is there, and whoever may not read
  // volumes is told nothing instead of being refused an update.
  for (const data of ["kept", "denied"] as const) {
    const quiet = server({
      existing: true,
      data,
      lists: [[plugin({})], [waiting]],
    });
    try {
      await run(["--image", IMAGE, "--project", "reports", "--no-data-volume"]);
      expect(quiet.printed()).not.toMatch(/volume/i);
      expect(quiet.posts()).toEqual([
        "/projects/7/environments/9/deploy/image",
      ]);
    } finally {
      quiet.restore();
    }
  }
});

test("a volume that cannot be set up deploys nothing, changes nothing and names the way around", async () => {
  const api = server({ data: "unmountable" });
  try {
    await expect(run(["--image", IMAGE])).rejects.toThrow(
      /could not be set up, so nothing was deployed: The environment runs 2 replicas, and a volume is mounted by one replica only\. Set its replicas to 1\. Fix that, or pass --no-data-volume to add the plugin without one[\s\S]*stays set aside for a plugin/,
    );
    expect(api.posts()).not.toContain(
      "/projects/7/environments/9/deploy/image",
    );
    // Refused before anything was changed: a volume left attached that
    // deployments cannot mount would fail the next one.
    expect(api.writes()).toEqual([
      "POST /projects",
      "POST /x/plugins/services/reserve",
    ]);
  } finally {
    api.restore();
  }

  const denied = server({
    existing: true,
    data: "denied",
    lists: [[plugin({})], [waiting]],
  });
  try {
    await expect(
      run(["--image", IMAGE, "--project", "reports"]),
    ).rejects.toThrow(
      /Insufficient permissions\. Fix that, or pass --no-data-volume to deploy the update without one/,
    );
    expect(denied.posts()).toEqual([]);
  } finally {
    denied.restore();
  }
});
