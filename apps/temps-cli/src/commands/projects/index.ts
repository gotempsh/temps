// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { Command } from 'commander'
import { list } from './list.js'
import { create } from './create.js'
import { show } from './show.js'
import { remove } from './delete.js'
import { updateProjectAction, updateSettingsAction, updateGitAction, updateConfigAction } from './update.js'
import { projectSourceAction } from './source.js'
import { projectHostingAction } from './hosting.js'
import { projectContainerSecurityAction } from './container-security.js'
import { projectDeploymentAccessAction } from './deployment-access.js'
import { projectIdenticalBuildsAction } from './identical-builds.js'
import { projectGroupAction } from './group.js'
import { registerProjectSecretsCommands } from './secrets.js'
import { cloudflareCapabilityAction } from './cloudflare-capability.js'
import { CREATE_PROJECT_EXTRA, DEPLOYMENT_CONFIG_EXTRA, GIT_EXTRA, SETTINGS_EXTRA, UPDATE_PROJECT_EXTRA } from './field-flags.js'

export function registerProjectsCommands(program: Command): void {
  const projects = program
    .command('projects')
    .alias('project')
    .alias('p')
    .description(
      'Manage services: each one deployable app (the console calls these Services). ' +
        'To group services that ship together into a Project, as the console calls it, use `project-groups`.'
    )

  registerProjectSecretsCommands(projects)

  projects
    .command('list')
    .alias('ls')
    .description('List all services')
    .option('--json', 'Output in JSON format')
    .option('--page <n>', 'Page number')
    .option('--per-page <n>', 'Items per page')
    .option('--group <id>', 'Only services in this project group (its numeric ID)')
    .option('--ungrouped', 'Only services in no project group')
    .action(list)

  CREATE_PROJECT_EXTRA.addTo(
    projects
      .command('create')
      .alias('new')
      .description('Create a new service (git-based or manual deployment); add it to a project with `project-groups add`')
      .option('-n, --name <name>', 'Service name')
      .option('-d, --description <description>', 'Service description')
      .option('--repo <repository>', 'Repository in owner/name format (nested groups supported: group/subgroup/name)')
      .option('--branch <branch>', 'Git branch')
      .option('--directory <directory>', 'Root directory (relative to repo)')
      .option('--preset <preset>', 'Build preset slug, as listed by `temps presets list` (e.g., nextjs, vite, nixpacks-node, dockerfile)')
      .option('--connection <id>', 'Git connection ID')
      .option('--manual', 'Create a manual (non-git) service - deploy via Docker image or static files')
      .option(
        '--source-type <type>',
        'Manual deployment method: manual (flexible), docker_image, or static_files'
      )
      .option('--image <image>', 'Docker image for the first deployment (manual mode)')
      .option('--port <port>', 'Application/container port (manual mode, default: 3000); "none" for an app without a web page, such as a game server')
      .option('--external', 'The app runs elsewhere (Vercel, Netlify, a VPS): Temps only receives its telemetry and never deploys it (needs --name with --yes)')
      .option(
        '--delivery-provider <provider>',
        'Delivery provider for the new service: none, cloudflare or bunny (default: instance setting; see `projects cloudflare-capability`)'
      )
      .option(
        '--api-access <access>',
        'What its apps may do in the Temps API: none, full, or the features they use, e.g. flags,email (default: instance setting, full unless changed; change it later with `projects deployment-access`)'
      )
      .option('-y, --yes', 'Skip optional prompts (services, env vars, set-default)'),
  ).action(create)

  projects
    .command('cloudflare-capability')
    .alias('delivery-capability')
    .description('Show whether Cloudflare/Bunny delivery is ready and which one new services get by default')
    .option('--json', 'Output in JSON format')
    .action(cloudflareCapabilityAction)

  projects
    .command('show')
    .alias('get')
    .description('Show service details, including the project (group) it belongs to')
    .option('-p, --project <project>', 'Service slug or ID')
    .option('--json', 'Output in JSON format')
    .action(show)

  projects
    .command('group')
    .description('Show which project (group of services) a service belongs to')
    .option('-p, --project <project>', 'Service slug or ID')
    .option('--json', 'Output in JSON format')
    .action(projectGroupAction)

  UPDATE_PROJECT_EXTRA.addTo(
    projects
      .command('update')
      .alias('edit')
      .description('Update service name and description')
      .option('-p, --project <project>', 'Project slug or ID')
      .option('-n, --name <name>', 'New project name')
      .option('-d, --description <description>', 'New project description')
      .option('--json', 'Output in JSON format')
      .option('-y, --yes', 'Skip prompts, use provided values (for automation)'),
  ).action(updateProjectAction)

  SETTINGS_EXTRA.addTo(
    projects
      .command('settings')
      .description('Update service settings (name, slug, attack mode, preview environments, vulnerability scanning, image retention)')
      .option('-p, --project <project>', 'Project slug or ID')
      .option('--name <name>', 'Project display name (does not change the URL)')
      .option('--slug <slug>', 'Project URL slug')
      .option('--attack-mode', 'Enable attack mode (CAPTCHA protection)')
      .option('--no-attack-mode', 'Disable attack mode')
      .option('--preview-envs', 'Enable preview environments')
      .option('--no-preview-envs', 'Disable preview environments')
      .option(
        '--vulnerability-scanning',
        'Enable Trivy vulnerability scanning of deployed Docker images (post-deploy + daily)'
      )
      .option(
        '--no-vulnerability-scanning',
        'Disable vulnerability scanning'
      )
      .option(
        '--image-retention-hours <hours>',
        'Hours to keep built images before nightly cleanup removes them (1-8760). ' +
          'Images are needed to roll back, so this is the project rollback window'
      )
      .option(
        '--reset-image-retention',
        'Clear the per-project image retention override and use the system default'
      )
      .option('--json', 'Output in JSON format')
      .option('-y, --yes', 'Skip prompts (for automation)'),
  ).action(updateSettingsAction)

  GIT_EXTRA.addTo(
    projects
      .command('git')
      .description('Update git repository settings')
      .option('-p, --project <project>', 'Project slug or ID')
      .option('--owner <owner>', 'Repository owner')
      .option('--repo <repo>', 'Repository name')
      .option('--branch <branch>', 'Main branch')
      .option('--directory <directory>', 'App directory path')
      .option('--preset <preset>', 'Build preset slug, as listed by `temps presets list` (e.g., nextjs, vite, nixpacks-node, dockerfile)')
      .option('--connection <id>', 'Git connection ID (links the project to an actual clone-access connection; omit to leave the existing connection unchanged)')
      .option('--json', 'Output in JSON format')
      .option('-y, --yes', 'Skip prompts, use provided/existing values (for automation)'),
  ).action(updateGitAction)

  projects
    .command('source')
    .description('Show or change how a service is deployed (primary source, and whether it also accepts `drop` uploads)')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--type <type>', 'Set the primary source: docker_image, static_files, uploaded_source or manual (use `projects git` to switch to git)')
    .option('--allow-alternate', 'Also accept an uploaded source archive from `drop`, keeping the current source as default')
    .option('--no-allow-alternate', 'Only deploy from the configured source')
    .option('--json', 'Output in JSON format')
    .action(projectSourceAction)

  projects
    .command('hosting [hosting]')
    .description('Show or set whether Temps runs the app (hosted) or it runs elsewhere (external, labelled External and never deployed)')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--json', 'Output in JSON format')
    .action(projectHostingAction)

  projects
    .command('container-security')
    .description('Show or change what the project\'s deployment containers may do: the Linux capabilities they get back (only NET_BIND_SERVICE can be allowed; microVMs are not affected), a read-only root filesystem, and whether an image that runs as root is refused (Compose services are not affected)')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--allow <capabilities...>', 'Allow these capabilities, e.g. NET_BIND_SERVICE (asks for confirmation)')
    .option('--remove <capabilities...>', 'Stop allowing these capabilities')
    .option('--read-only-root', 'Make the root filesystem read-only, except /tmp and volumes (a deployment that runs in a microVM is refused while this is on)')
    .option('--no-read-only-root', 'Make the root filesystem writable again')
    .option('--writable-path <paths...>', 'Read-only root filesystem with these folders writable too, e.g. /run (replaces the saved ones)')
    .option('--refuse-root-images', 'Fail a deployment whose image runs as root, or whose user cannot be told')
    .option('--no-refuse-root-images', 'Deploy images that run as root again, with a warning')
    .option('--json', 'Output in JSON format')
    .option('-y, --yes', 'Skip the confirmation (for automation)')
    .action(projectContainerSecurityAction)

  projects
    .command('deployment-access')
    .description(
      'Show or change what the project\'s apps may do in the Temps API with the TEMPS_API_TOKEN deploys give them: nothing, only the features they use, or everything. Their telemetry keeps arriving either way'
    )
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--mode <mode>', 'none, features or full (the default for new projects)')
    .option('--features <list>', 'Comma-separated features the apps use, all of them, as the list replaces the one before: visitors, analytics, email, ai, flags, kv, blob, source_maps')
    .option('--json', 'Output in JSON format')
    .option('-y, --yes', 'Skip the confirmation (for automation)')
    .action(projectDeploymentAccessAction)

  projects
    .command('identical-builds')
    .description(
      'Show or change what the project\'s builds do when an identical build (same repository, commit, build path and build-time values) is already running: build in parallel, queue, or build once and share the image'
    )
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--mode <mode>', 'parallel (default), queue or share')
    .option('--scope <scope>', 'Which builds wait for each other: source (same repository and path, the default) or fingerprint (only identical builds)')
    .option('--json', 'Output in JSON format')
    .action(projectIdenticalBuildsAction)

  DEPLOYMENT_CONFIG_EXTRA.addTo(
    projects
      .command('config')
      .description('Update deployment configuration (resources, replicas)')
      .option('-p, --project <project>', 'Project slug or ID')
      .option('--replicas <n>', 'Number of container replicas')
      .option('--cpu-limit <limit>', 'CPU limit in cores (e.g., 0.5, 1, 2)')
      .option('--memory-limit <limit>', 'Memory limit in MB')
      .option('--auto-deploy', 'Enable automatic deployments')
      .option('--no-auto-deploy', 'Disable automatic deployments')
      .option('--request-timeout <seconds>', 'Default timeout for regular HTTP requests, in seconds')
      .option('--sse-idle-timeout <seconds>', 'Default idle timeout for SSE streams, in seconds')
      .option('--websocket-idle-timeout <seconds>', 'Default idle timeout for WebSocket connections, in seconds')
      .option('--json', 'Output in JSON format')
      .option('-y, --yes', 'Skip prompts (for automation)'),
  ).action(updateConfigAction)

  projects
    .command('delete')
    .alias('rm')
    .description('Delete a service')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('-f, --force', 'Skip confirmation')
    .option('-y, --yes', 'Skip confirmation (alias for --force)')
    .action(remove)
}
