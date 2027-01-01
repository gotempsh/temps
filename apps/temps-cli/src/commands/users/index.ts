// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { Command } from 'commander'
import { requireAuth } from '../../config/store.js'
import { setupClient, client, getErrorMessage } from '../../lib/api-client.js'
import {
  assignRole,
  createUser,
  deleteUser,
  getCurrentUser,
  getUser,
  listUsers,
  removeRole,
  resetUserMfa,
  resetUserPassword,
  restoreUser,
} from '../../api/sdk.gen.js'
import { endpoint } from '../../lib/endpoint.js'
import type { RouteUserWithRoles } from '../../api/types.gen.js'
import { withSpinner } from '../../ui/spinner.js'
import { printTable, statusBadge, type TableColumn } from '../../ui/table.js'
import { promptText, promptPassword, promptConfirm, promptSelect } from '../../ui/prompts.js'
import { newline, header, icons, json, colors, success, info, warning, keyValue, failure, cancelled } from '../../ui/output.js'
import { addCredentialSources } from '../../lib/value-source.js'

// Matches crates/temps-entities/src/types.rs's RoleType enum exactly --
// the backend's FromStr only ever accepts "admin"/"user" and 400s
// ("Unsupported role") on anything else, including the "developer"/"viewer"
// values this list previously offered (those are TEAM roles, a distinct
// concept -- see registerTeamsCommands -- not instance-wide user roles).
const AVAILABLE_ROLES = ['admin', 'user']

interface CreateOptions {
  username?: string
  email?: string
  password?: string
  roles?: string
  mustChangePassword?: boolean
  yes?: boolean
}

interface RemoveOptions {
  id: string
  force?: boolean
  yes?: boolean
}

interface RestoreOptions {
  id: string
}

interface ResetPasswordOptions {
  id: string
  json?: boolean
  yes?: boolean
}

interface ResetMfaOptions {
  id: string
  json?: boolean
  yes?: boolean
}

interface RoleOptions {
  id: string
  add?: string
  remove?: string
  set?: string
}

type RolesInputResult = { roles: string[] } | { error: string }

export function parseRolesInput(rolesOption: string | undefined): RolesInputResult {
  let selectedRoles: string[] = []

  if (rolesOption) {
    selectedRoles = rolesOption.split(',').map(r => r.trim().toLowerCase())
    for (const role of selectedRoles) {
      if (!AVAILABLE_ROLES.includes(role)) {
        return { error: `Invalid role: ${role}. Available roles: ${AVAILABLE_ROLES.join(', ')}` }
      }
    }
  }

  if (selectedRoles.length === 0) {
    selectedRoles = ['user'] // Default role
  }

  return { roles: selectedRoles }
}

/**
 * Parse a user ID strictly. `parseInt` accepts a numeric prefix, so `12x` or
 * `12.9` would silently become user 12 -- and these commands delete users,
 * change roles and reset passwords, so a typo must never select someone else.
 */
export function parseUserId(raw: string): number | null {
  const trimmed = raw.trim()
  if (!/^[1-9]\d*$/.test(trimmed)) return null
  const id = Number(trimmed)
  return Number.isSafeInteger(id) && id <= 2147483647 ? id : null
}

export function registerUsersCommands(program: Command): void {
  const users = program
    .command('users')
    .description('Manage platform users')

  endpoint(users, getUser, {
    name: 'get',
    description: 'Show one platform user',
    path: { user_id: 'int' },
  })

  users
    .command('list')
    .alias('ls')
    .description('List all users')
    .option('--json', 'Output in JSON format')
    .action(listUsersAction)

  const createCommand = users
    .command('create')
    .alias('add')
    .description('Create a new user')
    .option('-u, --username <username>', 'Username')
    .option('-e, --email <email>', 'Email address')
    .option('-p, --password <password>', 'Password (if not provided, invite email will be sent)')
    .option('-r, --roles <roles>', 'Comma-separated roles (admin, user)')
    .option('--must-change-password', 'Make the user choose a new password at first sign-in')
    .option('-y, --yes', 'Skip confirmation prompts (for automation)')
    .action(createUserAction)
  addCredentialSources(createCommand, [{ flag: 'password', what: 'the password' }])

  users
    .command('me')
    .description('Show current user info')
    .option('--json', 'Output in JSON format')
    .action(showCurrentUser)

  users
    .command('remove')
    .alias('rm')
    .description('Remove a user')
    .requiredOption('--id <id>', 'User ID')
    .option('-f, --force', 'Skip confirmation')
    .option('-y, --yes', 'Skip confirmation prompts (alias for --force)')
    .action(removeUser)

  users
    .command('restore')
    .description('Restore a deleted user')
    .requiredOption('--id <id>', 'User ID')
    .action(restoreUserAction)

  users
    .command('reset-password')
    .description(
      "Reset another user's password to a generated temporary one. The user is signed out of every browser session and must choose a new password at next sign-in",
    )
    .requiredOption('--id <id>', 'User ID')
    .option('--json', 'Output in JSON format')
    .option('-y, --yes', 'Skip confirmation prompt (for automation)')
    .action(resetPasswordAction)

  users
    .command('reset-mfa')
    .description(
      "Remove another user's MFA (authenticator and recovery codes) after they lost both. The user is signed out of every session. Password sign-in is blocked when require_mfa_for_admins applies; arrange SSO access or a temporary policy change before resetting MFA. Otherwise, sign in with a password to enroll again",
    )
    .requiredOption('--id <id>', 'User ID')
    .option('--json', 'Output in JSON format')
    .option('-y, --yes', 'Skip confirmation prompt (for automation)')
    .action(resetMfaAction)

  users
    .command('role')
    .description('Manage user roles')
    .requiredOption('--id <id>', 'User ID')
    .option('--add <role>', 'Add a role to user')
    .option('--remove <role>', 'Remove a role from user')
    .option('--set <role>', 'Make this the only role of the user, in one step')
    .action(manageRoles)
}

async function listUsersAction(options: { json?: boolean }): Promise<void> {
  await requireAuth()
  await setupClient()

  const usersData = await withSpinner('Fetching users...', async () => {
    const { data, error } = await listUsers({
      client,
      query: {
        include_deleted: false,
      },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data ?? []
  })

  if (options.json) {
    json(usersData)
    return
  }

  newline()
  header(`${icons.info} Users (${usersData.length})`)

  if (usersData.length === 0) {
    info('No users found')
    newline()
    return
  }

  const columns: TableColumn<RouteUserWithRoles>[] = [
    { header: 'ID', accessor: (u) => u.user.id.toString(), width: 6 },
    { header: 'Username', accessor: (u) => u.user.username, color: (v) => colors.bold(v) },
    { header: 'Email', accessor: (u) => u.user.email || '-' },
    { header: 'Roles', accessor: (u) => u.roles.map(r => r.name).join(', ') || 'None' },
    { header: 'MFA', accessor: (u) => u.user.mfa_enabled ? 'Yes' : 'No', color: (v) => v === 'Yes' ? colors.success(v) : colors.muted(v) },
    { header: 'Status', accessor: (u) => u.user.deleted_at ? 'deleted' : 'active', color: (v) => statusBadge(v === 'active' ? 'active' : 'inactive') },
  ]

  printTable(usersData, columns, { style: 'minimal' })
  newline()
}

async function createUserAction(options: CreateOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  let username: string
  let email: string | null = null
  let password: string | null = null
  let selectedRoles: string[] = []

  // Check if automation mode (all required params provided)
  const isAutomation = options.yes && options.username

  if (isAutomation) {
    username = options.username!
    email = options.email || null
    password = options.password || null

    const rolesResult = parseRolesInput(options.roles)
    if ('error' in rolesResult) {
      failure(rolesResult.error)
      return
    }
    selectedRoles = rolesResult.roles
  } else {
    // Interactive mode
    username = options.username || await promptText({
      message: 'Username',
      required: true,
    })

    email = options.email || await promptText({
      message: 'Email (optional)',
      default: '',
    }) || null

    password = options.password || await promptPassword({
      message: 'Password (leave blank to send invite email)',
    }) || null

    let addMore = true

    while (addMore) {
      const role = await promptSelect({
        message: 'Add role',
        choices: AVAILABLE_ROLES.filter(r => !selectedRoles.includes(r)).map(r => ({
          name: r.charAt(0).toUpperCase() + r.slice(1),
          value: r,
        })),
      })
      selectedRoles.push(role)

      if (selectedRoles.length < AVAILABLE_ROLES.length) {
        addMore = await promptConfirm({
          message: 'Add another role?',
          default: false,
        })
      } else {
        addMore = false
      }
    }
  }

  await withSpinner('Creating user...', async () => {
    const { error } = await createUser({
      client,
      body: {
        username,
        email,
        password,
        roles: selectedRoles,
        ...(options.mustChangePassword && { must_change_password: true }),
      },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
  })

  success(`User "${username}" created successfully`)
  if (!password) {
    info('An invitation email will be sent to the user')
  }
}

async function showCurrentUser(options: { json?: boolean }): Promise<void> {
  await requireAuth()
  await setupClient()

  const user = await withSpinner('Fetching user info...', async () => {
    const { data, error } = await getCurrentUser({ client })
    if (error || !data) {
      throw new Error(getErrorMessage(error) ?? 'Failed to get current user')
    }
    return data
  })

  if (options.json) {
    json(user)
    return
  }

  newline()
  header(`${icons.info} Current User`)
  keyValue('ID', user.id)
  keyValue('Username', user.username)
  keyValue('Name', user.name || colors.muted('Not set'))
  keyValue('Email', user.email || colors.muted('Not set'))
  keyValue('MFA Enabled', user.mfa_enabled ? colors.success('Yes') : colors.muted('No'))
  newline()
}

async function removeUser(options: RemoveOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseUserId(options.id)
  if (id === null) {
    failure(`Invalid user ID: ${options.id}. Expected a positive whole number.`)
    // Nothing was done: fail so scripts checking the exit status notice.
    process.exitCode = 1
    return
  }

  const skipConfirmation = options.force || options.yes

  if (!skipConfirmation) {
    warning('This will delete the user and all associated data!')
    const confirmed = await promptConfirm({
      message: `Delete user with ID ${id}?`,
      default: false,
    })
    if (!confirmed) {
      cancelled()
      return
    }
  }

  await withSpinner('Deleting user...', async () => {
    const { error } = await deleteUser({
      client,
      path: { user_id: id },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
  })

  success('User deleted')
  info(`The user can be restored using: temps users restore --id ${id}`)
}

async function restoreUserAction(options: RestoreOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseUserId(options.id)
  if (id === null) {
    failure(`Invalid user ID: ${options.id}. Expected a positive whole number.`)
    // Nothing was done: fail so scripts checking the exit status notice.
    process.exitCode = 1
    return
  }

  await withSpinner('Restoring user...', async () => {
    const { error } = await restoreUser({
      client,
      path: { user_id: id },
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
  })

  success('User restored')
}

async function resetPasswordAction(options: ResetPasswordOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseUserId(options.id)
  if (id === null) {
    failure(`Invalid user ID: ${options.id}. Expected a positive whole number.`)
    // Nothing was done: fail so scripts checking the exit status notice.
    process.exitCode = 1
    return
  }

  if (!options.yes) {
    warning('Their current password stops working and they are signed out of every browser session. Their API keys keep working.')
    const confirmed = await promptConfirm({
      message: `Reset the password of user ${id}?`,
      default: false,
    })
    if (!confirmed) {
      cancelled()
      return
    }
  }

  const result = await withSpinner('Resetting password...', async () => {
    const { data, error } = await resetUserPassword({
      client,
      path: { user_id: id },
    })
    if (error || !data) {
      throw new Error(getErrorMessage(error) ?? 'Failed to reset password')
    }
    return data
  })

  if (options.json) {
    json(result)
    return
  }

  newline()
  success(`Password reset for user ${id}`)
  keyValue('Temporary password', colors.bold(result.temporary_password))
  newline()
  info('Share it through a channel you trust. It is shown only once and cannot be retrieved later.')
  info('The user must choose a new password the next time they sign in.')
  newline()
}

async function resetMfaAction(options: ResetMfaOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseUserId(options.id)
  if (id === null) {
    failure(`Invalid user ID: ${options.id}. Expected a positive whole number.`)
    // Nothing was done: fail so scripts checking the exit status notice.
    process.exitCode = 1
    return
  }

  if (!options.yes) {
    warning('Their authenticator, passkeys and recovery codes stop working and they are signed out of every session. Their password and API keys keep working.')
    const confirmed = await promptConfirm({
      message: `Reset the MFA of user ${id}?`,
      default: false,
    })
    if (!confirmed) {
      cancelled()
      return
    }
  }

  const result = await withSpinner('Resetting MFA...', async () => {
    const { data, error } = await resetUserMfa({
      client,
      path: { user_id: id },
    })
    if (error || !data) {
      throw new Error(getErrorMessage(error) ?? 'Failed to reset MFA')
    }
    return data
  })

  if (options.json) {
    json(result)
    return
  }

  newline()
  success(`MFA removed for user ${id}`)
  keyValue('Sessions signed out', String(result.sessions_revoked))
  newline()
  if (result.password_sign_in_blocked) {
    warning('This instance requires MFA for admins (require_mfa_for_admins), so this admin cannot sign in with a password until they enroll again. They can sign in through SSO, or turn the setting off until they have enrolled.')
  } else {
    info('They can sign in with their password and set up MFA again from their Account page.')
  }
  newline()
}

async function manageRoles(options: RoleOptions): Promise<void> {
  await requireAuth()
  await setupClient()

  const id = parseUserId(options.id)
  if (id === null) {
    failure(`Invalid user ID: ${options.id}. Expected a positive whole number.`)
    // Nothing was done: fail so scripts checking the exit status notice.
    process.exitCode = 1
    return
  }

  if (options.set) {
    if (options.add || options.remove) {
      failure('--set replaces every role, so it cannot be combined with --add or --remove.')
      process.exitCode = 1
      return
    }
    if (!AVAILABLE_ROLES.includes(options.set)) {
      failure(`Invalid role: ${options.set}. Available roles: ${AVAILABLE_ROLES.join(', ')}`)
      process.exitCode = 1
      return
    }

    await withSpinner(`Setting role "${options.set}"...`, async () => {
      const { error } = await assignRole({
        client,
        path: { user_id: id },
        body: {
          role_type: options.set!,
          replace_other_roles: true,
        },
      })
      if (error) {
        throw new Error(getErrorMessage(error))
      }
    })

    success(`"${options.set}" is now the only role of user ${id}`)
    return
  }

  if (options.add) {
    if (!AVAILABLE_ROLES.includes(options.add)) {
      failure(`Invalid role: ${options.add}. Available roles: ${AVAILABLE_ROLES.join(', ')}`)
      process.exitCode = 1
      return
    }

    await withSpinner(`Adding role "${options.add}"...`, async () => {
      const { error } = await assignRole({
        client,
        path: { user_id: id },
        body: {
          role_type: options.add!,
        },
      })
      if (error) {
        throw new Error(getErrorMessage(error))
      }
    })

    success(`Role "${options.add}" added to user ${id}`)
  }

  if (options.remove) {
    if (!AVAILABLE_ROLES.includes(options.remove)) {
      failure(`Invalid role: ${options.remove}. Available roles: ${AVAILABLE_ROLES.join(', ')}`)
      process.exitCode = 1
      return
    }

    await withSpinner(`Removing role "${options.remove}"...`, async () => {
      const { error } = await removeRole({
        client,
        path: {
          user_id: id,
          role_type: options.remove!,
        },
      })
      if (error) {
        throw new Error(getErrorMessage(error))
      }
    })

    success(`Role "${options.remove}" removed from user ${id}`)
  }

  if (!options.add && !options.remove) {
    info('Usage: temps users role --id <user_id> --set <role>, --add <role> or --remove <role>')
    info(`Available roles: ${AVAILABLE_ROLES.join(', ')}`)
  }
}
