// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import { describe, expect, spyOn, test } from "bun:test";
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
  pluginDatabaseName,
  pluginDatabaseParameters,
  registerPluginImageCommands,
  serviceNameFor,
} from "./image.js";
import { PluginCommandError } from "./grants.js";
import type { ServicePlugin } from "./services.js";
import { handleError } from "../../utils/errors.js";
import { EXIT_OUTCOME_UNKNOWN } from "../../utils/exit-status.js";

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
  /** What the service found is named, when not reports. */
  existingName?: string;
  /** The server does not change the port of the service. */
  refusePort?: boolean;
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
  /** The managed services of the installation. */
  services?: Array<{
    id: number;
    name: string;
    service_type: string;
    /** What it is looked up by, when that is not its name. */
    slug?: string;
  }>;
  /** What is linked to the service, or why that cannot be read. */
  linked?: Array<{ name: string; service_type: string }> | (() => Response);
  /** The server refuses to create the service (and so its database). */
  refuseCreate?: boolean;
  /** What creating the service answers instead; it may throw, as a lost connection does. */
  createAnswer?: () => Response;
  /** What looking a managed service up answers instead. */
  lookupAnswer?: () => Response;
}

/** The server's answer to a request it refuses or cannot carry out. */
const problem = (status: number, detail: string) =>
  new Response(JSON.stringify({ title: "Problem", detail }), {
    status,
    headers: { "content-type": "application/problem+json" },
  });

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
  const project = {
    id: 7,
    name: fake.existingName ?? "reports",
    slug: fake.existingName ?? "reports",
  };
  const fetch = spyOn(globalThis, "fetch").mockImplementation((async (
    input,
    init,
  ) => {
    const request = new Request(input, init);
    const url = new URL(request.url);
    const path = url.pathname.replace(/^\/api/, "");
    const body =
      request.method === "POST" || request.method === "PATCH"
        ? await request.json()
        : null;
    requests.push({ method: request.method, path, query: url.search, body });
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
    if (request.method === "PATCH" && path === "/projects/7/deployment-config")
      return fake.refusePort
        ? problem(403, "Changing a service needs the projects write permission")
        : Response.json({});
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
    if (request.method === "GET" && path === "/external-services/projects/7")
      return typeof fake.linked === "function"
        ? fake.linked()
        : Response.json(
            (fake.linked ?? []).map((linked, index) => ({
              id: index + 1,
              service: { id: index + 20, ...linked },
            })),
          );
    const service = /^\/external-services\/(by-slug\/)?([^/]+)$/.exec(path);
    if (request.method === "GET" && service && fake.lookupAnswer)
      return fake.lookupAnswer();
    // As the server: a number that is no 32-bit id is a bad request.
    if (
      request.method === "GET" &&
      service &&
      !service[1] &&
      Number(service[2]) > 2 ** 31 - 1
    )
      return problem(400, "Invalid service id");
    if (request.method === "GET" && service) {
      const found = (fake.services ?? []).find((entry) =>
        service[1]
          ? (entry.slug ?? entry.name) === service[2]
          : String(entry.id) === service[2],
      );
      return found
        ? Response.json({ service: found })
        : problem(404, "No such service");
    }
    if (request.method === "POST" && path === "/projects" && fake.createAnswer)
      return fake.createAnswer();
    if (request.method === "POST" && path === "/projects")
      return fake.refuseCreate
        ? problem(409, "A service named reports-db already exists")
        : Response.json(project, { status: 201 });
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
    expect(printed).toContain("Created the service reports. ");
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
      /already exists.*--project 7;/,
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
      /could not be set aside for a plugin, so nothing was deployed: .*reservation could not be saved.*--project 7 /s,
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

test("a command made for a service of one name changes nothing in a service of another", async () => {
  // The id a console gave is another service on the server this terminal
  // is connected to.
  const other = server({ existing: true, existingName: "shop" });
  try {
    const error = (await run([
      "--image",
      IMAGE,
      "--project",
      "7",
      "--name",
      "reports",
      "--port",
      "9090",
    ]).catch((thrown: unknown) => thrown)) as PluginCommandError;
    expect(error).toBeInstanceOf(PluginCommandError);
    expect(error.message).toBe(
      "The service 7 on this server is named shop, not reports, so it is not the service this command was made for. Nothing was changed. See which server the CLI is connected to with temps context current; to deploy the image to shop all the same, leave --name out.",
    );
    // Not set aside, not set to another port, not deployed to.
    expect(
      other.requests.filter(({ method }) => method !== "GET"),
    ).toHaveLength(0);
  } finally {
    other.restore();
  }

  // The service it was made for is gone on with.
  const same = server({ existing: true });
  try {
    await run(["--image", IMAGE, "--project", "7", "--name", "reports"]);
    expect(same.posts()).toEqual([
      "/x/plugins/services/reserve",
      "/projects/7/environments/9/deploy/image",
      "/x/plugins/services",
    ]);
  } finally {
    same.restore();
  }
});

test("a port named for a service that exists is set on it before the image is deployed", async () => {
  const api = server({ existing: true });
  try {
    await run(["--image", IMAGE, "--project", "7", "--port", "9090"]);
    const changes = api.requests
      .filter(({ method }) => method !== "GET")
      .map(({ method, path }) => `${method} ${path}`);
    expect(changes).toEqual([
      "PATCH /projects/7/deployment-config",
      "POST /x/plugins/services/reserve",
      "POST /projects/7/environments/9/deploy/image",
      "POST /x/plugins/services",
    ]);
    expect(api.requests.find(({ method }) => method === "PATCH")?.body).toEqual(
      { exposedPort: 9090 },
    );
    expect(api.printed()).toContain(
      "The service reports is set to port 9090: this deployment is routed to it.",
    );
  } finally {
    api.restore();
  }

  // With no port named, the service keeps the one it has.
  const kept = server({ existing: true });
  try {
    await run(["--image", IMAGE, "--project", "7"]);
    expect(kept.requests.some(({ method }) => method === "PATCH")).toBe(false);
  } finally {
    kept.restore();
  }

  // A port that cannot be set deploys nothing to the old one.
  const refused = server({ existing: true, refusePort: true });
  try {
    const error = (await run([
      "--image",
      IMAGE,
      "--project",
      "7",
      "--port",
      "9090",
    ]).catch((thrown: unknown) => thrown)) as PluginCommandError;
    expect(error.message).toContain(
      "The service reports could not be set to port 9090, so nothing was deployed: ",
    );
    expect(error.message).toContain("projects write permission");
    expect(refused.posts()).toEqual([]);
  } finally {
    refused.restore();
  }

  // A port that is none is refused before the server is asked anything.
  const bad = server({ existing: true });
  try {
    await expect(
      run(["--image", IMAGE, "--project", "7", "--port", "70000"]),
    ).rejects.toThrow("--port is the port the plugin listens on");
    expect(bad.requests).toHaveLength(0);
  } finally {
    bad.restore();
  }

  // A service that is created has its port from the request that made it.
  const made = server({});
  try {
    await run(["--image", IMAGE, "--port", "9090"]);
    expect(made.requests.some(({ method }) => method === "PATCH")).toBe(false);
    expect(
      made.requests.find(({ path }) => path === "/projects")?.body,
    ).toMatchObject({ exposed_port: 9090 });
  } finally {
    made.restore();
  }
});

test("a deployment that does not become live adds nothing and says how to try again", async () => {
  const api = server({ live: false });
  try {
    // The service was set aside before the image was deployed and stays so:
    // the refusal says that, and how the service is given back.
    await expect(run(["--image", IMAGE])).rejects.toThrow(
      /did not become live: the container exited.*Nothing was added.*--project 7\..*stays set aside for a plugin.*temps plugin release-service --project 7/s,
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
    // Both ways to go on name the service by its id, which is one service
    // whatever the others are called.
    expect(printed).toContain(
      "Once the deployment is live, run this again with --project 7.",
    );
    expect(printed).toContain(
      "Run this again with --project 7, or give the service back with temps plugin release-service --project 7.",
    );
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
  const known = server({ existing: true });
  try {
    await expect(
      run(["--image", IMAGE, "--project", "reports", "-e", "preview"]),
    ).rejects.toThrow(
      /no environment named preview. It has: production, staging/,
    );
    expect(known.posts()).toEqual([]);
  } finally {
    known.restore();
  }
  const api = server({});
  try {
    await expect(
      run(["--image", IMAGE, "--project", "absent"]),
    ).rejects.toThrow(/No service absent was found/);
    const before = api.requests.length;
    // A new service has production only: asked for another environment,
    // nothing is created for a deployment that cannot happen.
    await expect(
      run(["--image", IMAGE, "--environment", "staging"]),
    ).rejects.toThrow(
      /A new service has one environment, production, and not staging/,
    );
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
      /was not uploaded to reports.*--project 7 /,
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

describe("a database for the plugin's data", () => {
  const created = (api: ReturnType<typeof server>) =>
    api.requests.find(
      ({ method, path }) => method === "POST" && path === "/projects",
    )?.body;

  test("--database creates one with the service, in the request that creates both", async () => {
    const api = server({});
    try {
      await run(["--image", IMAGE, "--database", "Postgres"]);
      // The server creates the service and its database or neither, and
      // links them before the image first runs.
      expect(created(api)).toMatchObject({
        name: "reports",
        managed_services: [{ name: "reports-db", service_type: "postgres" }],
      });
      expect(created(api)).not.toHaveProperty("storage_service_ids");
      expect(api.posts()).toEqual([
        "/projects",
        "/x/plugins/services/reserve",
        "/projects/7/environments/9/deploy/image",
        "/x/plugins/services",
      ]);
      expect(api.printed()).toContain(
        "Created the service reports with the PostgreSQL database reports-db, linked to it.",
      );
    } finally {
      api.restore();
    }
  });

  test("--database-service links one that exists, by id or by slug", async () => {
    for (const named of ["4", "main-cluster"]) {
      const api = server({
        services: [{ id: 4, name: "main-cluster", service_type: "postgres" }],
      });
      try {
        await run(["--image", IMAGE, "--database-service", named]);
        expect(created(api)).toMatchObject({ storage_service_ids: [4] });
        expect(created(api)).not.toHaveProperty("managed_services");
        expect(api.printed()).toContain(
          "Created the service reports, linked to the service main-cluster.",
        );
      } finally {
        api.restore();
      }
    }
  });

  test("a service that is not there, or is no database, leaves nothing behind", async () => {
    const api = server({
      services: [{ id: 6, name: "uploads", service_type: "s3" }],
    });
    try {
      await expect(
        run(["--image", IMAGE, "--database-service", "missing"]),
      ).rejects.toThrow(/No service missing was found, so nothing was created/);
      await expect(
        run(["--image", IMAGE, "--database-service", "6"]),
      ).rejects.toThrow(/The service uploads is s3, not a database/);
      expect(api.posts()).toEqual([]);
    } finally {
      api.restore();
    }
  });

  test("what cannot be done is refused before the server is asked anything", async () => {
    const api = server({ existing: true });
    try {
      await expect(
        run(["--image", IMAGE, "--database", "oracle"]),
      ).rejects.toThrow(
        /--database is one of postgres, mariadb, mongodb, redis/,
      );
      await expect(
        run([
          "--image",
          IMAGE,
          "--database",
          "postgres",
          "--database-service",
          "4",
        ]),
      ).rejects.toThrow(/Give the plugin one database/);
      // An existing service is not changed from here: where it is, is said.
      await expect(
        run(["--image", IMAGE, "--project", "reports", "--database", "redis"]),
      ).rejects.toThrow(
        /temps services link --id <service-id> --project reports/,
      );
      // The link command takes a slug, and an id is not one: the id is not
      // handed on as if it were.
      const byId = (await run([
        "--image",
        IMAGE,
        "--project",
        "7",
        "--database",
        "redis",
      ]).catch((thrown: unknown) => thrown)) as Error;
      expect(byId.message).toContain("and 7 exists");
      expect(byId.message).toContain(
        "temps services link --id <service-id> --project <project-slug>",
      );
      expect(byId.message).not.toContain("--project 7");
      expect(api.requests).toEqual([]);
    } finally {
      api.restore();
    }
  });

  test("a database that cannot be created creates no service either, and says so", async () => {
    const api = server({ refuseCreate: true });
    try {
      await expect(
        run(["--image", IMAGE, "--database", "postgres"]),
      ).rejects.toThrow(
        /The service reports could not be created, and neither was its database reports-db: .*already exists/,
      );
      expect(api.posts()).toEqual(["/projects"]);
    } finally {
      api.restore();
    }
  });

  test("a service created without one says what that means for the plugin's data", async () => {
    const api = server({});
    try {
      await run(["--image", IMAGE]);
      expect(created(api)).not.toHaveProperty("managed_services");
      expect(created(api)).not.toHaveProperty("storage_service_ids");
      expect(api.printed()).toContain(
        "It has no database: what the plugin keeps in its container is discarded by every update.",
      );
      expect(api.printed()).toContain("--database <engine>");
    } finally {
      api.restore();
    }
  });

  test("a number that is one service's id and another's slug links neither", async () => {
    const services = [
      { id: 4, name: "primary", service_type: "postgres" },
      { id: 8, name: "four", slug: "4", service_type: "postgres" },
    ];
    const api = server({ services });
    try {
      const error = (await run([
        "--image",
        IMAGE,
        "--database-service",
        "4",
      ]).catch((thrown: unknown) => thrown)) as Error;
      expect(error.message).toContain(
        "4 is the id of the service primary and the slug of the service four (id 8)",
      );
      expect(error.message).toContain("Nothing was created");
      // Each is still named without the other: one by its id, one by its slug.
      expect(error.message).toContain("--database-service 8");
      expect(api.posts()).toEqual([]);

      await run(["--image", IMAGE, "--database-service", "8"]);
      expect(created(api)).toMatchObject({ storage_service_ids: [8] });
    } finally {
      api.restore();
    }

    // A slug of digits that is no service's id is the service it names.
    const alone = server({ services: [services[1]!] });
    try {
      await run(["--image", IMAGE, "--database-service", "4"]);
      expect(created(alone)).toMatchObject({ storage_service_ids: [8] });
    } finally {
      alone.restore();
    }
    // A number no service can have as its id is only a slug: it is not
    // asked for as an id, which the server refuses as a bad request.
    const large = server({
      services: [
        {
          id: 9,
          name: "archive",
          slug: "20270101001",
          service_type: "postgres",
        },
      ],
    });
    try {
      await run(["--image", IMAGE, "--database-service", "20270101001"]);
      expect(created(large)).toMatchObject({ storage_service_ids: [9] });
      expect(
        large.requests
          .filter(({ path }) => path.startsWith("/external-services/"))
          .map(({ path }) => path),
      ).toEqual(["/external-services/by-slug/20270101001"]);
    } finally {
      large.restore();
    }
    // And a service whose slug is its own id is one service, not two.
    const same = server({
      services: [{ id: 4, name: "four", slug: "4", service_type: "redis" }],
    });
    try {
      await run(["--image", IMAGE, "--database-service", "4"]);
      expect(created(same)).toMatchObject({ storage_service_ids: [4] });
    } finally {
      same.restore();
    }
  });

  test("a service named with spaces and capitals gets a database the server can name", async () => {
    const api = server({});
    try {
      await run([
        "--image",
        IMAGE,
        "--name",
        "Monthly Reports",
        "--database",
        "mongodb",
      ]);
      // The service keeps its name; containers and volumes are named after
      // the database, which takes letters, digits and hyphens.
      expect(created(api)).toMatchObject({
        name: "Monthly Reports",
        managed_services: [
          {
            name: "monthly-reports-db",
            service_type: "mongodb",
            parameters: {
              database: "monthly_reports",
              username: "monthly_reports",
            },
          },
        ],
      });
    } finally {
      api.restore();
    }
    // What is said names the database that was asked for, not another.
    const refused = server({ refuseCreate: true });
    try {
      await expect(
        run([
          "--image",
          IMAGE,
          "--name",
          "Monthly Reports",
          "--database",
          "postgres",
        ]),
      ).rejects.toThrow(/neither was its database monthly-reports-db:/);
    } finally {
      refused.restore();
    }
    // A name with nothing a database can be named after still names one.
    expect(pluginDatabaseName("報告")).toBe("plugin-db");
    expect(pluginDatabaseParameters("mongodb", "報告")).toEqual({
      database: "plugin",
      username: "plugin",
    });
  });

  test("a reply that never came is not taken for a refusal: what was created is not known", async () => {
    const lost: Array<[string, () => Response, RegExp]> = [
      [
        "the connection closes",
        () => {
          throw new TypeError("The socket connection was closed unexpectedly");
        },
        /socket connection was closed/,
      ],
      ["a gateway gives up", () => problem(504, "Gateway Timeout"), /Gateway/],
      [
        // The server says itself what its clean-up left behind.
        "the clean-up failed",
        () => problem(500, "Could not remove managed service 9 (reports-db)"),
        /Could not remove managed service 9 \(reports-db\)/,
      ],
    ];
    for (const [, createAnswer, reason] of lost) {
      const api = server({ createAnswer });
      try {
        const error = (await run([
          "--image",
          IMAGE,
          "--database",
          "postgres",
        ]).catch((thrown: unknown) => thrown)) as PluginCommandError;
        expect(error).toBeInstanceOf(PluginCommandError);
        expect(error.message).toContain(
          "Whether the service reports and its database reports-db were created is not known",
        );
        expect(error.message).toMatch(reason);
        expect(error.message).not.toContain("neither was its database");
        // Where to look so that it is found: the list shows ten services
        // unless asked for more, one never deployed is the last, and a
        // long id is shortened there.
        expect(error.message).toContain(
          "look for the service with temps projects list --per-page 100 (one never deployed is listed last; past 100 services, go on with --page 2; --json gives a long id in full) and for the database with temps services list.",
        );
        // The server may not be done, and a list does not say what this
        // run made: the service is gone on with once the database is seen
        // linked to it.
        expect(error.message).toContain(
          "The server goes on creating after a reply is lost, so delete nothing on what a list shows now: wait a few minutes, then look",
        );
        expect(error.message).toContain(
          "Continue with --project <the service's id> once temps services projects --id <the database's id> lists the service",
        );
        // A service alone may still be getting its database, and a
        // database alone may be one that was there before, which the
        // server refused: neither is told to be deleted.
        expect(error.message).toContain(
          "A service that stays without a database is not deleted either: link one to it with temps services link --id <service-id> --project <the service's slug>, then continue.",
        );
        expect(error.message).toContain(
          "A reports-db that the service is not linked to may be older than this run, and the reason nothing was created: give the plugin's service another name with --name, or link that database with --database-service.",
        );
        expect(error.message).not.toMatch(
          /delete the service|has to be deleted|left over/,
        );
        // By its id: a name may not be the slug it was given, and a name
        // of digits is the id of another service.
        expect(error.message).not.toContain("--project reports");
        expect(error.exitCode).toBe(EXIT_OUTCOME_UNKNOWN);
      } finally {
        api.restore();
      }
    }

    // A reply that says nothing of what was made is not taken for a
    // service: nothing is deployed to what it does not name.
    for (const empty of [
      () => Response.json({}),
      // A number no service has as its id names none either.
      () => Response.json({ id: 1.5, name: "reports", slug: "reports" }),
      () => Response.json({ id: 2 ** 31, name: "reports", slug: "reports" }),
      () =>
        new Response("", {
          status: 200,
          headers: { "content-type": "application/json" },
        }),
    ]) {
      const api = server({ createAnswer: empty });
      try {
        const error = (await run([
          "--image",
          IMAGE,
          "--database",
          "postgres",
        ]).catch((thrown: unknown) => thrown)) as PluginCommandError;
        expect(error).toBeInstanceOf(PluginCommandError);
        expect(error.message).toContain(
          "Whether the service reports and its database reports-db were created is not known: the server's reply does not say what it created.",
        );
        expect(error.exitCode).toBe(EXIT_OUTCOME_UNKNOWN);
        expect(api.posts()).toEqual(["/projects"]);
      } finally {
        api.restore();
      }
    }

    // Without a database there is only the service to look for.
    const plain = server({ createAnswer: () => problem(502, "Bad Gateway") });
    try {
      const error = (await run(["--image", IMAGE]).catch(
        (thrown: unknown) => thrown,
      )) as PluginCommandError;
      expect(error.message).toContain(
        "Whether the service reports was created is not known",
      );
      expect(error.message).toContain(
        "delete nothing on what a list shows now: wait a few minutes, then look for it with temps projects list --per-page 100",
      );
      expect(error.message).toContain(
        "If it is there, continue with --project <its id>.",
      );
      expect(error.message).not.toContain("temps services list");
      expect(error.message).not.toContain("left over");
      expect(error.exitCode).toBe(EXIT_OUTCOME_UNKNOWN);
    } finally {
      plain.restore();
    }

    // A service is made before it is linked: one that is to be linked to a
    // database that exists is gone on with once that link is seen.
    const linking = server({
      services: [{ id: 3, name: "main-cluster", service_type: "postgres" }],
      createAnswer: () => problem(504, "Gateway Timeout"),
    });
    try {
      const error = (await run([
        "--image",
        IMAGE,
        "--database-service",
        "main-cluster",
      ]).catch((thrown: unknown) => thrown)) as PluginCommandError;
      expect(error.message).toContain(
        "If it is there, continue with --project <its id> once temps services projects --id 3 lists it: it is then linked to main-cluster. If it stays unlinked, link it with temps services link --id 3 --project <its slug>, then continue.",
      );
      expect(error.message).not.toMatch(/delet(e|ed) (the|it)/);
      expect(error.exitCode).toBe(EXIT_OUTCOME_UNKNOWN);
    } finally {
      linking.restore();
    }
  });

  test("a service that cannot be looked up says why, and only a missing one is called missing", async () => {
    const failures: Array<[() => Response, RegExp]> = [
      [
        () => problem(403, "Insufficient permissions"),
        /Insufficient permissions/,
      ],
      [() => problem(500, "The database is unavailable"), /unavailable/],
      [
        () => {
          throw new TypeError("Connection refused");
        },
        /Connection refused/,
      ],
    ];
    for (const [lookupAnswer, reason] of failures) {
      const api = server({ lookupAnswer });
      try {
        const error = (await run([
          "--image",
          IMAGE,
          "--database-service",
          "main-cluster",
        ]).catch((thrown: unknown) => thrown)) as Error;
        expect(error.message).toContain(
          "The service main-cluster could not be looked up, so nothing was created",
        );
        expect(error.message).toMatch(reason);
        expect(error.message).not.toContain("was found");
        expect(api.posts()).toEqual([]);
      } finally {
        api.restore();
      }
    }
  });

  test("an environment a new service does not have is refused before its database is made", async () => {
    const api = server({});
    try {
      await expect(
        run([
          "--image",
          IMAGE,
          "--database",
          "postgres",
          "--environment",
          "staging",
        ]),
      ).rejects.toThrow(/A new service has one environment, production/);
      expect(api.requests).toEqual([]);
    } finally {
      api.restore();
    }
  });

  test("what was created is said before the next step can fail", async () => {
    const api = server({ environmentsDown: true });
    try {
      await expect(
        run(["--image", IMAGE, "--database", "postgres"]),
      ).rejects.toThrow(
        /environments of the service reports could not be read/,
      );
      // The database runs and is linked: the run says so, not only the error.
      expect(api.printed()).toContain(
        "Created the service reports with the PostgreSQL database reports-db, linked to it.",
      );
    } finally {
      api.restore();
    }
  });

  test("MongoDB is created with the database and user the server requires", async () => {
    const api = server({});
    try {
      await run([
        "--image",
        IMAGE,
        "--name",
        "weekly-reports",
        "--database",
        "mongodb",
      ]);
      expect(created(api)).toMatchObject({
        managed_services: [
          {
            name: "weekly-reports-db",
            service_type: "mongodb",
            parameters: {
              database: "weekly_reports",
              username: "weekly_reports",
            },
          },
        ],
      });
    } finally {
      api.restore();
    }
    // The other engines choose theirs themselves: nothing is sent for them.
    for (const engine of ["postgres", "mariadb", "redis"] as const)
      expect(pluginDatabaseParameters(engine, "reports")).toBeUndefined();
  });

  /** What the command wrote to stderr while it ran. */
  async function warnings(fake: Fake, args: string[]): Promise<string> {
    const stderr = spyOn(console, "error").mockImplementation(() => {});
    const api = server(fake);
    try {
      await run(args);
      return stderr.mock.calls.map((call) => String(call[0])).join("\n");
    } finally {
      api.restore();
      stderr.mockRestore();
    }
  }

  test("an update of a plugin without a database says what it discards, before it is deployed", async () => {
    const warned = await warnings(
      { existing: true, lists: [[plugin({})], [waiting]] },
      ["--image", IMAGE, "--project", "reports"],
    );
    expect(warned).toContain(
      "Plugin reports has no database linked. Whatever it keeps in its container, outside a volume, does not survive this update.",
    );
    expect(warned).toContain(
      "temps services link --id <service-id> --project reports",
    );
  });

  test("an update of a plugin that has a database says nothing about its data", async () => {
    const warned = await warnings(
      {
        existing: true,
        lists: [
          [plugin({ own_storage: ["reports-db"] })],
          [{ ...waiting, own_storage: ["reports-db"] }],
        ],
        linked: [{ name: "reports-db", service_type: "postgres" }],
      },
      ["--image", IMAGE, "--project", "reports"],
    );
    expect(warned).toBe("");
  });

  test("a bucket linked to a plugin is not its database", async () => {
    const uploads = {
      existing: true,
      lists: [
        [plugin({ own_storage: ["uploads"] })],
        [{ ...waiting, own_storage: ["uploads"] }],
      ],
    };
    const warned = await warnings(
      { ...uploads, linked: [{ name: "uploads", service_type: "s3" }] },
      ["--image", IMAGE, "--project", "reports"],
    );
    expect(warned).toContain("Plugin reports has no database linked.");

    // Beside a database, it changes nothing.
    expect(
      await warnings(
        {
          ...uploads,
          linked: [
            { name: "uploads", service_type: "s3" },
            { name: "sessions", service_type: "redis" },
          ],
        },
        ["--image", IMAGE, "--project", "reports"],
      ),
    ).toBe("");
  });

  test("what is linked that cannot be read does not stop the update or guess at it", async () => {
    const fake: Fake = {
      existing: true,
      lists: [
        [plugin({ own_storage: ["uploads"] })],
        [{ ...waiting, own_storage: ["uploads"] }],
      ],
      linked: () => problem(503, "The database is unavailable"),
    };
    expect(
      await warnings(fake, ["--image", IMAGE, "--project", "reports"]),
    ).toBe("");
  });

  test("a plugin that is added for the first time is told nothing about an update", async () => {
    expect(await warnings({}, ["--image", IMAGE])).toBe("");
  });
});
