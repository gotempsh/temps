// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * `temps analytics experiments`: A/B tests on a flag's variants, their
 * results and the safety checks that can stop them (ADR-126 D7).
 */

import type { Command } from "commander";
import { requireAuth } from "../../config/store.js";
import { setupClient, client, getErrorMessage } from "../../lib/api-client.js";
import { resolveAnalyticsProject } from "./project.js";
import {
  createExperiment,
  deleteExperiment,
  duplicateExperiment,
  getExperiment,
  getExperimentResults,
  getExperimentSafetySettings,
  listExperiments,
  startExperiment,
  stopExperiment,
  updateExperiment,
  updateExperimentSafetySettings,
} from "../../api/sdk.gen.js";
import type {
  DuplicateExperimentResponse,
  ExperimentResponse,
  ExperimentResultsResponse,
  ExperimentSafetySettings,
  ExperimentStatus,
  MetricResult,
} from "../../api/types.gen.js";
import { withSpinner } from "../../ui/spinner.js";
import {
  newline,
  header,
  json,
  colors,
  info,
  success,
  cancelled,
} from "../../ui/output.js";
import { promptConfirm } from "../../ui/prompts.js";
import { parsePositive } from "./persons.js";

const STATUSES: ExperimentStatus[] = [
  "draft",
  "running",
  "stopping",
  "stopped",
  "completed",
];

interface ProjectOptions {
  project?: string;
  json?: boolean;
}

function percent(value?: number | null): string {
  return value === null || value === undefined
    ? "n/a"
    : `${(value * 100).toFixed(1)}%`;
}

export function parseStatus(raw: string): ExperimentStatus {
  const status = STATUSES.find((s) => s === raw);
  if (!status)
    throw new Error(`--status must be one of ${STATUSES.join(", ")}`);
  return status;
}

/** `a,b` → `['a', 'b']`, trimmed, empty entries left out. */
export function parseList(raw: string): string[] {
  return raw
    .split(",")
    .map((s) => s.trim())
    .filter((s) => s.length > 0);
}

export function parseIdList(raw: string, flag: string): number[] {
  return parseList(raw).map((id) => parsePositive(id, flag));
}

export function parseRate(raw: string, flag: string): number {
  const value = Number(raw);
  if (!Number.isFinite(value) || value < 0)
    throw new Error(`${flag} must be a number of 0 or more`);
  return value;
}

/** One experiment as a line. */
export function describeExperiment(experiment: ExperimentResponse): string {
  const metric =
    experiment.primary_goal_id !== null &&
    experiment.primary_goal_id !== undefined
      ? `goal ${experiment.primary_goal_id}`
      : `funnel ${experiment.primary_funnel_id ?? "?"}`;
  return `#${experiment.id} ${experiment.name} [${experiment.status}] flag ${experiment.flag_key}: ${experiment.variants.join(" vs ")} (control ${experiment.control_variant}) on ${metric}`;
}

/** A metric as lines: one per variant. */
/** What `run-again` made, and what to fix before the draft can start. */
export function describeCopy(
  copy: DuplicateExperimentResponse,
  from: number,
): string[] {
  const lines = [
    `Draft ${copy.experiment.id} "${copy.experiment.name}" copied from experiment ${from}`,
  ];
  if (copy.needs_fixing.length === 0) {
    lines.push(
      `Review it, then: temps analytics experiments start ${copy.experiment.id}`,
    );
  } else {
    lines.push(
      "Fix before starting:",
      ...copy.needs_fixing.map((item) => `  - ${item}`),
    );
  }
  return lines;
}

export function describeMetric(metric: MetricResult): string[] {
  const lines = [
    `${metric.primary ? "Primary" : "Secondary"}: ${metric.name}${metric.leader ? ` (leader: ${metric.leader})` : ""}${metric.enough_data ? "" : " (not enough data)"}`,
  ];
  for (const v of metric.variants) {
    const lift =
      v.lift_vs_control === null || v.lift_vs_control === undefined
        ? ""
        : `, lift ${v.lift_vs_control >= 0 ? "+" : ""}${percent(v.lift_vs_control)}`;
    lines.push(
      `  ${v.variant}${v.is_control ? " (control)" : ""}: ${v.converted}/${v.exposed} = ${percent(v.conversion_rate)} [${percent(v.rate_lower)}, ${percent(v.rate_upper)}]${lift}, ${percent(v.probability_best)} best`,
    );
  }
  return lines;
}

export function describeResults(results: ExperimentResultsResponse): string[] {
  const lines = [...results.findings];
  for (const metric of results.metrics) lines.push(...describeMetric(metric));
  for (const check of results.safety) {
    lines.push(
      `Safety ${check.check} on ${check.variant}: ${check.breached ? "BREACHED" : check.enough_data ? "ok" : "not enough data"} (${check.detail})`,
    );
  }
  for (const missing of results.unavailable)
    lines.push(`${missing.section} unavailable: ${missing.reason}`);
  return lines;
}

export function describeSafety(settings: ExperimentSafetySettings): string[] {
  return [
    `Automatic stop: ${settings.auto_stop ? "on" : "off"}${settings.is_default ? " (defaults)" : ""}`,
    `Error rate may rise by at most ${percent(settings.max_error_rate_increase)} points`,
    `p95 latency may rise by at most ${percent(settings.max_p95_latency_increase)}`,
    `At least ${settings.min_exposed_per_variant} exposed visitors per side before a breach is called`,
  ];
}

async function projectId(options: ProjectOptions): Promise<number> {
  await requireAuth();
  await setupClient();
  return (await resolveAnalyticsProject(options.project)).id;
}

function unwrap<T>(result: { data?: T; error?: unknown }): T {
  if (result.error || !result.data)
    throw new Error(getErrorMessage(result.error));
  return result.data;
}

function printExperiment(
  experiment: ExperimentResponse,
  options: ProjectOptions,
): void {
  if (options.json) {
    json(experiment);
    return;
  }
  info(describeExperiment(experiment));
  if (experiment.started_at)
    info(
      colors.muted(
        `Started ${experiment.started_at}, ends ${experiment.ends_at ?? "n/a"}`,
      ),
    );
  if (experiment.stop_reason)
    info(colors.muted(`Stopped: ${experiment.stop_reason}`));
  const replaced = experiment.replaced_rules ?? [];
  if (replaced.length > 0) {
    info(
      colors.muted(
        `Rules replaced to serve the control in ${replaced.length} environment(s)`,
      ),
    );
  }
}

async function list(
  options: ProjectOptions & {
    status?: string;
    page?: string;
    pageSize?: string;
  },
): Promise<void> {
  const status =
    options.status === undefined ? undefined : parseStatus(options.status);
  const page =
    options.page === undefined
      ? undefined
      : parsePositive(options.page, "--page");
  const page_size =
    options.pageSize === undefined
      ? undefined
      : parsePositive(options.pageSize, "--page-size");
  const project_id = await projectId(options);
  const response = await withSpinner("Loading experiments...", async () =>
    unwrap(
      await listExperiments({
        client,
        path: { project_id },
        query: { status, page, page_size },
      }),
    ),
  );
  if (options.json) {
    json(response);
    return;
  }
  header(`Experiments (${response.total})`);
  for (const experiment of response.items) info(describeExperiment(experiment));
  newline();
}

async function show(id: string, options: ProjectOptions): Promise<void> {
  const experiment_id = parsePositive(id, "experiment id");
  const project_id = await projectId(options);
  const experiment = unwrap(
    await getExperiment({ client, path: { project_id, experiment_id } }),
  );
  printExperiment(experiment, options);
}

interface DefinitionOptions extends ProjectOptions {
  name?: string;
  hypothesis?: string;
  flag?: string;
  control?: string;
  variants?: string;
  goalId?: string;
  funnelId?: string;
  secondaryGoals?: string;
  sampleRate?: string;
  days?: string;
}

function definition(options: DefinitionOptions) {
  return {
    hypothesis: options.hypothesis,
    variants:
      options.variants === undefined ? undefined : parseList(options.variants),
    primary_goal_id:
      options.goalId === undefined
        ? undefined
        : parsePositive(options.goalId, "--goal-id"),
    primary_funnel_id:
      options.funnelId === undefined
        ? undefined
        : parsePositive(options.funnelId, "--funnel-id"),
    secondary_goal_ids:
      options.secondaryGoals === undefined
        ? undefined
        : parseIdList(options.secondaryGoals, "--secondary-goals"),
    exposure_sample_rate:
      options.sampleRate === undefined
        ? undefined
        : parseRate(options.sampleRate, "--sample-rate"),
    planned_days:
      options.days === undefined
        ? undefined
        : parsePositive(options.days, "--days"),
  };
}

async function create(options: DefinitionOptions): Promise<void> {
  if (!options.name || !options.flag || !options.control) {
    throw new Error("--name, --flag and --control are required");
  }
  const project_id = await projectId(options);
  const experiment = unwrap(
    await createExperiment({
      client,
      path: { project_id },
      body: {
        name: options.name,
        flag_key: options.flag,
        control_variant: options.control,
        ...definition(options),
      },
    }),
  );
  if (!options.json)
    success(
      `Experiment ${experiment.id} created as a draft; start it with: temps analytics experiments start ${experiment.id}`,
    );
  printExperiment(experiment, options);
}

async function update(id: string, options: DefinitionOptions): Promise<void> {
  const experiment_id = parsePositive(id, "experiment id");
  const project_id = await projectId(options);
  const experiment = unwrap(
    await updateExperiment({
      client,
      path: { project_id, experiment_id },
      body: {
        name: options.name,
        control_variant: options.control,
        ...definition(options),
      },
    }),
  );
  printExperiment(experiment, options);
}

async function start(id: string, options: ProjectOptions): Promise<void> {
  const experiment_id = parsePositive(id, "experiment id");
  const project_id = await projectId(options);
  const experiment = unwrap(
    await startExperiment({ client, path: { project_id, experiment_id } }),
  );
  if (!options.json)
    success(
      `Experiment ${experiment.id} is running until ${experiment.ends_at ?? "its planned end"}`,
    );
  printExperiment(experiment, options);
}

async function stop(
  id: string,
  options: ProjectOptions & {
    reason: string;
    serveControl?: boolean;
    yes?: boolean;
  },
): Promise<void> {
  const experiment_id = parsePositive(id, "experiment id");
  const serve_control = Boolean(options.serveControl);
  if (serve_control && !options.yes) {
    const confirmed = await promptConfirm({
      message:
        "Replace the flag's rules in every environment so it serves the control?",
      default: false,
    });
    if (!confirmed) {
      cancelled();
      return;
    }
  }
  const project_id = await projectId(options);
  const experiment = unwrap(
    await stopExperiment({
      client,
      path: { project_id, experiment_id },
      body: { reason: options.reason, serve_control },
    }),
  );
  printExperiment(experiment, options);
}

async function runAgain(id: string, options: ProjectOptions): Promise<void> {
  const experiment_id = parsePositive(id, "experiment id");
  const project_id = await projectId(options);
  const copy = unwrap(
    await duplicateExperiment({ client, path: { project_id, experiment_id } }),
  );
  if (options.json) {
    json(copy);
    return;
  }
  const [headline, ...rest] = describeCopy(copy, experiment_id);
  success(headline ?? `Draft ${copy.experiment.id} copied`);
  for (const line of rest) info(line);
}

async function remove(
  id: string,
  options: ProjectOptions & { yes?: boolean },
): Promise<void> {
  const experiment_id = parsePositive(id, "experiment id");
  if (!options.yes) {
    const confirmed = await promptConfirm({
      message: "Delete this experiment and its exposures?",
      default: false,
    });
    if (!confirmed) {
      cancelled();
      return;
    }
  }
  const project_id = await projectId(options);
  const experiment = unwrap(
    await deleteExperiment({ client, path: { project_id, experiment_id } }),
  );
  if (options.json) json(experiment);
  else success(`Experiment ${experiment.id} deleted`);
}

async function results(id: string, options: ProjectOptions): Promise<void> {
  const experiment_id = parsePositive(id, "experiment id");
  const project_id = await projectId(options);
  const response = await withSpinner("Reading results...", async () =>
    unwrap(
      await getExperimentResults({
        client,
        path: { project_id, experiment_id },
      }),
    ),
  );
  if (options.json) {
    json(response);
    return;
  }
  header(
    `Experiment ${response.experiment_id} [${response.status}]: ${response.exposed_total} exposed`,
  );
  for (const line of describeResults(response)) info(line);
  newline();
}

async function safety(options: ProjectOptions): Promise<void> {
  const project_id = await projectId(options);
  const settings = unwrap(
    await getExperimentSafetySettings({ client, path: { project_id } }),
  );
  if (options.json) json(settings);
  else for (const line of describeSafety(settings)) info(line);
}

async function setSafety(
  options: ProjectOptions & {
    autoStop?: string;
    maxErrorRateIncrease?: string;
    maxP95LatencyIncrease?: string;
    minExposed?: string;
  },
): Promise<void> {
  let auto_stop: boolean | undefined;
  if (options.autoStop !== undefined) {
    if (options.autoStop !== "on" && options.autoStop !== "off")
      throw new Error("--auto-stop must be on or off");
    auto_stop = options.autoStop === "on";
  }
  const project_id = await projectId(options);
  const settings = unwrap(
    await updateExperimentSafetySettings({
      client,
      path: { project_id },
      body: {
        auto_stop,
        max_error_rate_increase:
          options.maxErrorRateIncrease === undefined
            ? undefined
            : parseRate(
                options.maxErrorRateIncrease,
                "--max-error-rate-increase",
              ),
        max_p95_latency_increase:
          options.maxP95LatencyIncrease === undefined
            ? undefined
            : parseRate(
                options.maxP95LatencyIncrease,
                "--max-p95-latency-increase",
              ),
        min_exposed_per_variant:
          options.minExposed === undefined
            ? undefined
            : parsePositive(options.minExposed, "--min-exposed"),
      },
    }),
  );
  if (options.json) json(settings);
  else for (const line of describeSafety(settings)) info(line);
}

function definitionOptions(command: Command): Command {
  return command
    .option("--name <name>", "Experiment name")
    .option("--hypothesis <text>", "What you expect to happen")
    .option("--control <variant>", "The control variant")
    .option(
      "--variants <keys>",
      "Comma-separated variant keys (default: every variant of the flag)",
    )
    .option("--goal-id <id>", "Primary metric: a conversion goal")
    .option("--funnel-id <id>", "Primary metric: a funnel completed")
    .option(
      "--secondary-goals <ids>",
      "Up to five more goal ids, comma-separated",
    )
    .option(
      "--sample-rate <rate>",
      "Share of subjects whose exposure is recorded, (0, 1]; default 1",
    )
    .option("--days <n>", "How long it runs once started, 1 to 90; default 14");
}

export function registerAnalyticsExperimentsCommands(analytics: Command): void {
  const experiments = analytics
    .command("experiments")
    .description(
      "A/B tests on a flag's variants: results and safety checks that can stop them",
    );

  experiments
    .command("list")
    .description("List experiments, newest first")
    .option("-p, --project <project>", "Project slug or ID")
    .option("--status <status>", `Only one state: ${STATUSES.join(", ")}`)
    .option("--page <n>", "Page, from 1")
    .option("--page-size <n>", "Per page (default 20, at most 100)")
    .option("--json", "Output in JSON format")
    .action(list);

  experiments
    .command("show <experiment-id>")
    .description("Show an experiment")
    .option("-p, --project <project>", "Project slug or ID")
    .option("--json", "Output in JSON format")
    .action(show);

  definitionOptions(
    experiments
      .command("create")
      .description("Define an experiment as a draft")
      .option("-p, --project <project>", "Project slug or ID")
      .option("--flag <key>", "The flag whose variants are compared"),
  )
    .option("--json", "Output in JSON format")
    .action(create);

  definitionOptions(
    experiments
      .command("update <experiment-id>")
      .description("Change a draft experiment")
      .option("-p, --project <project>", "Project slug or ID"),
  )
    .option("--json", "Output in JSON format")
    .action(update);

  experiments
    .command("start <experiment-id>")
    .description(
      "Start a draft: raise the flag's exposure rate and record variants",
    )
    .option("-p, --project <project>", "Project slug or ID")
    .option("--json", "Output in JSON format")
    .action(start);

  experiments
    .command("stop <experiment-id>")
    .description(
      "Stop a running experiment and restore the flag's exposure rate",
    )
    .option("-p, --project <project>", "Project slug or ID")
    .requiredOption(
      "--reason <text>",
      "Why it is stopped (kept and audit-logged)",
    )
    .option(
      "--serve-control",
      "Also replace the flag's rules so it serves the control everywhere",
    )
    .option("-y, --yes", "Skip confirmation")
    .option("--json", "Output in JSON format")
    .action(stop);

  experiments
    .command("run-again <experiment-id>")
    .description(
      "Copy a stopped or completed experiment into a new draft to run it again",
    )
    .option("-p, --project <project>", "Project slug or ID")
    .option("--json", "Output in JSON format")
    .action(runAgain);

  experiments
    .command("delete <experiment-id>")
    .description("Delete an experiment that is not running, with its exposures")
    .option("-p, --project <project>", "Project slug or ID")
    .option("-y, --yes", "Skip confirmation")
    .option("--json", "Output in JSON format")
    .action(remove);

  experiments
    .command("results <experiment-id>")
    .description("Which variant is winning, and is any of them unsafe")
    .option("-p, --project <project>", "Project slug or ID")
    .option("--json", "Output in JSON format")
    .action(results);

  experiments
    .command("safety")
    .description("Show the project's experiment safety settings")
    .option("-p, --project <project>", "Project slug or ID")
    .option("--json", "Output in JSON format")
    .action(safety);

  experiments
    .command("safety-set")
    .description("Change automatic stop and the safety thresholds")
    .option("-p, --project <project>", "Project slug or ID")
    .option(
      "--auto-stop <on|off>",
      "Stop automatically on a breach and serve the control",
    )
    .option(
      "--max-error-rate-increase <n>",
      "Largest acceptable error-rate rise, 0 to 1 (0.02 = 2 points)",
    )
    .option(
      "--max-p95-latency-increase <n>",
      "Largest acceptable p95 rise, relative (0.25 = 25%)",
    )
    .option(
      "--min-exposed <n>",
      "Exposed visitors per side before a breach is called (10 or more)",
    )
    .option("--json", "Output in JSON format")
    .action(setSafety);
}
