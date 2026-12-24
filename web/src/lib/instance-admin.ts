// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Roles that administer the whole installation (see `Role::Admin` and
 * `Role::PlatformAdmin` in `crates/temps-auth/src/permissions.rs`).
 *
 * Only these roles hold `settings:read`, `dns_providers:read` and
 * `users:write`, and only they pass the server's instance-admin gate on
 * global resources such as backup alerts. Every other role (`user`,
 * `reader`, ...) is refused with a 403, so the console must not issue those
 * requests for them at all -- several are polled from the app shell, and a
 * refused poll repeats for as long as a tab stays open.
 */
const INSTANCE_ADMIN_ROLES: ReadonlySet<string> = new Set([
  'admin',
  'platform_admin',
])

/**
 * Whether a role may delete a project (`projects:delete`). Only `admin` holds
 * it -- `platform_admin` administers the instance but is read-only on
 * projects -- so this is deliberately narrower than `isInstanceAdmin`.
 */
export function canDeleteProjects(role: string | null | undefined): boolean {
  return role === 'admin'
}

/** Roles that hold `api_keys:create` (the same file). */
const KEY_CREATOR_ROLES: ReadonlySet<string> = new Set([
  'admin',
  'platform_admin',
  'user',
])

/** Whether a role may create API keys, which signing in a CLI also does. */
export function canCreateApiKeys(role: string | null | undefined): boolean {
  return typeof role === 'string' && KEY_CREATOR_ROLES.has(role)
}

/** Roles that hold `git_connections:write` (the same file). */
const GIT_CONNECTION_WRITE_ROLES: ReadonlySet<string> = new Set([
  'admin',
  'platform_admin',
  'user',
])

/** Whether a role may change git connections, its own included. */
export function canWriteGitConnections(
  role: string | null | undefined
): boolean {
  return typeof role === 'string' && GIT_CONNECTION_WRITE_ROLES.has(role)
}

/**
 * Whether a role may create a key that changes projects: a key never has a
 * permission its creator lacks, and `platform_admin` only reads projects.
 */
export function canGrantProjectWrites(
  role: string | null | undefined
): boolean {
  return role === 'admin' || role === 'user'
}

/**
 * Roles that hold `error_tracking:write`: they change a project's error
 * tracking (delete a ProGuard mapping, resolve, assign). `platform_admin`
 * holds it although it only reads projects otherwise.
 */
const ERROR_TRACKING_WRITE_ROLES: ReadonlySet<string> = new Set([
  'admin',
  'platform_admin',
  'user',
])

/** Whether a role may change a project's error tracking. */
export function canWriteErrorTracking(
  role: string | null | undefined
): boolean {
  return typeof role === 'string' && ERROR_TRACKING_WRITE_ROLES.has(role)
}

/** Whether a signed-in user's effective role administers the instance. */
export function isInstanceAdmin(role: string | null | undefined): boolean {
  return typeof role === 'string' && INSTANCE_ADMIN_ROLES.has(role)
}

/**
 * The vault access log is admin-only on the server, like all of vault
 * management (`auth.is_admin()`): `platform_admin` is refused.
 */
export function canReadVaultAccessLog(
  role: string | null | undefined
): boolean {
  return role === 'admin'
}
