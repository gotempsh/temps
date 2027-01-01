// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { Command } from 'commander'
import {
  addTeamMember,
  createTeam,
  deleteTeam,
  getMyProjectAccess,
  getProjects,
  grantDirectAccess,
  listProjectPeople,
  lookupProjectUser,
  revokeDirectAccess,
  updateDirectAccess,
  getTeam,
  getTeamMember,
  getProjectAccess,
  grantProjectAccess,
  listProjectAccess,
  listTeamMembers,
  listTeamProjects,
  listTeams,
  listUsers,
  removeTeamMember,
  revokeProjectAccess,
  updateProjectAccess,
  updateTeam,
  updateTeamMemberRole,
} from '../../api/sdk.gen.js'
import { endpoint } from '../../lib/endpoint.js'
import type {
  ProjectAccessResponse,
  ProjectPersonResponse,
  TeamMemberResponse,
  TeamResponse,
  TeamRole
} from '../../api/types.gen.js'
import { requireProjectSlug } from '../../config/resolve-project.js'
import { requireAuth } from '../../config/store.js'
import { client, getErrorMessage, setupClient } from '../../lib/api-client.js'
import { colors, header, icons, info, json, keyValue, newline, success, warning, failure, cancelled } from '../../ui/output.js'
import { promptConfirm, promptSelect, promptText } from '../../ui/prompts.js'
import { withSpinner } from '../../ui/spinner.js'
import { printTable, type TableColumn } from '../../ui/table.js'
import { parseIntegerFlag } from '../../lib/project-id.js'

const TEAM_ROLES: TeamRole[] = ['owner', 'admin', 'deployer', 'viewer']

/**
 * What each role actually restricts today — deliberately not "read-only" /
 * "full control". Roles narrow deployments, environments and env vars,
 * project settings, domains, and project deletion; anything outside that
 * set still follows the member's instance-wide role. Overstating a role
 * changes what an operator grants, so the labels state the enforced scope.
 */
const ROLE_HINTS: Record<TeamRole, string> = {
  owner:
    'deploy, manage environments/env vars/secrets/settings/domains, and delete the project',
  admin:
    'deploy, manage environments/env vars/secrets/settings/domains; cannot delete the project',
  deployer:
    'deploy, and create or change environments, env vars and secrets; cannot delete them, or change settings or domains',
  viewer:
    'cannot deploy, or change environments, env vars, secrets, settings or domains'
}

/** Printed alongside interactive role pickers. */
export const ROLE_ENFORCEMENT_NOTE =
  'Roles restrict deployments, changes to environments, their variables and ' +
  'secrets, project settings, domains, container terminals and commands, ' +
  'and project deletion. Other actions ' +
  "follow the member's instance-wide role."

interface JsonOption {
  json?: boolean
}

interface ProjectOption extends JsonOption {
  project?: string
}

export function registerTeamsCommands(program: Command): void {
  const teams = program
    .command('teams')
    .description('Manage teams and project access')

  teams
    .command('list')
    .alias('ls')
    .description('List all teams')
    .option('--page <n>', 'Page of 100 teams (default: 1)')
    .option('--json', 'Output in JSON format')
    .action(listTeamsAction)

  teams
    .command('create')
    .alias('add')
    .description('Create a new team')
    .option('-n, --name <name>', 'Team name')
    .option('-s, --slug <slug>', 'URL-safe slug ([a-z0-9-]+)')
    .option('-d, --description <description>', 'Team description')
    .option('--json', 'Output in JSON format')
    .action(createTeamAction)

  teams
    .command('show <team>')
    .description('Show a team with its members and projects')
    .option('--json', 'Output in JSON format')
    .action(showTeamAction)

  teams
    .command('update <team>')
    .description('Update a team name or description')
    .option('-n, --name <name>', 'New team name')
    .option('-d, --description <description>', 'New description')
    .option('--json', 'Output in JSON format')
    .action(updateTeamAction)

  teams
    .command('delete <team>')
    .alias('rm')
    .description('Delete a team (removes its members and project grants)')
    .option('-y, --yes', 'Skip confirmation')
    .action(deleteTeamAction)

  // --- members ---

  const members = teams
    .command('members')
    .description('Manage team membership')

  endpoint(members, getTeamMember, {
    name: 'get',
    description: "Show one member of a team",
    path: { team_id: 'int', user_id: 'int' },
  })

  members
    .command('list <team>')
    .alias('ls')
    .description('List a team\'s members')
    .option('--json', 'Output in JSON format')
    .action(listMembersAction)

  members
    .command('add <team>')
    .description('Add a user to a team')
    .option('-u, --user <user>', 'User id or email')
    .option('-r, --role <role>', `Team role (${TEAM_ROLES.join('|')})`)
    .option('--json', 'Output in JSON format')
    .action(addMemberAction)

  members
    .command('set-role <team>')
    .description('Change a member\'s role in the team')
    .option('-u, --user <user>', 'User id or email')
    .option('-r, --role <role>', `Team role (${TEAM_ROLES.join('|')})`)
    .option('--json', 'Output in JSON format')
    .action(setMemberRoleAction)

  members
    .command('remove <team>')
    .alias('rm')
    .description('Remove a user from a team')
    .option('-u, --user <user>', 'User id or email')
    .option('-y, --yes', 'Skip confirmation')
    .action(removeMemberAction)

  // --- project access ---

  const access = program
    .command('access')
    .description('Manage which teams can reach a project')

  access
    .command('list')
    .alias('ls')
    .description('List the teams granted access to a project')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--json', 'Output in JSON format')
    .action(listAccessAction)

  access
    .command('grant <team>')
    .description('Grant a team access to a project')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('-r, --role <role>', `Role the team holds on the project (${TEAM_ROLES.join('|')})`)
    .option('--json', 'Output in JSON format')
    .action(grantAccessAction)

  access
    .command('show <team>')
    .alias('get')
    .description("Show a team's grant on a project")
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--json', 'Output in JSON format')
    .action(showAccessAction)

  access
    .command('set-role <team>')
    .description("Change the role of a team's existing grant on a project")
    .option('-p, --project <project>', 'Project slug or ID')
    .option('-r, --role <role>', `New role (${TEAM_ROLES.join('|')})`)
    .option('--json', 'Output in JSON format')
    .action(setAccessRoleAction)

  access
    .command('revoke <team>')
    .description('Revoke a team\'s access to a project')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('-y, --yes', 'Skip confirmation')
    .action(revokeAccessAction)

  // --- people with direct access ---

  access
    .command('me')
    .description('Show your role and permissions on a project')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--json', 'Output in JSON format')
    .action(myAccessAction)

  access
    .command('people')
    .description('List everyone who can reach a project, and how')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--page <page>', 'Page number', '1')
    .option('--page-size <size>', 'Results per page (max 100)', '20')
    .option('--json', 'Output in JSON format')
    .action(listPeopleAction)

  access
    .command('lookup')
    .description('Find someone to share a project with, by exact email or name')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--email <email>', 'Their email address')
    .option('--name <name>', 'Their exact display name')
    .option('--json', 'Output in JSON format')
    .action(lookupPersonAction)

  access
    .command('share <person>')
    .description('Give one person access to a project (user id, email or exact name)')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('-r, --role <role>', `Their role on the project (${TEAM_ROLES.join('|')})`)
    .option('--json', 'Output in JSON format')
    .action(sharePersonAction)

  access
    .command('change <person>')
    .description("Change a person's role on a project")
    .option('-p, --project <project>', 'Project slug or ID')
    .option('-r, --role <role>', `New role (${TEAM_ROLES.join('|')})`)
    .option('--json', 'Output in JSON format')
    .action(changePersonAction)

  access
    .command('unshare <person>')
    .description("Take away a person's direct access to a project")
    .option('-p, --project <project>', 'Project slug or ID')
    .option('-y, --yes', 'Skip confirmation')
    .action(unsharePersonAction)
}

// ---------------------------------------------------------------------------
// Resolution helpers
//
// Every id argument accepts a human-friendly alias (team slug, user email,
// project slug) so nobody has to look up a numeric id first.
// ---------------------------------------------------------------------------

async function fetchTeams(page?: number): Promise<TeamResponse[]> {
  const { data, error } = await listTeams({ client, query: { page_size: 100, ...(page !== undefined && { page }) } })
  if (error) {
    throw new Error(getErrorMessage(error))
  }
  return data?.teams ?? []
}

export async function resolveTeamId(teamRef: string): Promise<number> {
  if (/^\d+$/.test(teamRef)) {
    return Number(teamRef)
  }
  const teams = await fetchTeams()
  const match = teams.find((t) => t.slug === teamRef || t.name === teamRef)
  if (!match) {
    throw new Error(
      `No team matches '${teamRef}'. Known slugs: ${teams.map((t) => t.slug).join(', ') || '(none)'}`
    )
  }
  return match.id
}

export async function resolveUserId(userRef: string): Promise<number> {
  if (/^\d+$/.test(userRef)) {
    return Number(userRef)
  }
  const { data, error } = await listUsers({ client, query: { include_deleted: false } })
  if (error) {
    throw new Error(getErrorMessage(error))
  }
  const users = data ?? []
  const match = users.find((u) => u.user.email === userRef || u.user.name === userRef)
  if (!match) {
    throw new Error(`No user matches '${userRef}' (expected a user id or email)`)
  }
  return match.user.id
}

/**
 * The access endpoints take a numeric project id, so a slug has to be
 * resolved before the call rather than passed through.
 */
export async function resolveProjectId(flagValue?: string): Promise<number> {
  const { slug } = await requireProjectSlug(flagValue)
  if (/^\d+$/.test(slug)) {
    return Number(slug)
  }
  const { data, error } = await getProjects({ client, query: { per_page: 100 } })
  if (error) {
    throw new Error(getErrorMessage(error))
  }
  const projects = data?.projects ?? []
  const match = projects.find((p) => p.slug === slug || p.name === slug)
  if (!match) {
    throw new Error(`No project matches '${slug}'`)
  }
  return match.id
}

export function parseRole(value: string): TeamRole {
  const role = value.toLowerCase() as TeamRole
  if (!TEAM_ROLES.includes(role)) {
    throw new Error(`Invalid role '${value}'. Expected one of: ${TEAM_ROLES.join(', ')}`)
  }
  return role
}

/** What the interactive role pickers offer, with what each role restricts. */
export function roleChoices(): { name: string; value: TeamRole }[] {
  return TEAM_ROLES.map((r) => ({ name: `${r} — ${ROLE_HINTS[r]}`, value: r }))
}

async function promptRole(message: string): Promise<TeamRole> {
  info(ROLE_ENFORCEMENT_NOTE)
  return (await promptSelect({
    message,
    choices: roleChoices()
  })) as TeamRole
}

/**
 * The body of a team update: only what was asked for. The API keeps an
 * absent description and clears it on `null` or `""`, so a rename must not
 * send `description: null`.
 */
export function buildTeamUpdateBody(options: {
  name?: string
  description?: string
}): { name?: string; description?: string } {
  return {
    ...(options.name ? { name: options.name } : {}),
    ...(options.description !== undefined ? { description: options.description } : {}),
  }
}

export function slugify(name: string): string {
  return name
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, '-')
    .replace(/^-+|-+$/g, '')
    .slice(0, 64)
}

// ---------------------------------------------------------------------------
// Teams
// ---------------------------------------------------------------------------

async function listTeamsAction(options: JsonOption & { page?: string }): Promise<void> {
  const page = options.page === undefined ? undefined : parseIntegerFlag(options.page, '--page', 1)
  await requireAuth()
  await setupClient()

  const teams = await withSpinner('Fetching teams...', () => fetchTeams(page))

  if (options.json) {
    json(teams)
    return
  }

  newline()
  header(`${icons.info} Teams (${teams.length})`)

  if (teams.length === 0) {
    info('No teams yet')
    info('Run: bunx @temps-sdk/cli teams create --name "Platform" --slug platform')
    newline()
    return
  }

  const columns: TableColumn<TeamResponse>[] = [
    { header: 'ID', key: 'id', width: 6 },
    { header: 'Name', key: 'name', color: (v) => colors.bold(v) },
    { header: 'Slug', key: 'slug' },
    { header: 'Description', accessor: (t) => t.description ?? '—' }
  ]

  printTable(teams, columns, { style: 'minimal' })
  newline()
}

async function createTeamAction(options: {
  name?: string
  slug?: string
  description?: string
} & JsonOption): Promise<void> {
  await requireAuth()
  await setupClient()

  const name = options.name || (await promptText({ message: 'Team name', required: true }))
  const slug = options.slug || (await promptText({ message: 'Slug', default: slugify(name) }))
  const description = options.description

  const team = await withSpinner('Creating team...', async () => {
    const { data, error } = await createTeam({
      client,
      body: { name, slug, description: description ?? null }
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data!
  })

  if (options.json) {
    json(team)
    return
  }

  newline()
  success(`Created team '${team.name}' (id ${team.id})`)
  info(
    `Grant it a project: bunx @temps-sdk/cli access grant ${team.slug} --project <project> --role deployer`
  )
  newline()
}

async function showTeamAction(teamRef: string, options: JsonOption): Promise<void> {
  await requireAuth()
  await setupClient()

  const result = await withSpinner('Fetching team...', async () => {
    const teamId = await resolveTeamId(teamRef)
    const [teamRes, membersRes, projectsRes] = await Promise.all([
      getTeam({ client, path: { team_id: teamId } }),
      listTeamMembers({ client, path: { team_id: teamId } }),
      listTeamProjects({ client, path: { team_id: teamId } })
    ])
    if (teamRes.error) throw new Error(getErrorMessage(teamRes.error))
    if (membersRes.error) throw new Error(getErrorMessage(membersRes.error))
    if (projectsRes.error) throw new Error(getErrorMessage(projectsRes.error))
    return {
      team: teamRes.data!,
      members: membersRes.data ?? [],
      projects: projectsRes.data ?? []
    }
  })

  if (options.json) {
    json(result)
    return
  }

  const { team, members, projects } = result

  newline()
  header(`${icons.info} ${team.name}`)
  keyValue('ID', team.id)
  keyValue('Slug', team.slug)
  keyValue('Description', team.description ?? '—')

  newline()
  header(`Members (${members.length})`)
  if (members.length === 0) {
    info('No members')
  } else {
    printTable(
      members,
      [
        { header: 'User', accessor: (m) => m.user_name ?? `#${m.user_id}` },
        { header: 'Email', accessor: (m) => m.user_email ?? '—' },
        { header: 'Role', key: 'role' }
      ] as TableColumn<TeamMemberResponse>[],
      { style: 'minimal' }
    )
  }

  newline()
  header(`Projects (${projects.length})`)
  if (projects.length === 0) {
    info('This team has not been granted access to any project')
  } else {
    printTable(
      projects,
      [
        { header: 'Project ID', key: 'project_id', width: 12 },
        { header: 'Role', key: 'role' }
      ] as TableColumn<ProjectAccessResponse>[],
      { style: 'minimal' }
    )
  }
  newline()
}

async function updateTeamAction(
  teamRef: string,
  options: { name?: string; description?: string } & JsonOption
): Promise<void> {
  await requireAuth()
  await setupClient()

  if (!options.name && options.description === undefined) {
    failure('Nothing to update — pass --name and/or --description')
    return
  }

  const team = await withSpinner('Updating team...', async () => {
    const teamId = await resolveTeamId(teamRef)
    const { data, error } = await updateTeam({
      client,
      path: { team_id: teamId },
      body: buildTeamUpdateBody(options)
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data!
  })

  if (options.json) {
    json(team)
    return
  }

  newline()
  success(`Updated team '${team.name}'`)
  newline()
}

async function deleteTeamAction(teamRef: string, options: { yes?: boolean }): Promise<void> {
  await requireAuth()
  await setupClient()

  const teamId = await resolveTeamId(teamRef)

  if (!options.yes) {
    const confirmed = await promptConfirm({
      message: `Delete team '${teamRef}'? Its members lose access to every project granted through it.`,
      default: false
    })
    if (!confirmed) {
      cancelled()
      return
    }
  }

  await withSpinner('Deleting team...', async () => {
    const { error } = await deleteTeam({ client, path: { team_id: teamId } })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
  })

  newline()
  success(`Deleted team '${teamRef}'`)
  newline()
}

// ---------------------------------------------------------------------------
// Members
// ---------------------------------------------------------------------------

async function listMembersAction(teamRef: string, options: JsonOption): Promise<void> {
  await requireAuth()
  await setupClient()

  const members = await withSpinner('Fetching members...', async () => {
    const teamId = await resolveTeamId(teamRef)
    const { data, error } = await listTeamMembers({ client, path: { team_id: teamId } })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data ?? []
  })

  if (options.json) {
    json(members)
    return
  }

  newline()
  header(`${icons.info} Members of '${teamRef}' (${members.length})`)
  if (members.length === 0) {
    info('No members')
    info(
      `Run: bunx @temps-sdk/cli teams members add ${teamRef} --user someone@example.com --role viewer`
    )
    newline()
    return
  }

  printTable(
    members,
    [
      { header: 'User ID', key: 'user_id', width: 9 },
      { header: 'Name', accessor: (m) => m.user_name ?? '—' },
      { header: 'Email', accessor: (m) => m.user_email ?? '—' },
      { header: 'Role', key: 'role' }
    ] as TableColumn<TeamMemberResponse>[],
    { style: 'minimal' }
  )
  newline()
}

async function addMemberAction(
  teamRef: string,
  options: { user?: string; role?: string } & JsonOption
): Promise<void> {
  await requireAuth()
  await setupClient()

  const userRef = options.user || (await promptText({ message: 'User id or email', required: true }))
  const role = options.role ? parseRole(options.role) : await promptRole('Role in this team')

  const member = await withSpinner('Adding member...', async () => {
    const [teamId, userId] = await Promise.all([resolveTeamId(teamRef), resolveUserId(userRef)])
    const { data, error } = await addTeamMember({
      client,
      path: { team_id: teamId },
      body: { user_id: userId, role }
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data!
  })

  if (options.json) {
    json(member)
    return
  }

  newline()
  success(`Added ${member.user_email ?? `user #${member.user_id}`} to '${teamRef}' as ${role}`)
  newline()
}

async function setMemberRoleAction(
  teamRef: string,
  options: { user?: string; role?: string } & JsonOption
): Promise<void> {
  await requireAuth()
  await setupClient()

  const userRef = options.user || (await promptText({ message: 'User id or email', required: true }))
  const role = options.role ? parseRole(options.role) : await promptRole('New role in this team')

  const member = await withSpinner('Updating member role...', async () => {
    const [teamId, userId] = await Promise.all([resolveTeamId(teamRef), resolveUserId(userRef)])
    const { data, error } = await updateTeamMemberRole({
      client,
      path: { team_id: teamId, user_id: userId },
      body: { role }
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data!
  })

  if (options.json) {
    json(member)
    return
  }

  newline()
  success(
    `${member.user_email ?? `User #${member.user_id}`} is now ${member.role} in '${teamRef}'`
  )
  newline()
}

async function removeMemberAction(
  teamRef: string,
  options: { user?: string; yes?: boolean }
): Promise<void> {
  await requireAuth()
  await setupClient()

  const userRef = options.user || (await promptText({ message: 'User id or email', required: true }))
  const [teamId, userId] = await Promise.all([resolveTeamId(teamRef), resolveUserId(userRef)])

  if (!options.yes) {
    const confirmed = await promptConfirm({
      message: `Remove ${userRef} from '${teamRef}'?`,
      default: false
    })
    if (!confirmed) {
      cancelled()
      return
    }
  }

  await withSpinner('Removing member...', async () => {
    const { error } = await removeTeamMember({
      client,
      path: { team_id: teamId, user_id: userId }
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
  })

  newline()
  success(`Removed ${userRef} from '${teamRef}'`)
  newline()
}

// ---------------------------------------------------------------------------
// Project access
// ---------------------------------------------------------------------------

async function listAccessAction(options: ProjectOption): Promise<void> {
  await requireAuth()
  await setupClient()

  const result = await withSpinner('Fetching project access...', async () => {
    const projectId = await resolveProjectId(options.project)
    const [accessRes, teams] = await Promise.all([
      listProjectAccess({ client, path: { project_id: projectId } }),
      fetchTeams()
    ])
    if (accessRes.error) {
      throw new Error(getErrorMessage(accessRes.error))
    }
    return { grants: accessRes.data ?? [], teams, projectId }
  })

  if (options.json) {
    json(result.grants)
    return
  }

  const teamName = (id: number) => result.teams.find((t) => t.id === id)?.name ?? `#${id}`

  newline()
  header(`${icons.info} Team access for project ${result.projectId} (${result.grants.length})`)
  if (result.grants.length === 0) {
    info('No team grants — this project is visible to every user with project permissions')
    info('Adding the first grant is what restricts it to specific teams')
    newline()
    return
  }

  printTable(
    result.grants,
    [
      { header: 'Team', accessor: (g) => teamName(g.team_id) },
      { header: 'Team ID', key: 'team_id', width: 9 },
      { header: 'Role', key: 'role' }
    ] as TableColumn<ProjectAccessResponse>[],
    { style: 'minimal' }
  )
  newline()
}

async function grantAccessAction(
  teamRef: string,
  options: { role?: string } & ProjectOption
): Promise<void> {
  await requireAuth()
  await setupClient()

  const role = options.role ? parseRole(options.role) : await promptRole('Role this team holds on the project')

  const grant = await withSpinner('Granting access...', async () => {
    const [projectId, teamId] = await Promise.all([
      resolveProjectId(options.project),
      resolveTeamId(teamRef)
    ])
    const { data, error } = await grantProjectAccess({
      client,
      path: { project_id: projectId },
      body: { team_id: teamId, role }
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
    return data!
  })

  if (options.json) {
    json(grant)
    return
  }

  newline()
  success(`Granted '${teamRef}' ${role} access to project ${grant.project_id}`)
  info(
    'This project is now restricted to the teams listed in: bunx @temps-sdk/cli access list'
  )
  newline()
}

async function showAccessAction(
  teamRef: string,
  options: { json?: boolean } & ProjectOption
): Promise<void> {
  await requireAuth()
  await setupClient()

  const [projectId, teamId] = await Promise.all([
    resolveProjectId(options.project),
    resolveTeamId(teamRef)
  ])
  const { data, error } = await getProjectAccess({
    client,
    path: { project_id: projectId, team_id: teamId }
  })
  if (error || !data) {
    throw new Error(getErrorMessage(error))
  }

  if (options.json) {
    json(data)
    return
  }

  newline()
  info(`'${teamRef}' holds ${data.role} on project ${data.project_id}`)
  newline()
}

async function setAccessRoleAction(
  teamRef: string,
  options: { role?: string; json?: boolean } & ProjectOption
): Promise<void> {
  await requireAuth()
  await setupClient()

  const role = options.role ? parseRole(options.role) : await promptRole('New role for this team on the project')

  const grant = await withSpinner('Changing role...', async () => {
    const [projectId, teamId] = await Promise.all([
      resolveProjectId(options.project),
      resolveTeamId(teamRef)
    ])
    const { data, error } = await updateProjectAccess({
      client,
      path: { project_id: projectId, team_id: teamId },
      body: { role }
    })
    if (error || !data) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  if (options.json) {
    json(grant)
    return
  }

  newline()
  success(`'${teamRef}' now holds ${grant.role} on project ${grant.project_id}`)
  newline()
}

async function revokeAccessAction(
  teamRef: string,
  options: { yes?: boolean } & ProjectOption
): Promise<void> {
  await requireAuth()
  await setupClient()

  const [projectId, teamId] = await Promise.all([
    resolveProjectId(options.project),
    resolveTeamId(teamRef)
  ])

  if (!options.yes) {
    const confirmed = await promptConfirm({
      message: `Revoke '${teamRef}' access to project ${projectId}?`,
      default: false
    })
    if (!confirmed) {
      cancelled()
      return
    }
  }

  await withSpinner('Revoking access...', async () => {
    const { error } = await revokeProjectAccess({
      client,
      path: { project_id: projectId, team_id: teamId }
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
  })

  newline()
  success(`Revoked '${teamRef}' access to project ${projectId}`)
  warning('Removing the last grant makes this project unrestricted again')
  newline()
}

// ---------------------------------------------------------------------------
// People with direct access
//
// A project's owners and admins manage these; none of it needs an instance
// administrator, so a person is found through the project's own lookup, not
// the admin-only user list.
// ---------------------------------------------------------------------------

/** How a person argument is looked up: by id, email, or exact name. */
export function personQuery(ref: string): { user_id: number } | { email: string } | { name: string } {
  const value = ref.trim()
  if (/^\d+$/.test(value)) {
    return { user_id: Number(value) }
  }
  return value.includes('@') ? { email: value } : { name: value }
}

async function resolvePersonId(projectId: number, ref: string): Promise<number> {
  const query = personQuery(ref)
  if ('user_id' in query) {
    return query.user_id
  }
  const { data, error } = await lookupProjectUser({
    client,
    path: { project_id: projectId },
    query
  })
  if (error || !data) {
    throw new Error(getErrorMessage(error))
  }
  return data.id
}

async function myAccessAction(options: ProjectOption): Promise<void> {
  await requireAuth()
  await setupClient()
  const projectId = await resolveProjectId(options.project)
  const { data, error } = await getMyProjectAccess({ client, path: { project_id: projectId } })
  if (error || !data) {
    throw new Error(getErrorMessage(error))
  }
  if (options.json) {
    json(data)
    return
  }
  newline()
  header(`${icons.info} Your access to project ${projectId}`)
  keyValue('Role', data.role ?? 'none')
  keyValue('Restricted', data.restricted ? 'yes' : 'no, open to everyone')
  keyValue('Can share', data.can_manage_access ? 'yes' : 'no')
  keyValue('Created it', data.is_creator ? 'yes' : 'no')
  if (data.is_instance_admin) {
    keyValue('Instance admin', 'yes')
  }
  keyValue('Permissions', data.permissions.join(', ') || '(none)')
  newline()
}

async function listPeopleAction(
  options: { page?: string; pageSize?: string } & ProjectOption
): Promise<void> {
  await requireAuth()
  await setupClient()
  const page = parseIntegerFlag(options.page ?? '1', '--page', 1)
  const page_size = parseIntegerFlag(options.pageSize ?? '20', '--page-size', 1, 100)
  const result = await withSpinner('Fetching people with access...', async () => {
    const projectId = await resolveProjectId(options.project)
    const { data, error } = await listProjectPeople({
      client,
      path: { project_id: projectId },
      query: { page, page_size }
    })
    if (error || !data) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })
  if (options.json) {
    json(result)
    return
  }
  newline()
  header(`${icons.info} People with access to project ${result.project_id} (${result.total})`)
  if (result.created_by) {
    info(`Created by ${result.created_by.name}`)
  }
  if (!result.restricted) {
    info('Not shared with anyone: everyone on this Temps can reach it')
    info('Share it with: bunx @temps-sdk/cli access share <email> --role viewer')
    newline()
    return
  }
  printTable(
    result.people,
    [
      { header: 'Name', accessor: (p) => p.user.name },
      { header: 'User ID', accessor: (p) => String(p.user.id), width: 9 },
      { header: 'Role', accessor: (p) => p.role ?? 'custom' },
      { header: 'Direct', accessor: (p) => p.direct_role ?? '-' },
      { header: 'Shared by', accessor: (p) => p.granted_by?.name ?? '-' },
      {
        header: 'Teams',
        accessor: (p) =>
          p.teams.map((t) => `${t.team_name} (${t.role ?? 'custom'})`).join(', ') || '-'
      }
    ] as TableColumn<ProjectPersonResponse>[],
    { style: 'minimal' }
  )
  newline()
}

async function lookupPersonAction(
  options: { email?: string; name?: string } & ProjectOption
): Promise<void> {
  await requireAuth()
  await setupClient()
  if (!options.email === !options.name) {
    throw new Error('Pass exactly one of --email or --name')
  }
  const projectId = await resolveProjectId(options.project)
  const { data, error } = await lookupProjectUser({
    client,
    path: { project_id: projectId },
    query: options.email ? { email: options.email } : { name: options.name }
  })
  if (error || !data) {
    throw new Error(getErrorMessage(error))
  }
  if (options.json) {
    json(data)
    return
  }
  newline()
  keyValue('User ID', String(data.id))
  keyValue('Name', data.name)
  newline()
}

async function sharePersonAction(
  personRef: string,
  options: { role?: string } & ProjectOption
): Promise<void> {
  await requireAuth()
  await setupClient()
  const role = options.role ? parseRole(options.role) : await promptRole('Their role on the project')
  const access = await withSpinner('Sharing...', async () => {
    const projectId = await resolveProjectId(options.project)
    const user_id = await resolvePersonId(projectId, personRef)
    const { data, error } = await grantDirectAccess({
      client,
      path: { project_id: projectId },
      body: { user_id, role }
    })
    if (error || !data) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })
  if (options.json) {
    json(access)
    return
  }
  newline()
  success(`Shared project ${access.project_id} with ${access.user.name} as ${access.role}`)
  newline()
}

async function changePersonAction(
  personRef: string,
  options: { role?: string } & ProjectOption
): Promise<void> {
  await requireAuth()
  await setupClient()
  const role = options.role ? parseRole(options.role) : await promptRole('Their new role on the project')
  const access = await withSpinner('Changing role...', async () => {
    const projectId = await resolveProjectId(options.project)
    const user_id = await resolvePersonId(projectId, personRef)
    const { data, error } = await updateDirectAccess({
      client,
      path: { project_id: projectId, user_id },
      body: { role }
    })
    if (error || !data) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })
  if (options.json) {
    json(access)
    return
  }
  newline()
  success(`${access.user.name} is now ${access.role} on project ${access.project_id}`)
  newline()
}

async function unsharePersonAction(
  personRef: string,
  options: { yes?: boolean } & ProjectOption
): Promise<void> {
  await requireAuth()
  await setupClient()
  const projectId = await resolveProjectId(options.project)
  const user_id = await resolvePersonId(projectId, personRef)
  if (!options.yes) {
    const confirmed = await promptConfirm({
      message: `Take away ${personRef}'s direct access to project ${projectId}?`,
      default: false
    })
    if (!confirmed) {
      cancelled()
      return
    }
  }
  await withSpinner('Removing access...', async () => {
    const { error } = await revokeDirectAccess({
      client,
      path: { project_id: projectId, user_id }
    })
    if (error) {
      throw new Error(getErrorMessage(error))
    }
  })
  newline()
  success(`Removed ${personRef}'s direct access to project ${projectId}`)
  newline()
}
