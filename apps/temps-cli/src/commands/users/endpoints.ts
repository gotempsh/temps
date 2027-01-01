// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * `temps users` commands that map one to one onto an API operation, declared
 * as typed tables (see `src/lib/endpoint.ts`).
 */

import type { Command } from 'commander'
import {
  changePasswordSelf,
  confirmSsoRoleElevation,
  disableMfa,
  dismissSsoRoleElevation,
  listSsoRoleElevations,
  resetUserSsoLink,
  revokeUserSessions,
  setupMfa,
  updateSelf,
  updateUser,
  verifyAndEnableMfa,
} from '../../api/sdk.gen.js'
import { endpoint, topGroup } from '../../lib/endpoint.js'

export function registerUsersEndpoints(program: Command): void {
  const group = topGroup(program, 'users', "users")

  endpoint(group, updateSelf, {
    name: "update-self",
    description: "Update current user's information",
    body: {
      email: 'string',
      name: 'string',
    },
  })

  endpoint(group, disableMfa, {
    name: "disable-mfa",
    description: "Disable mfa",
    body: {
      code: { kind: 'string', help: "TOTP code or recovery code" },
    },
    confirm: "This will disable mfa.",
  })

  endpoint(group, setupMfa, {
    name: "setup-mfa",
    description: "Setup mfa",
    body: {
      current_password: { kind: 'secret', help: "Required to enroll MFA on an account that has a password set" },
    },
  })

  endpoint(group, verifyAndEnableMfa, {
    name: "verify-and-enable-mfa",
    description: "Verify and enable mfa",
    body: {
      code: 'string!',
    },
  })

  endpoint(group, changePasswordSelf, {
    name: "change-password-self",
    description: "Change password self",
    body: {
      current_password: 'secret!',
      mfa_code: { kind: 'string', help: "TOTP code (or recovery code)" },
      new_password: 'secret!',
      revoke_other_sessions: { kind: 'bool', help: "When true, every session OTHER than the one making this request is revoked" },
    },
  })

  endpoint(group, updateUser, {
    name: "update",
    description: "Update user information (admin only)",
    path: { user_id: 'int' },
    body: {
      email: 'string',
      name: { kind: 'string', help: "Deprecated: the old name of 'username', still accepted" },
      username: { kind: 'string', help: "The new username, as in 'CreateUserRequest'" },
    },
  })

  endpoint(group, revokeUserSessions, {
    name: "sessions revoke",
    description: "Sign a user out everywhere: end every console session they have and any pending role request (admin only; their password, second factor, roles and API keys are kept)",
    path: { user_id: 'int' },
    confirm: "This signs the user out of every session.",
  })

  endpoint(group, resetUserSsoLink, {
    name: "sso-link reset",
    description: "Unlink the identity a user signs in with at one provider and end their sessions and any pending role request, so their next sign-in through that provider links an identity again (admin only; `settings oidc list-providers` shows the ids). The next sign-in must come within an hour to link an admin account through a provider that confirms admin access, so reset when the user is ready to sign in",
    path: { user_id: 'int', provider_id: 'int' },
    confirm: "This unlinks the user's identity at that provider and signs them out.",
  })

  endpoint(group, listSsoRoleElevations, {
    name: "role-requests list",
    description: "List privileged roles single sign-on asked for and is holding for an administrator to confirm",
    query: { page: 'int', page_size: 'int' },
  })

  endpoint(group, confirmSsoRoleElevation, {
    name: "role-requests confirm",
    description: "Grant the privileged role a user's single sign-on asked for. It replaces the user's roles: every other role they hold is removed, any change to their roles revokes their ingress login grants, and a newly granted role signs them out of every session so their next sign-in meets the requirements for it. Give the request_id from `role-requests list`: a request that was replaced since is refused (409)",
    path: { user_id: 'int', request_id: 'string' },
    confirm: "This grants the requested privileged role and removes every other role the user holds. Any change to their roles revokes their ingress login grants, and a newly granted role also signs them out everywhere.",
  })

  endpoint(group, dismissSsoRoleElevation, {
    name: "role-requests dismiss",
    description: "Dismiss a user's pending role request; they keep the role they hold. Give the request_id from `role-requests list`: a request that was replaced since is refused (409)",
    path: { user_id: 'int', request_id: 'string' },
  })
}
