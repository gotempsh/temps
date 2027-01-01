// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import { existsSync } from "node:fs";
import { basename, resolve } from "node:path";
import type { Command } from "commander";
import {
  createProject,
  deployFromImage,
  getEnvironments,
  getProject,
  getProjectBySlug,
} from "../../api/sdk.gen.js";
import { requireAuth } from "../../config/store.js";
import { client, setupClient, getErrorMessage } from "../../lib/api-client.js";
import { watchDeployment } from "../../lib/deployment-watcher.jsx";
import { EXIT_FAILURE, EXIT_OUTCOME_UNKNOWN } from "../../utils/exit-status.js";
import { normalizeEnvironmentsResponse } from "../deploy/target.js";
import {
  checkImageExists,
  dockerBuild,
  uploadLocalImage,
} from "../deploy/deploy-local-image.js";
import { succeedSpinner } from "../../ui/spinner.js";
import {
  PLUGIN_DATA_DIR,
  keepPluginData,
  readPluginData,
  sentence,
} from "./data-volume.js";
import { PluginCommandError } from "./grants.js";
import type { PluginServicesResponse, ServicePlugin } from "./services.js";
import { updateLines } from "./updates.js";

/**
 * Replaced in tests: the real ones draw the deployment's progress and run
 * Docker on this machine.
 */
export const imageDeployment = {
  watch: watchDeployment,
  /** Whether the local Docker has this image. */
  exists: checkImageExists,
  build: dockerBuild,
  /** Export an image from the local Docker, upload it and start its deployment. */
  upload: uploadLocalImage,
};

/** How long a deployed update is looked for before the command says where to find it. */
const UPDATE_LOOKUPS = 10;

interface AddedServicePlugin {
  name: string;
  version: string;
  display_name?: string | null;
  project_id: number;
  environment_id: number;
}

interface PluginImageOptions {
  image?: string;
  localImage?: string;
  build?: boolean;
  dockerfile?: string;
  context?: string;
  project?: string;
  name?: string;
  environment?: string;
  port?: string;
  healthCheckPath?: string;
  timeout?: string;
  /** `false` with --no-data-volume. */
  dataVolume?: boolean;
}

/** The image reference as given, refusing what cannot be one. */
export function imageReference(
  value: string | undefined,
  option = "--image",
): string {
  const image = value?.trim() ?? "";
  if (image === "" || /\s/.test(image))
    throw new PluginCommandError(
      `Name the plugin's image with ${option}, for example ${option} registry.example.com/acme/reports:1.2.0.`,
    );
  return image;
}

/**
 * Where the plugin's image comes from: a registry the server pulls from, the
 * Docker on this machine, or a Dockerfile built here first.
 */
export type ImageSource =
  | { kind: "registry"; image: string }
  | { kind: "local"; image: string }
  | { kind: "build"; dockerfile: string; context: string };

/** The one source the options name, refusing none and more than one. */
export function imageSource(options: PluginImageOptions): ImageSource {
  const named = [
    options.image !== undefined,
    options.localImage !== undefined,
    options.build === true,
  ].filter(Boolean).length;
  if (named !== 1)
    throw new PluginCommandError(
      "Say where the plugin's image comes from with exactly one of: --image <image> (a registry the server pulls from), --local-image <image> (an image in your Docker) or --build (build the Dockerfile here).",
    );
  if (options.build) {
    const context = resolve(options.context ?? ".");
    const dockerfile = resolve(
      options.dockerfile ?? resolve(context, "Dockerfile"),
    );
    return { kind: "build", dockerfile, context };
  }
  if (options.dockerfile !== undefined || options.context !== undefined)
    throw new PluginCommandError(
      "--dockerfile and --context say what --build builds; pass --build with them.",
    );
  return options.localImage !== undefined
    ? {
        kind: "local",
        image: imageReference(options.localImage, "--local-image"),
      }
    : { kind: "registry", image: imageReference(options.image) };
}

/** Whether an image reference names exact content instead of a tag that can move. */
export function pinnedByDigest(image: string): boolean {
  return /@sha256:[0-9a-f]{64}$/.test(image);
}

/**
 * A service name for an image: the last part of its repository, without the
 * tag or digest. "registry.example.com/acme/reports:1.2.0" is "reports".
 */
export function serviceNameFor(image: string): string {
  const repository = image.replace(/@.*$/, "").replace(/:[^/:]*$/, "");
  const name = serviceSlug(repository.split("/").pop() ?? "");
  if (name === "")
    throw new PluginCommandError(
      `No service name can be taken from the image ${image}. Give one with --name.`,
    );
  return name;
}

function serviceSlug(value: string): string {
  return value
    .toLowerCase()
    .replace(/[^a-z0-9-]+/g, "-")
    .replace(/^-+|-+$/g, "");
}

/** The name of the service a source is deployed as, unless one is given. */
function defaultServiceName(source: ImageSource): string {
  if (source.kind !== "build") return serviceNameFor(source.image);
  const name = serviceSlug(basename(source.context));
  if (name === "")
    throw new PluginCommandError(
      `No service name can be taken from the directory ${source.context}. Give one with --name.`,
    );
  return name;
}

function port(value: string | undefined): number {
  if (value === undefined) return 8080;
  if (!/^[1-9][0-9]{0,4}$/.test(value) || Number(value) > 65535)
    throw new PluginCommandError(
      "--port is the port the plugin listens on, between 1 and 65535.",
    );
  return Number(value);
}

function healthCheckPath(value: string | undefined): string {
  const path = (value ?? "/health").trim();
  if (!path.startsWith("/"))
    throw new PluginCommandError(
      '--health-check-path must start with "/", for example /health.',
    );
  return path;
}

interface Service {
  id: number;
  name: string;
  slug: string;
}

/** The service named on the command line, or a new one made for the image. */
async function service(
  options: PluginImageOptions,
  defaultName: string,
): Promise<{ found: Service; created: boolean }> {
  if (options.project) {
    const result = /^\d+$/.test(options.project)
      ? await getProject({ client, path: { id: Number(options.project) } })
      : await getProjectBySlug({ client, path: { slug: options.project } });
    if (result.error || !result.data)
      throw new PluginCommandError(
        `No service ${options.project} was found. List services with temps projects list, or leave --project out to create one for the image.`,
      );
    return { found: result.data, created: false };
  }
  const name = options.name?.trim() || defaultName;
  // A plugin's image is never deployed over a service that merely shares
  // its name: that has to be asked for with --project.
  const existing = await getProjectBySlug({ client, path: { slug: name } });
  if (existing.data)
    throw new PluginCommandError(
      `A service named ${name} already exists. To deploy this image to it, pass --project ${name}; to create another service, pass --name.`,
    );
  const created = await createProject({
    client,
    body: {
      name,
      preset: "dockerfile",
      directory: "./",
      main_branch: "main",
      source_type: "docker_image",
      project_type: "docker",
      automatic_deploy: false,
      exposed_port: port(options.port),
    },
  });
  if (created.error || !created.data)
    throw new PluginCommandError(
      `The service ${name} could not be created: ${getErrorMessage(created.error)}`,
    );
  return { found: created.data, created: true };
}

async function environmentOf(
  found: Service,
  wanted: string,
): Promise<{ id: number; name: string }> {
  const { data, error } = await getEnvironments({
    client,
    path: { project_id: found.id },
  });
  if (error || !data)
    throw new PluginCommandError(
      `The environments of the service ${found.slug} could not be read: ${getErrorMessage(error)}`,
    );
  const environments = normalizeEnvironmentsResponse(data);
  const environment = environments.find((entry) => entry.name === wanted);
  if (!environment)
    throw new PluginCommandError(
      `The service ${found.slug} has no environment named ${wanted}. It has: ${environments.map((entry) => entry.name).join(", ") || "none"}.`,
    );
  return { id: environment.id, name: environment.name };
}

/** The image a source is deployed as, building it here first when asked to. */
async function builtImage(
  source: ImageSource,
  options: PluginImageOptions,
  defaultName: string,
): Promise<string> {
  if (source.kind !== "build") return source.image;
  const image = `${serviceSlug(options.project ?? "") || defaultName || "plugin"}:plugin-${Date.now()}`;
  console.log(`Building ${image} from ${source.dockerfile}.`);
  try {
    await imageDeployment.build({
      dockerfile: source.dockerfile,
      context: source.context,
      tag: image,
      buildArgs: [],
      onOutput: (line) => console.log(`  ${line.trimEnd()}`),
    });
  } catch (error) {
    throw new PluginCommandError(
      `The image could not be built, so nothing was created or deployed: ${getErrorMessage(error)}`,
    );
  }
  return image;
}

/** Have the server pull an image from its registry and deploy it. */
async function pulled(
  found: Service,
  environmentId: number,
  image: string,
  health: string,
): Promise<{ id: number }> {
  if (!pinnedByDigest(image))
    console.log(
      "This image is named by a tag, which can be moved to other content. Name it by digest (repository@sha256:...) to deploy exactly what you reviewed.",
    );
  const started = await deployFromImage({
    client,
    path: { project_id: found.id, environment_id: environmentId },
    body: { image_ref: image, health_check_path: health },
  });
  if (started.error || !started.data)
    throw new PluginCommandError(
      `The image could not be deployed to ${found.slug}: ${getErrorMessage(started.error)}`,
    );
  return started.data;
}

/** Upload an image from the Docker on this machine and deploy it. */
async function uploaded(
  found: Service,
  environmentId: number,
  image: string,
  health: string,
  timeoutSecs: number,
): Promise<{ id: number }> {
  const started = await imageDeployment.upload({
    imageName: image,
    projectId: found.id,
    environmentId,
    healthCheckPath: health,
    timeoutSecs,
  });
  if (!started)
    throw new PluginCommandError(
      `The image ${image} was not uploaded to ${found.slug}, so nothing was deployed or added as a plugin. Run this again with --project ${found.slug} once the reason above is fixed.`,
    );
  // The upload leaves its progress line running for whoever goes on from
  // there. Left running, it would write over the deployment's progress and
  // keep the command from ending once the plugin is added.
  succeedSpinner(`Image uploaded: deployment ${started.id} started`);
  return started;
}

/** How many plugins are asked for at a time: the most the server gives. */
const PLUGIN_PAGE_SIZE = 100;

/**
 * The plugin that runs as this service in this environment, when one does.
 *
 * A service may run one plugin in each of its environments, and the list
 * comes a page at a time: the environment is matched on every page before a
 * plugin is chosen, so the plugin of another environment is never taken for
 * this one's, and this one's is found wherever it sorts.
 */
async function pluginOf(
  found: Service,
  environmentId: number,
): Promise<ServicePlugin | undefined> {
  for (let page = 1; ; page++) {
    const result = await client.get<
      { 200: PluginServicesResponse },
      unknown,
      true
    >({
      url: "/x/plugins/services",
      query: { project_id: found.id, page, page_size: PLUGIN_PAGE_SIZE },
      throwOnError: true,
    });
    const plugin = result.data.plugins.find(
      (entry) =>
        entry.project_id === found.id && entry.environment_id === environmentId,
    );
    if (plugin) return plugin;
    // The last page: it is short, or the pages so far hold every match.
    if (
      result.data.plugins.length < PLUGIN_PAGE_SIZE ||
      page * PLUGIN_PAGE_SIZE >= (result.data.total ?? 0)
    )
      return undefined;
  }
}

/**
 * Set the service aside for a plugin before its image is deployed.
 *
 * From then on its deployment token opens nothing, so the plugin's code
 * never holds a token that works, not even between its first start and
 * being added. Asking again for the same service changes nothing.
 */
async function reserve(found: Service) {
  try {
    await client.post<{ 200: { project_id: number } }, unknown, true>({
      url: "/x/plugins/services/reserve",
      headers: { "Content-Type": "application/json" },
      body: { project_id: found.id },
      throwOnError: true,
    });
  } catch (error) {
    throw new PluginCommandError(
      `The service ${found.slug} could not be set aside for a plugin, so nothing was deployed: ${getErrorMessage(error)}. Run this again with --project ${found.slug} once that is fixed.`,
    );
  }
}

/**
 * Before the image is deployed: give the plugin a volume at its data
 * directory, so the files it stores there outlive its container, which every
 * update replaces. A volume attached later is mounted by the deployment
 * after it, so this cannot wait until the plugin is added.
 *
 * What is done is printed, and so is what this deployment still discards: a
 * plugin that had no volume loses what it stored so far, whatever is
 * attached now. Without the volume (--no-data-volume) that loss is said for
 * every update to come.
 */
async function dataVolumeFor(
  environmentId: number,
  existing: ServicePlugin | undefined,
  keep: boolean,
) {
  if (!keep) {
    if (!existing) {
      console.log(
        `No volume at ${PLUGIN_DATA_DIR} (--no-data-volume): every update of this plugin starts it with an empty data directory.`,
      );
      return;
    }
    // Only read: whoever may not read volumes is told nothing about them.
    const state = await readPluginData(environmentId).catch(() => undefined);
    if (state === "lost")
      console.log(
        `Plugin ${existing.name} has no volume at ${PLUGIN_DATA_DIR}: this update discards the files it stored there. Leave --no-data-volume out to give it one.`,
      );
    return;
  }
  let kept: Awaited<ReturnType<typeof keepPluginData>>;
  try {
    kept = await keepPluginData(environmentId);
  } catch (error) {
    throw new PluginCommandError(
      `The volume for the plugin's files could not be set up, so nothing was deployed: ${sentence(getErrorMessage(error))} Fix that, or pass --no-data-volume to ${existing ? "deploy the update" : "add the plugin"} without one.`,
    );
  }
  if (kept.changed === "attached") {
    console.log(
      `Attached the volume ${kept.volume.name} at ${PLUGIN_DATA_DIR}: the files the plugin stores there outlive its updates.`,
    );
    if (existing)
      console.log(
        `Plugin ${existing.name} had no volume until now, so this update still discards the files it stored so far.`,
      );
  } else if (kept.changed === "mountable") {
    console.log(
      `The volume ${kept.volume.name} was attached at ${PLUGIN_DATA_DIR} but not mounted: the environment's deployments mount volumes now.`,
    );
  }
}

/**
 * Deploy an image as a service and make that service a plugin; for a service
 * that already is one, deploy the image as its update, which waits.
 */
async function addFromImage(options: PluginImageOptions) {
  const source = imageSource(options);
  const health = healthCheckPath(options.healthCheckPath);
  // Digits only: `1m` or `1.5` would otherwise be read as one second, and
  // the deployment given up on right after it was started.
  const rawTimeout = (options.timeout ?? "300").trim();
  const timeoutSecs = /^[0-9]{1,6}$/.test(rawTimeout) ? Number(rawTimeout) : 0;
  if (timeoutSecs < 1)
    throw new PluginCommandError(
      "--timeout is a whole number of seconds, like 300.",
    );
  // Refused before anything is created: a service is never left behind for
  // an image that is not there.
  const defaultName = options.project ? "" : defaultServiceName(source);
  if (source.kind === "build" && !existsSync(source.dockerfile))
    throw new PluginCommandError(
      `No Dockerfile at ${source.dockerfile}. Run this in the plugin's directory, or name it with --dockerfile and --context.`,
    );
  await requireAuth();
  await setupClient();
  // The service this run set aside for a plugin, until the plugin is added.
  let setAside: Service | undefined;
  try {
    if (
      source.kind === "local" &&
      !(await imageDeployment.exists(source.image))
    )
      throw new PluginCommandError(
        `Your Docker has no image ${source.image}. List what it has with docker images, build the plugin here with --build, or name a registry image with --image.`,
      );
    const image = await builtImage(source, options, defaultName);
    const { found, created } = await service(options, defaultName);
    const environment = await environmentOf(
      found,
      options.environment ?? "production",
    );
    if (created) console.log(`Created the service ${found.slug}.`);
    const bound = () => pluginOf(found, environment.id);
    const existing = created ? undefined : await bound();
    // A service that is a plugin already has no working token. Any other is
    // set aside before the image first runs in it.
    if (!existing) {
      await reserve(found);
      setAside = found;
    }
    await dataVolumeFor(environment.id, existing, options.dataVolume !== false);
    const deployment =
      source.kind === "registry"
        ? await pulled(found, environment.id, image, health)
        : await uploaded(found, environment.id, image, health, timeoutSecs);
    const deployed = await imageDeployment.watch({
      projectId: found.id,
      deploymentId: deployment.id,
      timeoutSecs,
      projectName: found.slug,
      plugin: true,
    });
    if (deployed.statusUnknown)
      throw new PluginCommandError(
        `Deployment ${deployment.id} of ${found.slug} was started, but its status could not be read${deployed.error ? `: ${deployed.error}` : ""}. Nothing was added as a plugin. Once the deployment is live, run this again with --project ${found.slug}.`,
        EXIT_OUTCOME_UNKNOWN,
      );
    if (!deployed.success)
      throw new PluginCommandError(
        `Deployment ${deployment.id} of ${found.slug} did not become live${deployed.error ? `: ${deployed.error}` : ""}. Nothing was added as a plugin. See temps deployments logs, fix the image and run this again with --project ${found.slug}.`,
      );

    if (!existing) {
      const added = await client.post<
        { 201: AddedServicePlugin },
        unknown,
        true
      >({
        url: "/x/plugins/services",
        headers: { "Content-Type": "application/json" },
        // The deployment that was watched: if another one became current
        // meanwhile, the server adds nothing instead of pinning that one.
        body: {
          project_id: found.id,
          environment_id: environment.id,
          deployment_id: deployment.id,
        },
        throwOnError: true,
      });
      console.log(
        `Plugin ${added.data.name} (version ${added.data.version}) was added from ${image} and is pinned to deployment ${deployment.id}.`,
      );
      console.log(
        `It has no permissions yet. See what it asks for with temps plugin grants get ${added.data.name}.`,
      );
      setAside = undefined;
      return;
    }

    // The service already is a plugin: the image is an update, and an
    // update never runs as the plugin until it is approved.
    for (let lookup = 0; lookup < UPDATE_LOOKUPS; lookup++) {
      const plugin = await bound();
      if (plugin?.pending_update?.deployment_id === deployment.id) {
        for (const line of updateLines(plugin)) console.log(line);
        return;
      }
      await new Promise((resolve) =>
        setTimeout(resolve, lookup === 0 ? 0 : 1000),
      );
    }
    console.log(
      `Deployment ${deployment.id} is live. Plugin ${existing.name} stays on the build that was approved until you approve this one: temps plugin update ${existing.name}`,
    );
  } catch (error) {
    const message = getErrorMessage(error);
    // A service that was set aside and did not become a plugin keeps
    // refusing its deployment tokens: say so, and how that is undone.
    throw new PluginCommandError(
      setAside
        ? `${message}\nThe service ${setAside.slug} stays set aside for a plugin, so the API refuses its deployment tokens. Run this again with --project ${setAside.slug}, or give the service back with temps plugin release-service --project ${setAside.id}.`
        : message,
      error instanceof PluginCommandError ? error.exitCode : EXIT_FAILURE,
    );
  }
}

export function registerPluginImageCommands(plugin: Command) {
  plugin
    .command("add")
    .description(
      "Deploy a plugin's image as a service and add it as a plugin, in one step; for a plugin that is already added, deploy the image as an update that waits for approval. The image comes from a registry (--image), from your Docker (--local-image) or from a Dockerfile built here (--build). The plugin is given a volume at /data before its image runs, so the files it stores there outlive its updates (--no-data-volume leaves it out)",
    )
    .option(
      "--image <image>",
      "Image of the plugin in a registry the server pulls from, by digest or tag (e.g. registry.example.com/acme/reports:1.2.0)",
    )
    .option(
      "--local-image <image>",
      "Image of the plugin in your Docker; it is uploaded to the server, no registry needed",
    )
    .option(
      "--build",
      "Build the plugin's Dockerfile here, then upload the image to the server",
    )
    .option(
      "--dockerfile <path>",
      "Dockerfile that --build builds (default: Dockerfile in the context)",
    )
    .option(
      "--context <path>",
      "Directory that --build builds from (default: the current directory)",
    )
    .option(
      "-p, --project <project>",
      "Slug or id of an existing service to deploy the image to; without it a new service is created",
    )
    .option(
      "--name <name>",
      "Name of the service to create (default: taken from the image, or from the directory that is built)",
    )
    .option("-e, --environment <env>", "Environment name", "production")
    .option(
      "--port <port>",
      "Port the plugin listens on, for a service that is created",
      "8080",
    )
    .option(
      "--health-check-path <path>",
      "Path the deployment is checked on; a plugin answers /health unless its manifest says otherwise",
      "/health",
    )
    .option(
      "--timeout <seconds>",
      "Seconds to wait for the deployment to be live",
      "300",
    )
    .option(
      "--no-data-volume",
      "Do not give the plugin a volume at /data; without one, every update starts the plugin with an empty data directory",
    )
    .action(addFromImage);
}
