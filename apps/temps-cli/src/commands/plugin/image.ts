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
  getService,
  getServiceBySlug,
  listProjectServices,
  updateProjectDeploymentConfig,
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
  database?: string;
  databaseService?: string;
}

/** The engines a plugin can be given a database of, and how each is written. */
const DATABASE_ENGINES = {
  postgres: "PostgreSQL",
  mariadb: "MariaDB",
  mongodb: "MongoDB",
  redis: "Redis",
} as const;

type DatabaseEngine = keyof typeof DATABASE_ENGINES;

/**
 * Where the plugin keeps its data: a managed service created with the
 * plugin's service, or one that exists, which the plugin's service is linked
 * to. Its container is replaced by every update, so nothing kept there
 * survives one.
 */
type PluginDatabase =
  | { kind: "none" }
  | { kind: "new"; engine: DatabaseEngine }
  | { kind: "existing"; id: number; name: string };

/**
 * The name of the managed service created for a plugin's service. A service
 * may be named with spaces and capitals; a managed service names containers
 * and volumes, so it is named after the service in the characters those take.
 */
export function pluginDatabaseName(serviceName: string): string {
  return `${serviceSlug(serviceName) || "plugin"}-db`;
}

/**
 * What the server cannot create an engine without. It chooses the database
 * name and user of the others itself; MongoDB is refused without both. They
 * are named after the plugin's service, with no character a name cannot have.
 */
export function pluginDatabaseParameters(
  engine: DatabaseEngine,
  serviceName: string,
): Record<string, string> | undefined {
  if (engine !== "mongodb") return undefined;
  const named = (serviceSlug(serviceName) || "plugin").replace(/-+/g, "_");
  return { database: named, username: named };
}

/**
 * What the database options ask for, refusing what cannot be done before
 * anything is created. A database is set up with a new service, in the
 * request that creates it: an existing service is not changed from here.
 */
export function databaseOption(
  options: PluginImageOptions,
):
  | { kind: "none" }
  | { kind: "new"; engine: DatabaseEngine }
  | { kind: "existing"; service: string } {
  const engine = options.database?.trim().toLowerCase();
  const existing = options.databaseService?.trim();
  if (engine === undefined && existing === undefined) return { kind: "none" };
  if (engine !== undefined && existing !== undefined)
    throw new PluginCommandError(
      "Give the plugin one database: --database <engine> creates one, --database-service <service> links one that exists.",
    );
  if (options.project) {
    // The link command takes a slug: an id given here is not one.
    const slug = /^\d+$/.test(options.project.trim())
      ? "<project-slug>"
      : options.project;
    throw new PluginCommandError(
      `${engine !== undefined ? "--database" : "--database-service"} sets a database up with a new service, and ${options.project} exists. Link one to it with temps services link --id <service-id> --project ${slug}, then run this again without the option.`,
    );
  }
  if (existing !== undefined) {
    if (existing === "")
      throw new PluginCommandError(
        "Name the service to link with --database-service: its id or slug, from temps services list.",
      );
    return { kind: "existing", service: existing };
  }
  if (!engine || !(engine in DATABASE_ENGINES))
    throw new PluginCommandError(
      `--database is one of ${Object.keys(DATABASE_ENGINES).join(", ")}. To link a service that exists, use --database-service.`,
    );
  return { kind: "new", engine: engine as DatabaseEngine };
}

/** The largest id the server gives: its ids are 32-bit. */
const MAX_SERVICE_ID = 2 ** 31 - 1;

/** Whether a value is an id the server can have given. */
function isId(value: unknown): value is number {
  return (
    typeof value === "number" &&
    Number.isInteger(value) &&
    value >= 1 &&
    value <= MAX_SERVICE_ID
  );
}

/** A managed service as it is looked up, or why it was not found. */
type Lookup =
  | { found: { id: number; name: string; service_type: string } }
  | { found?: undefined; missing: boolean; reason: string };

function looked(result: {
  data?: { service: { id: number; name: string; service_type: string } };
  error?: unknown;
  response?: Response;
}): Lookup {
  const found = result.data?.service;
  if (!result.error && found) return { found };
  // Only "not found" means it is not there: a refusal or a failure says why
  // the service could not be looked at.
  return {
    missing: result.response?.status === 404,
    reason: getErrorMessage(result.error),
  };
}

/**
 * The service the option names. A slug may be all digits, and so may be the
 * id of another service: a number is looked up as both, and is refused when
 * it names two services, before one of them is linked in place of the other.
 */
async function namedService(
  service: string,
): Promise<{ id: number; name: string; service_type: string }> {
  const bySlug = () =>
    getServiceBySlug({ client, path: { slug: service } }).then(looked);
  // An id the server cannot have is refused as a bad request, which is not
  // a word about the slug: such a number is only a slug.
  const lookups =
    /^\d+$/.test(service) && Number(service) <= MAX_SERVICE_ID
      ? await Promise.all([
          getService({ client, path: { id: Number(service) } }).then(looked),
          bySlug(),
        ])
      : [await bySlug()];
  const failed = lookups.find((lookup) => !lookup.found && !lookup.missing);
  if (failed && !failed.found)
    throw new PluginCommandError(
      `The service ${service} could not be looked up, so nothing was created: ${failed.reason}`,
    );
  const [first, second] = lookups.flatMap((lookup) =>
    lookup.found ? [lookup.found] : [],
  );
  if (!first)
    throw new PluginCommandError(
      `No service ${service} was found, so nothing was created. List services with temps services list.`,
    );
  if (second && second.id !== first.id)
    throw new PluginCommandError(
      `${service} is the id of the service ${first.name} and the slug of the service ${second.name} (id ${second.id}), so it does not say which to link. Nothing was created. Link ${second.name} with --database-service ${second.id}, or ${first.name} by its slug.`,
    );
  return first;
}

/** The existing service a plugin is linked to, by id or slug. */
async function existingDatabase(
  service: string,
): Promise<{ kind: "existing"; id: number; name: string }> {
  const found = await namedService(service);
  if (!(found.service_type in DATABASE_ENGINES))
    throw new PluginCommandError(
      `The service ${found.name} is ${found.service_type}, not a database a plugin is linked to (${Object.keys(DATABASE_ENGINES).join(", ")}). Nothing was created.`,
    );
  return { kind: "existing", id: found.id, name: found.name };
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

/** The port a service is created with unless another is given. */
const DEFAULT_PORT = 8080;

function port(value: string | undefined): number {
  if (value === undefined) return DEFAULT_PORT;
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

/** What was created, with where the plugin keeps its data. */
function createdLine(found: Service, database: PluginDatabase): string {
  if (database.kind === "new")
    return `Created the service ${found.slug} with the ${DATABASE_ENGINES[database.engine]} database ${pluginDatabaseName(found.name)}, linked to it.`;
  if (database.kind === "existing")
    return `Created the service ${found.slug}, linked to the service ${database.name}.`;
  return `Created the service ${found.slug}. It has no database: what the plugin keeps in its container is discarded by every update. A plugin that stores data gets one with --database <engine>.`;
}

/** The service named on the command line, or a new one made for the image. */
async function service(
  options: PluginImageOptions,
  defaultName: string,
  database: PluginDatabase,
): Promise<{ found: Service; created: boolean }> {
  if (options.project) {
    const result = /^\d+$/.test(options.project)
      ? await getProject({ client, path: { id: Number(options.project) } })
      : await getProjectBySlug({ client, path: { slug: options.project } });
    if (result.error || !result.data)
      throw new PluginCommandError(
        `No service ${options.project} was found. List services with temps projects list, or leave --project out to create one for the image.`,
      );
    // An id is one service on one server. A command made for a service
    // says its name, so that run against another server, where the id is
    // another service, it changes nothing there.
    const expected = options.name?.trim();
    if (expected && result.data.name !== expected)
      throw new PluginCommandError(
        `The service ${options.project} on this server is named ${result.data.name}, not ${expected}, so it is not the service this command was made for. Nothing was changed. See which server the CLI is connected to with temps context current; to deploy the image to ${result.data.name} all the same, leave --name out.`,
      );
    return { found: result.data, created: false };
  }
  const name = options.name?.trim() || defaultName;
  // A plugin's image is never deployed over a service that merely shares
  // its name: that has to be asked for with --project, by the id, which
  // names one service whatever the others are called.
  const existing = await getProjectBySlug({ client, path: { slug: name } });
  if (existing.data)
    throw new PluginCommandError(
      `A service named ${name} already exists. To deploy this image to it, pass --project ${existing.data.id}; to create another service, pass --name.`,
    );
  const parameters =
    database.kind === "new"
      ? pluginDatabaseParameters(database.engine, name)
      : undefined;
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
      // In the same request as the service: the server creates both or
      // neither, and the image's first run has the database's variables.
      ...(database.kind === "new"
        ? {
            managed_services: [
              {
                name: pluginDatabaseName(name),
                service_type: database.engine,
                ...(parameters ? { parameters } : {}),
              },
            ],
          }
        : {}),
      ...(database.kind === "existing"
        ? { storage_service_ids: [database.id] }
        : {}),
    },
  });
  // A reply that does not say what was made is no word that it was: the
  // id, the name and the slug are what every later step goes by.
  const made = created.data as Partial<Service> | undefined;
  if (
    created.error ||
    !made ||
    !isId(made.id) ||
    typeof made.name !== "string" ||
    typeof made.slug !== "string"
  ) {
    const reason = created.error
      ? getErrorMessage(created.error)
      : "the server's reply does not say what it created";
    const kept = database.kind === "new" ? pluginDatabaseName(name) : undefined;
    const status = created.response?.status;
    // Only a refusal is the server's word that it made nothing. Without an
    // answer, or with a failure of its own, it may have made the service,
    // the database or both: creation goes on after a connection is lost,
    // and a failed clean-up names what it left behind.
    if (status !== undefined && status >= 400 && status < 500)
      throw new PluginCommandError(
        `The service ${name} could not be created${kept ? `, and neither was its database ${kept}` : ""}: ${reason}`,
      );
    // Where to look is said so that it is found: the list shows ten
    // services unless asked for more, with one never deployed last, and
    // shortens a long id. Nothing is said to be deleted: the server goes on
    // creating after a reply is lost, and makes the service before what it
    // links to it, so a service alone may be one still being made; and a
    // database alone may be older than this run, which is then what the
    // server refused. Neither list says which, so what was made is told by
    // what is linked, once the server had time to finish.
    const look =
      "temps projects list --per-page 100 (one never deployed is listed last; past 100 services, go on with --page 2; --json gives a long id in full)";
    const unknown = `The server goes on creating after a reply is lost, so delete nothing on what a list shows now: wait a few minutes, then`;
    if (kept)
      throw new PluginCommandError(
        `Whether the service ${name} and its database ${kept} were created is not known: ${reason}. ${unknown} look for the service with ${look} and for the database with temps services list. Continue with --project <the service's id> once temps services projects --id <the database's id> lists the service: the database was then made for it and is linked. A service that stays without a database is not deleted either: link one to it with temps services link --id <service-id> --project <the service's slug>, then continue. A ${kept} that the service is not linked to may be older than this run, and the reason nothing was created: give the plugin's service another name with --name, or link that database with --database-service.`,
        EXIT_OUTCOME_UNKNOWN,
      );
    throw new PluginCommandError(
      database.kind === "existing"
        ? `Whether the service ${name} was created is not known: ${reason}. ${unknown} look for it with ${look}. If it is there, continue with --project <its id> once temps services projects --id ${database.id} lists it: it is then linked to ${database.name}. If it stays unlinked, link it with temps services link --id ${database.id} --project <its slug>, then continue.`
        : `Whether the service ${name} was created is not known: ${reason}. ${unknown} look for it with ${look}. If it is there, continue with --project <its id>.`,
      EXIT_OUTCOME_UNKNOWN,
    );
  }
  return {
    found: { id: made.id, name: made.name, slug: made.slug },
    created: true,
  };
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
      `The image ${image} was not uploaded to ${found.slug}, so nothing was deployed or added as a plugin. Run this again with --project ${found.id} once the reason above is fixed.`,
    );
  // The upload leaves its progress line running for whoever goes on from
  // there. Left running, it would write over the deployment's progress and
  // keep the command from ending once the plugin is added.
  succeedSpinner(`Image uploaded: deployment ${started.id} started`);
  return started;
}

/**
 * Have a service that exists listen where the command says. A port given
 * for one is one corrected since the service was created: the image is
 * routed to what the service is set to, not to what the image says.
 */
async function listenOn(found: Service, listens: number) {
  const set = await updateProjectDeploymentConfig({
    client,
    path: { project_id: found.id },
    body: { exposedPort: listens },
  });
  if (set.error)
    throw new PluginCommandError(
      `The service ${found.slug} could not be set to port ${listens}, so nothing was deployed: ${getErrorMessage(set.error)}`,
    );
  console.log(
    `The service ${found.slug} is set to port ${listens}: this deployment is routed to it.`,
  );
}

/**
 * Whether a database is linked to the plugin's service. What is linked to it
 * is listed by name, and a bucket is linked like a database is: the engines
 * are read when there is something linked. When they cannot be read, what is
 * linked is taken for a database, and the update goes on without the note.
 */
async function hasDatabase(
  found: Service,
  plugin: ServicePlugin,
): Promise<boolean> {
  if (plugin.own_storage.length === 0) return false;
  const linked = await listProjectServices({
    client,
    path: { project_id: found.id },
    query: { page: 1, page_size: PLUGIN_PAGE_SIZE },
  });
  if (linked.error || !linked.data) return true;
  // More than a page of links is more than was read: not called none.
  if (linked.data.length >= PLUGIN_PAGE_SIZE) return true;
  return linked.data.some(
    (link) => link.service.service_type in DATABASE_ENGINES,
  );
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
      `The service ${found.slug} could not be set aside for a plugin, so nothing was deployed: ${getErrorMessage(error)}. Run this again with --project ${found.id} once that is fixed.`,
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
  const asked = databaseOption(options);
  // Refused before anything is created or changed, whichever it is for.
  const listens = options.port === undefined ? undefined : port(options.port);
  // A new service has one environment. Asked for another, it would be
  // created, with its database, for a deployment that cannot happen.
  const wanted = options.environment ?? "production";
  if (!options.project && wanted !== "production")
    throw new PluginCommandError(
      `A new service has one environment, production, and not ${wanted}. Leave --environment out, or name a service that has ${wanted} with --project.`,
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
    // Looked up before anything is built or created: a service that is not
    // there, or is no database, leaves nothing behind.
    const database: PluginDatabase =
      asked.kind === "existing" ? await existingDatabase(asked.service) : asked;
    const image = await builtImage(source, options, defaultName);
    const { found, created } = await service(options, defaultName, database);
    // Said before anything else can fail: what exists now is known even
    // when the run stops at the next step.
    if (created) console.log(createdLine(found, database));
    const environment = await environmentOf(found, wanted);
    const bound = () => pluginOf(found, environment.id);
    const existing = created ? undefined : await bound();
    // Said before the update is deployed: the container it replaces takes
    // with it whatever the plugin kept there.
    if (existing && !(await hasDatabase(found, existing)))
      console.error(
        `Plugin ${existing.name} has no database linked. Whatever it keeps in its container, outside a volume, does not survive this update. Link one with temps services link --id <service-id> --project ${found.slug}.`,
      );
    // A service that is created has its port already. One that exists is
    // set to a port only when one is named, before the image is deployed.
    if (!created && listens !== undefined) await listenOn(found, listens);
    // A service that is a plugin already has no working token. Any other is
    // set aside before the image first runs in it.
    if (!existing) {
      await reserve(found);
      setAside = found;
    }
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
        `Deployment ${deployment.id} of ${found.slug} was started, but its status could not be read${deployed.error ? `: ${deployed.error}` : ""}. Nothing was added as a plugin. Once the deployment is live, run this again with --project ${found.id}.`,
        EXIT_OUTCOME_UNKNOWN,
      );
    if (!deployed.success)
      throw new PluginCommandError(
        `Deployment ${deployment.id} of ${found.slug} did not become live${deployed.error ? `: ${deployed.error}` : ""}. Nothing was added as a plugin. See temps deployments logs, fix the image and run this again with --project ${found.id}.`,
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
        ? `${message}\nThe service ${setAside.slug} stays set aside for a plugin, so the API refuses its deployment tokens. Run this again with --project ${setAside.id}, or give the service back with temps plugin release-service --project ${setAside.id}.`
        : message,
      error instanceof PluginCommandError ? error.exitCode : EXIT_FAILURE,
    );
  }
}

export function registerPluginImageCommands(plugin: Command) {
  plugin
    .command("add")
    .description(
      "Deploy a plugin's image as a service and add it as a plugin, in one step; for a plugin that is already added, deploy the image as an update that waits for approval. The image comes from a registry (--image), from your Docker (--local-image) or from a Dockerfile built here (--build). A plugin that stores data is given a database with --database or --database-service: its container is replaced by every update",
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
      "Name of the service to create (default: taken from the image, or from the directory that is built); with --project, the name that service must have, so a command made for one server changes nothing on another",
    )
    .option("-e, --environment <env>", "Environment name", "production")
    .option(
      "--port <port>",
      `Port the plugin listens on (default: ${DEFAULT_PORT} for a service that is created); with --project, the service is set to it before the image is deployed`,
    )
    .option(
      "--database <engine>",
      "Create a database with the new service and link it, so the plugin's data outlives its updates: postgres, mariadb, mongodb or redis",
    )
    .option(
      "--database-service <service>",
      "Link the new service to a database service that exists (a cluster, a service on another node), by id or slug; a number that is both is refused",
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
    .action(addFromImage);
}
