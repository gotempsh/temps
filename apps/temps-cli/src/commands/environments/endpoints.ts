// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * `temps environments` commands that map one to one onto an API operation, declared
 * as typed tables (see `src/lib/endpoint.ts`).
 */

import type { Command } from 'commander'
import {
  applyEnvironmentReachability,
  checkCloudflareToken,
  createIngressLoginGrant,
  decideReachabilityConflict,
  deleteIngressConnector,
  getCertificateMethods,
  getConnectorEnvironmentHosts,
  getEnvironmentReachability,
  getIngressConnector,
  getPreviewDomainStatus,
  getProjectRuntimeHealth,
  getReachabilityChoices,
  getReachabilityRun,
  getRuntimeHealth,
  listIngressProviders,
  listReachabilityRuns,
  planEnvironmentReachability,
  resumeReachabilityRun,
  retryIngressHostnameDns,
  setConnectorEnvironmentHosts,
  sleepEnvironment,
  undoReachabilityRun,
  updateEnvironmentSettings,
  updateRuntimeHealth,
  wakeEnvironment,
} from '../../api/sdk.gen.js'
import { endpoint, topGroup } from '../../lib/endpoint.js'

export function registerEnvironmentsEndpoints(program: Command): void {
  const group = topGroup(program, 'environments', "environments")

  endpoint(group, getCertificateMethods, {
    name: "reachability get-certificate-methods",
    description: "Which ways to give a domain HTTPS work here",
    query: {
      domain: { kind: 'string', help: "The domain to judge, such as 'my-app.example.com' or '*.example.com'" },
    },
  })

  endpoint(group, checkCloudflareToken, {
    name: "reachability check-cloudflare-token",
    description: "Check which permissions a pasted Cloudflare API token has",
    body: {
      hostname: { kind: 'string', help: "A hostname the token is meant to serve, when the zone is not known: the longest zone the token reaches..." },
      token: { kind: 'secret!', help: "The token, as pasted" },
      zone: { kind: 'string', help: "The zone the token is meant for" },
    },
  })

  endpoint(group, deleteIngressConnector, {
    name: "ingress delete-connector",
    description: "Delete a tunnel at the provider and unpublish every hostname it carries",
    path: { id: 'int' },
    confirm: "This will delete a tunnel at the provider and unpublish every hostname it carries.",
  })

  endpoint(group, getIngressConnector, {
    name: "ingress get-connector",
    description: "Get one tunnel",
    path: { id: 'int' },
  })

  endpoint(group, getConnectorEnvironmentHosts, {
    name: "reachability get-connector-hosts",
    description: "What a tunnel publishes for environments, or would once turned on",
    path: { id: 'int' },
  })

  endpoint(group, setConnectorEnvironmentHosts, {
    name: "reachability set-connector-hosts",
    description: "Turn a tunnel's environment hosts on or off",
    path: { id: 'int' },
    body: {
      confirm: { kind: 'string', help: "The 'confirm_token' of the list that was shown and accepted: turning on publishes every host in it,..." },
      enabled: 'bool!',
    },
  })

  endpoint(group, retryIngressHostnameDns, {
    name: "ingress retry-hostname-dns",
    description: "Retry DNS setup for a failed hostname publication on its current tunnel",
    path: { id: 'int', hostname: 'string' },
  })

  endpoint(group, createIngressLoginGrant, {
    name: "create-ingress-login-grant",
    description: "Create ingress login grant",
    body: {
      host: { kind: 'string!', help: "The hostname, without a port" },
      next: { kind: 'string', help: "Path on the host to return to" },
      owner_id: 'int!',
      owner_kind: { kind: 'string!', help: "'environment' or 'sandbox' (a sandbox preview host)" },
      port: { kind: 'int', help: "The port the visitor reached the host on, when the proxy's request carries one (it leaves out the scheme's..." },
      scheme: { kind: 'string!', help: "'http' or 'https': how the visitor reached the host" },
      sig: 'string!',
      ts: { kind: 'int!', help: "Unix seconds the proxy signed the request at" },
    },
  })

  endpoint(group, listIngressProviders, {
    name: "ingress list-providers",
    description: "List the tunnel providers this control plane offers",
  })

  endpoint(group, sleepEnvironment, {
    name: "sleep",
    description: "Sleep an on-demand environment",
    path: { project_id: 'project', env_id: 'int' },
  })

  endpoint(group, wakeEnvironment, {
    name: "wake",
    description: "Wake a sleeping on-demand environment",
    path: { project_id: 'project', env_id: 'int' },
  })

  endpoint(group, getEnvironmentReachability, {
    name: "reachability get",
    description: "Whether visitors can reach each address of an environment",
    path: { project_id: 'project', environment_id: 'int' },
  })

  endpoint(group, applyEnvironmentReachability, {
    name: "reachability apply",
    description: "Carry out one option of a stored plan",
    path: { project_id: 'project', environment_id: 'int' },
    body: {
      answers: { kind: 'json', help: "Answers to the option's fields by key. 'address', when given, must be the plan's; 'dns_provider_id' takes..." },
      confirmed: { kind: 'bool', help: "The user saw and accepted the option's 'confirmation'" },
      option: { kind: 'string!', help: "Which option of the plan to carry out", values: ["existing_tunnel","direct_managed_dns","new_tunnel","new_tunnel_with_token","direct_manual_dns","private_worker","tailscale_serve","tailscale_service","tailscale_service_with_credential","tunnel_environment_hosts"] },
      plan_id: { kind: 'string!', help: "The plan this acts on, from 'POST …/reachability/plan'" },
    },
  })

  endpoint(group, getReachabilityChoices, {
    name: "reachability get-choices",
    description: "Which audiences, and which ways in, can work for an environment",
    path: { project_id: 'project', environment_id: 'int' },
  })

  endpoint(group, planEnvironmentReachability, {
    name: "reachability plan",
    description: "What *Make it reachable* would do for an address",
    path: { project_id: 'project', environment_id: 'int' },
    body: {
      address: { kind: 'string', help: "The hostname to make reachable; Temps suggests one without it" },
      audience: { kind: 'string', help: "Who an address is for", values: ["public","private","signed_in","tailnet_users","unsupported"] },
      gate: { kind: 'string', help: "Which gate an address has (D7)", values: ["temps","cloudflare_access","unsupported"] },
      principals: { kind: 'json', help: "For 'tailnet_users': the tailnet logins and tags it admits (ADR 065 D6)" },
    },
  })

  endpoint(group, listReachabilityRuns, {
    name: "reachability list-runs",
    description: "The newest runs of an environment",
    path: { project_id: 'project', environment_id: 'int' },
  })

  endpoint(group, getReachabilityRun, {
    name: "reachability get-run",
    description: "One run, with the progress of each step and what it created",
    path: { project_id: 'project', environment_id: 'int', run_id: 'int' },
  })

  endpoint(group, decideReachabilityConflict, {
    name: "reachability decide-conflict",
    description: "Answer a conflict: a DNS record someone else changed while the run was setting it, or after it did (ADR..",
    path: { project_id: 'project', environment_id: 'int', run_id: 'int' },
    body: {
      decision: { kind: 'string!', help: "A user's answer to a conflict (ADR 064 D4), journaled with the entry", values: ["keep","overwrite"] },
      key: { kind: 'string!', help: "The journal entry in conflict" },
    },
  })

  endpoint(group, resumeReachabilityRun, {
    name: "reachability resume-run",
    description: "Carry on a waiting or interrupted run from its first step not done",
    path: { project_id: 'project', environment_id: 'int', run_id: 'int' },
    body: {
      answers: { kind: 'json', help: "'cloudflare_api_token', when the run had not saved the account yet" },
    },
  })

  endpoint(group, undoReachabilityRun, {
    name: "reachability undo-run",
    description: "Remove what a run created, newest first; its DNS account and zones stay",
    path: { project_id: 'project', environment_id: 'int', run_id: 'int' },
  })

  endpoint(group, getRuntimeHealth, {
    name: "health get-runtime",
    description: "Get runtime health",
    path: { project_id: 'project', environment_id: 'int' },
  })

  endpoint(group, updateEnvironmentSettings, {
    name: "settings",
    description: "Change any setting of one environment (by its numeric ID); flags left out keep their value. `resources`, `timeouts` and `force-https` cover the common ones by name",
    path: { project_id: 'project', env_id: 'int' },
    body: {
      branch: { kind: 'string', help: "Branch this environment deploys" },
      automatic_deploy: { kind: 'bool', help: "Deploy automatically on push" },
      protected: { kind: 'bool', help: "Never deploy this environment automatically from a push" },
      replicas: { kind: 'int', help: "Container replicas" },
      cpu_limit: { kind: 'int', help: "CPU limit per container, in microcores" },
      cpu_request: { kind: 'int', help: "CPU reserved per container, in microcores" },
      memory_limit: { kind: 'int', help: "Memory limit per container, in MB" },
      memory_request: { kind: 'int', help: "Memory reserved per container, in MB" },
      exposed_port: { kind: 'int', help: "Port the container listens on (overrides the project's)" },
      anti_affinity: { kind: 'bool', help: "Spread replicas across different nodes" },
      target_nodes: { kind: 'ints', help: "Only deploy to this node ID (repeatable)" },
      target_labels: { kind: 'json', help: 'Only deploy to nodes with these labels, as JSON, e.g. {"region":"eu"}' },
      build_location: { kind: 'string', help: "Where a source deployment's image is built", values: ["control_plane","node","ci"] },
      cross_architecture_builds: { kind: 'bool', help: "Build one image per architecture the eligible nodes run" },
      on_demand: { kind: 'bool', help: "Start containers on the first request and stop them when idle" },
      idle_timeout_seconds: { kind: 'int', help: "Idle seconds (60-86400) before an on-demand environment stops" },
      wake_timeout_seconds: { kind: 'int', help: "Seconds (5-120) to wait for an on-demand environment to wake" },
      health: { kind: 'json', help: 'Health check settings as JSON, e.g. {"path":"/healthz"}' },
      health_check_timeout_seconds: { kind: 'int', help: "Seconds (30-3600) a new deployment's containers get to become ready" },
      stop_timeout_seconds: { kind: 'int', help: "Seconds (1-3600) the previous deployment gets to finish in-flight requests" },
      load_balancing: { kind: 'json', help: "Load balancing settings as JSON" },
      max_concurrent_connections: { kind: 'int', help: "Cap on concurrent requests to this environment's upstream (0 = unlimited)" },
      request_timeout_seconds: { kind: 'int', help: "HTTP request timeout, in seconds" },
      sse_idle_timeout_seconds: { kind: 'int', help: "Idle timeout of SSE streams, in seconds" },
      websocket_idle_timeout_seconds: { kind: 'int', help: "Idle timeout of WebSocket connections, in seconds" },
      force_https: { kind: 'bool', help: "Redirect HTTP to HTTPS" },
      password: { kind: 'secret', help: "Password visitors must enter to open the environment" },
      security: { kind: 'json', help: "Security settings (headers, rate limits) as JSON" },
      attack_mode: { kind: 'bool', help: "Ask visitors to solve a CAPTCHA" },
      shield_mode: { kind: 'string', help: "How Shield acts on its verdicts", values: ["off","log","selective","attack"] },
      shield_exempt_paths: { kind: 'strings', help: "Path Shield never challenges, e.g. /api/* (repeatable; replaces the list)" },
      performance_metrics_enabled: { kind: 'bool', help: "Collect web performance metrics" },
      session_recording_enabled: { kind: 'bool', help: "Record visitor sessions" },
      container_exec_enabled: { kind: 'bool', help: "Allow commands and terminals in the containers (needs containers:exec)" },
    },
  })

  endpoint(group, updateRuntimeHealth, {
    name: "health update-runtime",
    description: "Update runtime health",
    path: { project_id: 'project', environment_id: 'int' },
    body: {
      enabled: 'bool!',
      paused: 'bool!',
      required_healthy: 'int',
    },
  })

  endpoint(group, getProjectRuntimeHealth, {
    name: "health get-project-runtime-health",
    description: "Get project runtime health",
    path: { project_id: 'project' },
  })

  endpoint(group, getPreviewDomainStatus, {
    name: "reachability get-preview-domain-status",
    description: "Whether the preview domain can be reached",
  })
}
