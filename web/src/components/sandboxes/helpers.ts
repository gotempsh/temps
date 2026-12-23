// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type {
  SandboxAction,
  SandboxEgressPolicy,
  SandboxInner,
  SandboxPreviewAccess,
  SandboxResponse,
  JobSummaryResponse,
} from '@/api/client/types.gen'

export type SandboxView = {
  id: string
  name: string
  status: string
  image: string | null
  backend?: string | null
  disk_size_mb?: number | null
  work_dir: string
  created_at: string
  expires_at: string
  preview_url_template: string
  preview_password_hint?: string | null
  /** Who may open the preview URLs; `temps_login` by default. */
  preview_access: SandboxPreviewAccess
  /** Client CIDRs allowed to open previews. Empty = any address. */
  preview_allowed_cidrs: string[]
  /** Where the sandbox may connect to. */
  egress_policy: SandboxEgressPolicy
  /**
   * `'ephemeral'` or `'workspace'` (ADR-036). A workspace suspends on idle
   * like an ephemeral sandbox but wakes on the next access instead of
   * erroring, so `expires_at` means "suspends at" rather than "dies at".
   */
  lifecycle?: string
  project_id?: number | null
  source_repo_url?: string | null
  /** Worker node hosting the sandbox (ADR-048). `null` = control plane. */
  node_id: number | null
  /** Hosting node name; `control-plane` for control-plane sandboxes. */
  node_name: string
  /**
   * When retention destroys this stopped sandbox; `null` when it never will
   * (running, a workspace, an agent run's sandbox, or retention turned off).
   */
  retention_destroys_at?: string | null
  /**
   * The caller reaches this workspace through a team grant on its project,
   * not as its creator. Preview access and the preview password stay the
   * creator's to change, and the password hint is not sent.
   */
  shared?: boolean
  /**
   * What the caller may do with this sandbox (`access.actions`). Absent
   * when the response does not say, in which case the server still decides.
   */
  actions?: SandboxAction[]
}

/** Name the API uses for the control plane. */
export const CONTROL_PLANE_NODE_NAME = 'control-plane'

/**
 * Whether the preview sits behind a password. The hint alone cannot tell:
 * someone a workspace is shared with never gets the creator's hint, while
 * password access only exists while a password is set.
 */
export function hasPreviewPassword(
  s: Pick<SandboxView, 'preview_password_hint' | 'preview_access'>
): boolean {
  return Boolean(s.preview_password_hint) || s.preview_access === 'password'
}

/**
 * Whether the caller may change this sandbox (`write`): mint a preview link,
 * pause it, write files. A project viewer of a shared workspace may not.
 * When the response does not list actions the control stays available and
 * the server's answer decides.
 */
export function canWriteSandbox(s: Pick<SandboxView, 'actions'>): boolean {
  return s.actions === undefined || s.actions.includes('write')
}

/** Is this sandbox a persistent workspace? Absent lifecycle = ephemeral. */
export function isWorkspace(s: Pick<SandboxView, 'lifecycle'>): boolean {
  return s.lifecycle === 'workspace'
}

/**
 * Whether the sandbox belongs in the destructive Expired view. Workspace
 * deadlines suspend compute only; their persistent files remain live.
 */
export function isSandboxExpired(
  s: Pick<SandboxView, 'lifecycle' | 'status' | 'expires_at'>,
  now: number
): boolean {
  if (s.status === 'destroyed') return true
  if (isWorkspace(s)) return false
  return new Date(s.expires_at).getTime() <= now
}

export type JobSummary = JobSummaryResponse

// Flatten `@vercel/sandbox`-compatible `{ sandbox, routes }` into the
// view shape our UI has always consumed. Also translate epoch-ms
// `createdAt` + idle `timeout` (ms) into ISO `created_at` / `expires_at`
// so existing `new Date(...)` call sites keep working unchanged.
export function toSandboxView(inner: SandboxInner): SandboxView {
  const createdMs = inner.createdAt
  const expiresMs = createdMs + inner.timeout
  return {
    id: inner.id,
    name: inner.name,
    status: inner.status,
    image: inner.image ?? null,
    backend: inner.backend ?? null,
    disk_size_mb: inner.disk_size_mb ?? null,
    work_dir: inner.cwd,
    created_at: new Date(createdMs).toISOString(),
    expires_at: new Date(expiresMs).toISOString(),
    preview_url_template: inner.preview_url_template,
    preview_password_hint: inner.preview_password_hint ?? undefined,
    preview_access: inner.preview_access,
    preview_allowed_cidrs: inner.preview_allowed_cidrs,
    egress_policy: inner.egress_policy,
    lifecycle: inner.lifecycle,
    project_id: inner.project_id ?? null,
    source_repo_url: inner.source_repo_url ?? null,
    node_id: inner.node_id ?? null,
    node_name: inner.node_name ?? CONTROL_PLANE_NODE_NAME,
    retention_destroys_at: inner.retention_destroys_at ?? null,
    shared: inner.access?.shared ?? false,
    actions: inner.access?.actions,
  }
}

export function sandboxFromResponse(resp: SandboxResponse): SandboxView {
  return toSandboxView(resp.sandbox)
}

export function jobLogsUrl(sandboxId: string, jobId: string): string {
  return `/api/v1/sandboxes/${encodeURIComponent(sandboxId)}/jobs/${encodeURIComponent(jobId)}/logs`
}

/** Node pages (`/settings/nodes/...`) need settings access. */
export function canViewNodes(role: string | undefined): boolean {
  return role === 'admin' || role === 'platform_admin'
}

/**
 * Changing sandbox placement, listing a node's sandboxes and evicting a node
 * are admin-only on the server (they touch other users' sandboxes).
 */
export function canManageSandboxPlacement(role: string | undefined): boolean {
  return role === 'admin'
}
