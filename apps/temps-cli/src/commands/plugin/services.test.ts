// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import { expect, spyOn, test } from "bun:test";
import { Command } from "commander";
import { config, credentials } from "../../config/store.js";
import { registerPluginServiceCommands, serviceId } from "./services.js";

test("a service or environment is named by a positive numeric id", () => {
  expect(serviceId("7", "service")).toBe(7);
  for (const value of [undefined, "", "0", "-1", "reports", "1.5", "7 "])
    expect(() => serviceId(value, "service")).toThrow(/numeric id/);
});

test("listing, adding and removing plugins are discoverable CLI commands", () => {
  const command = new Command("plugin");
  registerPluginServiceCommands(command);
  expect(command.commands.map((c) => c.name())).toEqual([
    "services",
    "reserve-service",
    "release-service",
    "add-service",
    "remove",
  ]);
  expect(command.commands[0]?.description()).toContain("no longer run");
  const list = command.commands[0]?.helpInformation() ?? "";
  for (const option of ["--page <page>", "--page-size <size>", "--name <name>"])
    expect(list).toContain(option);
  expect(command.commands[1]?.description()).toContain(
    "deployment token opens nothing",
  );
  expect(command.commands[2]?.description()).toContain(
    "its deployment tokens work again",
  );
  expect(command.commands[4]?.description()).toContain(
    "the files it stored are kept",
  );
  const help = command.commands[3]?.helpInformation() ?? "";
  expect(help).toContain("--project <id>");
  expect(help).toContain("--environment <id>");
  expect(help).toContain("no permissions");
});

test("service plugin commands use the shared authenticated client", async () => {
  const apiKey = spyOn(credentials, "getApiKey").mockResolvedValue("test-key");
  const apiUrl = spyOn(config, "get").mockImplementation(
    () => "https://temps.invalid" as never,
  );
  const requests: Array<{
    url: string;
    method: string;
    headers: Headers;
    body: unknown;
  }> = [];
  const fetch = spyOn(globalThis, "fetch").mockImplementation((async (
    input,
    init,
  ) => {
    const request = new Request(input, init);
    requests.push({
      url: request.url,
      method: request.method,
      headers: request.headers,
      body: request.method === "POST" ? await request.json() : null,
    });
    if (request.url.endsWith("/x/plugins/services/reserve"))
      return Response.json({
        project_id: 7,
        message: "Service 7 is set aside for a plugin",
      });
    if (request.url.endsWith("/x/plugins/services/release"))
      return Response.json({
        project_id: 7,
        message: "Service 7 is no longer set aside for a plugin",
      });
    return request.method === "POST"
      ? Response.json(
          {
            name: "reports",
            version: "1.0.0",
            project_id: 7,
            environment_id: 9,
          },
          { status: 201 },
        )
      : Response.json({
          configured: true,
          plugins: [],
          total: 0,
          page: 1,
          page_size: 20,
          retired: [],
        });
  }) as typeof globalThis.fetch);
  const log = spyOn(console, "log").mockImplementation(() => {});
  try {
    const command = new Command("plugin");
    registerPluginServiceCommands(command);
    await command.parseAsync(["services"], { from: "user" });
    await command.parseAsync(
      ["add-service", "--project", "7", "--environment", "9"],
      { from: "user" },
    );

    expect(requests.map(({ url, method }) => [method, url])).toEqual([
      ["GET", "https://temps.invalid/api/x/plugins/services"],
      ["POST", "https://temps.invalid/api/x/plugins/services"],
    ]);
    expect(requests[1]?.headers.get("Authorization")).toBe("Bearer test-key");
    expect(requests[1]?.body).toEqual({ project_id: 7, environment_id: 9 });
    expect(log.mock.calls.at(-1)?.[0]).toContain('"name": "reports"');

    // The list comes a page at a time; a page, its size and one plugin can
    // be asked for.
    await command.parseAsync(
      ["services", "--page", "2", "--page-size", "50", "--name", "reports"],
      { from: "user" },
    );
    expect(requests[2]?.url).toBe(
      "https://temps.invalid/api/x/plugins/services?page=2&page_size=50&name=reports",
    );
    expect(log.mock.calls.at(-1)?.[0]).toContain('"total": 0');

    await command.parseAsync(["reserve-service", "--project", "7"], {
      from: "user",
    });
    expect([requests[3]?.method, requests[3]?.url]).toEqual([
      "POST",
      "https://temps.invalid/api/x/plugins/services/reserve",
    ]);
    expect(requests[3]?.body).toEqual({ project_id: 7 });
    expect(log.mock.calls.at(-1)?.[0]).toBe(
      "Service 7 is set aside for a plugin",
    );

    // A service whose plugin was not added in the end is given back.
    await command.parseAsync(["release-service", "--project", "7"], {
      from: "user",
    });
    expect([requests[4]?.method, requests[4]?.url]).toEqual([
      "POST",
      "https://temps.invalid/api/x/plugins/services/release",
    ]);
    expect(requests[4]?.body).toEqual({ project_id: 7 });
    expect(log.mock.calls.at(-1)?.[0]).toBe(
      "Service 7 is no longer set aside for a plugin",
    );
  } finally {
    log.mockRestore();
    fetch.mockRestore();
    apiUrl.mockRestore();
    apiKey.mockRestore();
  }
});

test("a refusal reports the server's reason and an invalid id never calls the server", async () => {
  const apiKey = spyOn(credentials, "getApiKey").mockResolvedValue("test-key");
  const apiUrl = spyOn(config, "get").mockImplementation(
    () => "https://temps.invalid" as never,
  );
  let calls = 0;
  const fetch = spyOn(globalThis, "fetch").mockImplementation((async () => {
    calls += 1;
    return new Response(
      JSON.stringify({
        title: "Service Is Not A Plugin",
        detail: "Service 'web' is not a plugin: it does not answer",
      }),
      { status: 400, headers: { "content-type": "application/problem+json" } },
    );
  }) as unknown as typeof globalThis.fetch);
  try {
    const command = new Command("plugin");
    command.exitOverride();
    registerPluginServiceCommands(command);
    await expect(
      command.parseAsync(
        ["add-service", "--project", "web", "--environment", "9"],
        { from: "user" },
      ),
    ).rejects.toThrow(/numeric id/);
    for (const paging of [
      ["--page", "0"],
      ["--page-size", "101"],
      ["--page-size", "many"],
    ])
      await expect(
        command.parseAsync(["services", ...paging], { from: "user" }),
      ).rejects.toThrow(/whole number between 1 and/);
    await expect(
      command.parseAsync(["reserve-service", "--project", "web"], {
        from: "user",
      }),
    ).rejects.toThrow(/numeric id/);
    expect(calls).toBe(0);
    await expect(
      command.parseAsync(
        ["add-service", "--project", "7", "--environment", "9"],
        { from: "user" },
      ),
    ).rejects.toThrow(/is not a plugin/);
    expect(calls).toBe(1);
  } finally {
    fetch.mockRestore();
    apiUrl.mockRestore();
    apiKey.mockRestore();
  }
});

test("a plugin that no longer runs is listed with the reason and can be removed", async () => {
  const apiKey = spyOn(credentials, "getApiKey").mockResolvedValue("test-key");
  const apiUrl = spyOn(config, "get").mockImplementation(
    () => "https://temps.invalid" as never,
  );
  const reason =
    "This plugin was installed as an executable, and plugins now run only as Temps services.";
  const requests: Array<[string, string]> = [];
  const fetch = spyOn(globalThis, "fetch").mockImplementation((async (
    input,
    init,
  ) => {
    const request = new Request(input, init);
    requests.push([request.method, request.url]);
    return request.method === "POST"
      ? Response.json({
          name: "reports",
          message:
            "Plugin 'reports' was removed; its service and the files it stored were kept",
        })
      : Response.json({
          configured: true,
          plugins: [],
          retired: [{ name: "reports", version: "1.2.0", reason }],
        });
  }) as typeof globalThis.fetch);
  const log = spyOn(console, "log").mockImplementation(() => {});
  try {
    const command = new Command("plugin");
    registerPluginServiceCommands(command);
    await command.parseAsync(["services"], { from: "user" });
    expect(log.mock.calls.at(-1)?.[0]).toContain(reason);
    expect(log.mock.calls.at(-1)?.[0]).toContain('"version": "1.2.0"');

    await command.parseAsync(["remove", "reports"], { from: "user" });
    expect(requests).toEqual([
      ["GET", "https://temps.invalid/api/x/plugins/services"],
      ["POST", "https://temps.invalid/api/x/plugins/reports/uninstall"],
    ]);
    expect(log.mock.calls.at(-1)?.[0]).toContain(
      "the files it stored were kept",
    );
  } finally {
    log.mockRestore();
    fetch.mockRestore();
    apiUrl.mockRestore();
    apiKey.mockRestore();
  }
});

test("removing a plugin reports a refusal and never sends an unsafe name", async () => {
  const apiKey = spyOn(credentials, "getApiKey").mockResolvedValue("test-key");
  const apiUrl = spyOn(config, "get").mockImplementation(
    () => "https://temps.invalid" as never,
  );
  let calls = 0;
  const fetch = spyOn(globalThis, "fetch").mockImplementation((async () => {
    calls += 1;
    return new Response(
      JSON.stringify({
        title: "Plugin Not Installed",
        detail: "Plugin 'reports' is not installed",
      }),
      { status: 404, headers: { "content-type": "application/problem+json" } },
    );
  }) as unknown as typeof globalThis.fetch);
  try {
    const command = new Command("plugin");
    command.exitOverride();
    registerPluginServiceCommands(command);
    await expect(
      command.parseAsync(["remove", "../reload"], { from: "user" }),
    ).rejects.toThrow(/plugin name/);
    expect(calls).toBe(0);
    await expect(
      command.parseAsync(["remove", "reports"], { from: "user" }),
    ).rejects.toThrow(/is not installed/);
    expect(calls).toBe(1);
  } finally {
    fetch.mockRestore();
    apiUrl.mockRestore();
    apiKey.mockRestore();
  }
});
