// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { Command } from 'commander'
import { deploy } from './deploy.js'
import { deployStatic } from './deploy-static.js'
import { deployImage } from './deploy-image.js'
import { deployLocalImage } from './deploy-local-image.js'
import { list } from './list.js'
import { logs } from './logs.js'
import { rollback } from './rollback.js'
import { status } from './status.js'
import { drop } from './drop.js'
import { cancelDeploymentAction, pauseDeploymentAction, resumeDeploymentAction, teardownDeploymentAction } from './actions.js'
import { failureReportPreviewAction, failureReportSendAction } from './failure-report.js'
import { runtimeLogs } from '../runtime-logs.js'

export function registerDeployCommands(program: Command): void {
  program
    .command('drop <path>')
    .description('Detect and deploy a local source directory or ZIP without Git (a directory honours .gitignore and .tempsignore; a ZIP is uploaded as it is)')
    .option('--name <name>', 'Name for the new project (slugified automatically)')
    .option('--project <project>', 'Deploy into an existing project (slug or ID) instead of creating one')
    .option('--environment <env>', 'Target environment (requires --project, default: production)')
    .option('--preset <preset>', 'Select a detected preset')
    .option('--directory <directory>', 'Select a detected project root')
    .option('--no-wait', 'Do not wait for deployment to complete')
    .option('--timeout <seconds>', 'Deployment timeout', '600')
    .action(drop)

  // Main deploy command - git-based deployment
  program
    .command('deploy [project]')
    .description('Deploy a project from git')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('-e, --environment <env>', 'Target environment name')
    .option('--environment-id <id>', 'Target environment ID')
    .option('-b, --branch <branch>', 'Git branch to deploy')
    .option('-c, --commit <sha>', 'Specific commit SHA to deploy')
    .option('--no-wait', 'Do not wait for deployment to complete')
    .option('-y, --yes', 'Skip confirmation prompts (for automation)')
    .action((projectArg, options) => {
      // If project is passed as argument, use it
      if (projectArg && !options.project) {
        options.project = projectArg
      }
      return deploy(options)
    })

  // Static deployment - separate command
  program
    .command('deploy:static')
    .alias('deploy-static')
    .description('Deploy static files (tar.gz, zip, or directory)')
    .requiredOption('--path <path>', 'Path to static files archive or directory')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('-e, --environment <env>', 'Target environment name', 'production')
    .option('--environment-id <id>', 'Target environment ID')
    .option('--no-wait', 'Do not wait for deployment to complete')
    .option('-y, --yes', 'Skip confirmation prompts (for automation)')
    .option('--metadata <json>', 'Additional metadata (JSON format)')
    .option(
      '--health-check-path <path>',
      'HTTP health-check path (must start with "/", e.g. /api/healthz). Overrides .temps.yaml; also updates the uptime monitor.',
    )
    .option('--timeout <seconds>', 'Timeout in seconds for --wait', '300')
    .action(deployStatic)

  // Docker image deployment - separate command
  program
    .command('deploy:image')
    .alias('deploy-image')
    .description('Deploy a pre-built Docker image')
    .option('--image <image>', 'Docker image reference (e.g., ghcr.io/org/app:v1.0)')
    .option('--external-image-id <id>', 'Deploy an image already registered with Temps instead of --image')
    .option('--claim-local', "--image is on the platform host's Docker daemon, not in a registry: claim it")
    .option('-p, --project <project>', 'Project slug or ID')
    .option('-e, --environment <env>', 'Target environment name', 'production')
    .option('--environment-id <id>', 'Target environment ID')
    .option('--no-wait', 'Do not wait for deployment to complete')
    .option('-y, --yes', 'Skip confirmation prompts (for automation)')
    .option('--metadata <json>', 'Additional metadata (JSON format)')
    .option(
      '--health-check-path <path>',
      'HTTP health-check path (must start with "/", e.g. /api/healthz). Overrides .temps.yaml; also updates the uptime monitor.',
    )
    .option('--timeout <seconds>', 'Timeout in seconds for --wait', '300')
    .action(deployImage)

  // Local Docker image deployment - builds from Dockerfile, exports via docker save, and uploads
  program
    .command('deploy:local-image')
    .alias('deploy-local-image')
    .description('Build and deploy a local Docker image (or deploy existing image with --image)')
    .option('--image <image>', 'Use existing local image instead of building (skips build)')
    .option('-f, --dockerfile <path>', 'Path to Dockerfile', 'Dockerfile')
    .option('-c, --context <path>', 'Build context directory', '.')
    .option('--build-arg <arg...>', 'Build arguments (can be specified multiple times)')
    .option('--build-command <cmd>', "With no Dockerfile: the build command in the one generated from the project's preset")
    .option('--install-command <cmd>', 'With no Dockerfile: the install command in the generated one')
    .option('--output-dir <dir>', 'With no Dockerfile: the static output directory in the generated one')
    .option('--no-build', 'Skip building, requires --image')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('-e, --environment <env>', 'Target environment name', 'production')
    .option('--environment-id <id>', 'Target environment ID')
    .option('-t, --tag <tag>', 'Tag for the built/uploaded image')
    .option('--no-wait', 'Do not wait for deployment to complete')
    .option('-y, --yes', 'Skip confirmation prompts (for automation)')
    .option('--metadata <json>', 'Additional metadata (JSON format)')
    .option(
      '--health-check-path <path>',
      'HTTP health-check path (must start with "/", e.g. /api/healthz). Overrides .temps.yaml; also updates the uptime monitor.',
    )
    .option('--timeout <seconds>', 'Timeout in seconds for --wait', '600')
    .action(deployLocalImage)

  // Deployments subcommand
  const deployments = program
    .command('deployments')
    .alias('deploys')
    .description('Manage deployments')

  deployments
    .command('list')
    .alias('ls')
    .description('List deployments')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('-e, --environment <env>', 'Filter by environment name (client-side)')
    .option('--environment-id <id>', 'Filter by environment ID (server-side)')
    .option('-n, --limit <number>', 'Limit results', '10')
    .option('--page <n>', 'Page number')
    .option('--per-page <n>', 'Items per page')
    .option('--json', 'Output in JSON format')
    .action(list)

  deployments
    .command('status')
    .description('Show deployment status')
    .option('-p, --project <project>', 'Project slug or ID (defaults to the linked project)')
    .requiredOption('-d, --deployment-id <id>', 'Deployment ID')
    .option('--json', 'Output in JSON format')
    .action(status)

  deployments
    .command('rollback')
    .description('Rollback to previous deployment')
    .option('-p, --project <project>', 'Project slug or ID (defaults to the linked project)')
    .option('-e, --environment <env>', 'Target environment', 'production')
    .option('--to <deployment>', 'Rollback to specific deployment ID')
    .option('-y, --yes', 'Skip confirmation')
    .action(rollback)

  deployments
    .command('cancel')
    .description('Cancel a running deployment')
    .requiredOption('-p, --project-id <id>', 'Project ID')
    .requiredOption('-d, --deployment-id <id>', 'Deployment ID')
    .option('-f, --force', 'Skip confirmation')
    .action(cancelDeploymentAction)

  deployments
    .command('pause')
    .description('Pause a deployment')
    .requiredOption('-p, --project-id <id>', 'Project ID')
    .requiredOption('-d, --deployment-id <id>', 'Deployment ID')
    .action(pauseDeploymentAction)

  deployments
    .command('resume')
    .description('Resume a paused deployment')
    .requiredOption('-p, --project-id <id>', 'Project ID')
    .requiredOption('-d, --deployment-id <id>', 'Deployment ID')
    .action(resumeDeploymentAction)

  deployments
    .command('teardown')
    .description('Teardown a deployment and remove all resources')
    .requiredOption('-p, --project-id <id>', 'Project ID')
    .requiredOption('-d, --deployment-id <id>', 'Deployment ID')
    .option('-f, --force', 'Skip confirmation')
    .action(teardownDeploymentAction)

  deployments
    .command('logs')
    .description('Show deployment build logs')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('-e, --environment <env>', 'Environment', 'production')
    .option('-f, --follow', 'Follow log output')
    .option('-n, --lines <number>', 'Number of lines to show', '100')
    .option('-d, --deployment <id>', 'Specific deployment ID')
    .action(logs)

  deployments
    .command('container-logs')
    .description('Show live container logs, including retained failed deployments')
    .option('-p, --project <project>', 'Project slug or ID')
    .option('-e, --environment <env>', 'Environment', 'production')
    .requiredOption('-d, --deployment <id>', 'Deployment ID')
    .option('-c, --container <id>', 'Container ID or name (partial match supported)')
    .option('-n, --tail <lines>', 'Number of lines to tail', '1000')
    .option('-t, --timestamps', 'Show timestamps')
    .option('-f, --follow', 'Follow log output')
    .action(runtimeLogs)

  const failureReport = deployments
    .command('failure-report')
    .description('Preview or send a redacted deploy-failure trace')

  failureReport
    .command('preview')
    .description('Preview the redacted, editable failure-report text for a failed job')
    .requiredOption('-p, --project-id <id>', 'Project ID')
    .requiredOption('-d, --deployment-id <id>', 'Deployment ID')
    .requiredOption('-j, --job-id <id>', 'Failed job ID (see "deployments logs")')
    .action(failureReportPreviewAction)

  failureReport
    .command('send')
    .description(
      'Send a failure report to the Temps team. Reads report text from --text-file, ' +
        'or stdin if piped, or defaults to the redacted preview.',
    )
    .requiredOption('-p, --project-id <id>', 'Project ID')
    .requiredOption('-d, --deployment-id <id>', 'Deployment ID')
    .requiredOption('-j, --job-id <id>', 'Failed job ID (see "deployments logs")')
    .option('--text-file <path>', 'Read the (already-reviewed) report text from a file')
    .action(failureReportSendAction)
}
