// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import { afterEach, expect, spyOn, test } from "bun:test";
import { config, credentials } from "../../config/store.js";
import { setupClient } from "../../lib/api-client.js";
import {
  keepPluginData,
  pluginDataState,
  readPluginData,
} from "./data-volume.js";

interface Volume {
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

const volume = (
  id: number,
  name: string,
  mountPath?: string,
  extra: Partial<Volume> = {},
): Volume => ({
  id,
  name,
  environment_id: 9,
  backing: "named",
  retain_on_delete: true,
  node_id: null,
  attachment: mountPath ? { mount_path: mountPath, read_only: false } : null,
  created_at: "2026-01-01T00:00:00Z",
  updated_at: "2026-01-01T00:00:00Z",
  ...extra,
});

let restore = () => {};
afterEach(() => restore());

/** The volumes of environment 9, answering as the server does. */
async function environment({
  volumes = [] as Volume[],
  mode = "legacy",
  replicas = 1,
  refuse = [] as string[],
} = {}) {
  const writes: string[] = [];
  const apiKey = spyOn(credentials, "getApiKey").mockResolvedValue("test-key");
  const apiUrl = spyOn(config, "get").mockImplementation(
    () => "https://temps.invalid" as never,
  );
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
    const path = new URL(request.url).pathname
      .replace(/^\/api/, "")
      .replace("/internal/environments/9", "");
    const route = `${request.method} ${path}`;
    const body =
      request.method === "GET" ? null : await request.json().catch(() => null);
    if (request.method !== "GET") writes.push(route);
    if (refuse.includes(route)) return problem(503, `${route} is unavailable.`);
    if (route === "GET /volumes")
      return Response.json({
        volumes,
        total: volumes.length,
        page: 1,
        page_size: 100,
      });
    if (route === "GET /volumes/status") {
      const attached = volumes.filter((entry) => entry.attachment).length;
      // Replicas with volumes run only on the control plane, node 0.
      const node = volumes.find(
        (entry) => entry.attachment && entry.node_id !== null,
      )?.node_id;
      const reason =
        mode !== "enforce"
          ? `Environment 9 has workload_mode '${mode}'.`
          : replicas !== 1
            ? `Environment 9 runs ${replicas} replicas.`
            : node != null && node !== 0
              ? `A volume of environment 9 lives on node ${node}`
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
      const created = volume(
        volumes.length + 1,
        (body as { name: string }).name,
      );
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
    if (request.method === "PUT")
      held.attachment = body as Volume["attachment"];
    else if (attachment) held.attachment = null;
    else volumes.splice(volumes.indexOf(held), 1);
    return Response.json(
      attachment ? held : { volume: held, backing_removed: false },
    );
  }) as typeof globalThis.fetch);
  restore = () => {
    fetch.mockRestore();
    apiUrl.mockRestore();
    apiKey.mockRestore();
    restore = () => {};
  };
  await setupClient();
  return { volumes, writes, mode: () => mode };
}

test("files are kept only by a writable volume at the data directory that deployments mount", () => {
  const status = {
    environment_id: 9,
    workload_mode: "enforce" as const,
    replicas: 1,
    attached: 1,
    active: true,
  };
  const state = (volumes: Volume[], active = true) =>
    pluginDataState({ volumes, status: { ...status, active } });
  expect(state([])).toBe("lost");
  expect(state([volume(1, "cache", "/var/cache")])).toBe("lost");
  expect(state([volume(1, "data")])).toBe("lost");
  expect(
    state([
      volume(1, "data", undefined, {
        attachment: { mount_path: "/data", read_only: true },
      }),
    ]),
  ).toBe("lost");
  // A volume is given a node by the first deployment that mounts it.
  expect(state([volume(1, "data", "/data")])).toBe("next");
  expect(state([volume(1, "data", "/data", { node_id: 0 })])).toBe("kept");
  expect(state([volume(1, "data", "/data", { node_id: 0 })], false)).toBe(
    "blocked",
  );
});

test("an environment without a volume gets one, attached last", async () => {
  const temps = await environment();
  expect(await readPluginData(9)).toBe("lost");

  const kept = await keepPluginData(9);
  expect(kept.changed).toBe("attached");
  expect(kept.volume).toMatchObject({
    name: "data",
    attachment: { mount_path: "/data", read_only: false },
  });
  // A deployment fails while a volume is attached that it cannot mount, so
  // the environment can mount volumes before one is attached.
  expect(temps.writes).toEqual([
    "POST /volumes",
    "PUT /workload-mode",
    "PUT /volumes/1/attachment",
  ]);
  expect(await readPluginData(9)).toBe("next");

  // Asked again, nothing is changed.
  expect((await keepPluginData(9)).changed).toBeNull();
  expect(temps.writes).toHaveLength(3);
});

test("a detached volume with the name is attached instead of a second one being made", async () => {
  const temps = await environment({
    mode: "enforce",
    volumes: [volume(4, "data")],
  });
  expect((await keepPluginData(9)).volume.id).toBe(4);
  expect(temps.writes).toEqual(["PUT /volumes/4/attachment"]);
});

test("a volume that is attached and not mounted only needs the environment to mount volumes", async () => {
  const temps = await environment({ volumes: [volume(4, "data", "/data")] });
  expect(await readPluginData(9)).toBe("blocked");
  expect((await keepPluginData(9)).changed).toBe("mountable");
  expect(temps.writes).toEqual(["PUT /workload-mode"]);
  expect(temps.mode()).toBe("enforce");
});

test("an environment with more than one replica is refused before anything is changed", async () => {
  const temps = await environment({ replicas: 2 });
  await expect(keepPluginData(9)).rejects.toThrow(
    "The environment runs 2 replicas, and a volume is mounted by one replica only. Set its replicas to 1.",
  );
  expect(temps.writes).toEqual([]);
});

test("a volume that would not be mounted after all is taken back, in reverse, with the reason", async () => {
  // Known only once it is attached: its data lives on another node.
  const temps = await environment({
    volumes: [volume(4, "data", undefined, { node_id: 3 })],
  });
  await expect(keepPluginData(9)).rejects.toThrow(
    /^A volume of environment 9 lives on node 3$/,
  );
  expect(temps.writes).toEqual([
    "PUT /workload-mode",
    "PUT /volumes/4/attachment",
    "DELETE /volumes/4/attachment",
    "PUT /workload-mode",
  ]);
  // The volume was there before: it is detached again, not deleted.
  expect(temps.volumes).toMatchObject([{ id: 4, attachment: null }]);
  expect(temps.mode()).toBe("legacy");
});

test("a volume this call created is deleted again when a later step is refused", async () => {
  const temps = await environment({ refuse: ["PUT /workload-mode"] });
  await expect(keepPluginData(9)).rejects.toThrow(
    "PUT /workload-mode is unavailable.",
  );
  expect(temps.writes).toEqual([
    "POST /volumes",
    "PUT /workload-mode",
    "DELETE /volumes/1",
  ]);
  expect(temps.volumes).toEqual([]);
});

test("a refused step undoes the ones before it", async () => {
  const temps = await environment({ refuse: ["PUT /volumes/1/attachment"] });
  await expect(keepPluginData(9)).rejects.toThrow(
    "PUT /volumes/1/attachment is unavailable.",
  );
  expect(temps.volumes).toEqual([]);
  expect(temps.mode()).toBe("legacy");
});

test("what could not be put back is said, so no deployment fails by surprise", async () => {
  const temps = await environment({
    volumes: [volume(4, "data", undefined, { node_id: 3 })],
    refuse: ["DELETE /volumes/4/attachment"],
  });
  await expect(keepPluginData(9)).rejects.toThrow(
    /lives on node 3\. Putting back what was changed failed as well: check the environment's volumes/,
  );
  // The rest is still put back.
  expect(temps.mode()).toBe("legacy");
});

test("a volume in the way is named instead of being moved", async () => {
  const readOnly = await environment({
    volumes: [
      volume(4, "shared", undefined, {
        attachment: { mount_path: "/data", read_only: true },
      }),
    ],
  });
  await expect(keepPluginData(9)).rejects.toThrow(
    /The volume shared is attached read-only at \/data/,
  );
  expect(readOnly.writes).toEqual([]);
  restore();

  const named = await environment({ volumes: [volume(4, "data", "/srv")] });
  await expect(keepPluginData(9)).rejects.toThrow(
    /The volume data is attached at \/srv/,
  );
  expect(named.writes).toEqual([]);
});
