// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { vaultAuditLabel } from '@/lib/vault-audit'
import { HighlightedCode } from '@/components/ui/code-block'
import { AuditLogUserInfo } from '@/api/client'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { TableCell, TableRow } from '@/components/ui/table'
import {
  containerAccessTokenActor,
  describeContainerAccess,
} from '@/lib/container-access-audit'
import { describePermissionDenial } from '@/lib/permission-denial-display'
import {
  HOST_ACTOR_LABEL,
  describeHostOperation,
  hostAuditActor,
} from '@/lib/host-audit-actor'
import { pluginAuditActor } from '@/lib/plugin-audit-actor'
import {
  VISITOR_ENRICHED_OPERATION,
  deploymentTokenAuditActor,
  describeVisitorEnrichment,
  type DeploymentTokenAuditActor,
} from '@/lib/visitor-enrich-audit'
import { groupHref } from '@/lib/terminology'
import { cn } from '@/lib/utils'
import { format } from 'date-fns'
import { ChevronDown, ChevronRight, KeyRound, Plug, Server } from 'lucide-react'
import { ReactNode, useState } from 'react'
import { Link } from 'react-router'
import {
  type AuditLogItemProps,
  humanize,
  categorize,
  CATEGORY_META,
} from './AuditLogItem-shared'
import { IpLink } from '@/components/data-display/IpLink'

function truncateDisplay(value: string, maxLength = 80): string {
  return value.length > maxLength ? `${value.slice(0, maxLength - 1)}…` : value
}

function get<T>(
  data: Record<string, unknown> | undefined,
  key: string
): T | undefined {
  return data?.[key] as T | undefined
}

function projectLink(slug: string): ReactNode {
  return (
    <Link to={`/projects/${slug}`} className="text-primary hover:underline">
      {slug}
    </Link>
  )
}

/** A project (group) by slug; linked unless it no longer exists. */
function groupRef(slug: string | undefined, linked = true): ReactNode {
  if (!slug) return 'a project'
  if (!linked) return `project ${slug}`
  return (
    <>
      project{' '}
      <Link to={groupHref(slug)} className="text-primary hover:underline">
        {slug}
      </Link>
    </>
  )
}

/**
 * Project group events. They carry the group's slug, and service ids (not
 * slugs) for the services involved.
 */
function describeGroupEvent(
  op: string,
  data?: Record<string, unknown>
): ReactNode | undefined {
  const group = get<string>(data, 'group_slug')
  const serviceId = get<number>(data, 'project_id')
  const serviceIds = get<number[]>(data, 'project_ids') ?? []
  const variable = get<string>(data, 'variable_key')
  const repository = get<string>(data, 'repository')
  const route = get<string>(data, 'path_route')
  const service = serviceId != null ? `service (ID: ${serviceId})` : 'a service'
  const services = (n: number) => `${n} ${n === 1 ? 'service' : 'services'}`
  const template = get<string>(data, 'template')
  const run = get<number>(data, 'instantiation_id')
  const runLabel = `${template ? `template ${template}` : 'a template'}${run != null ? ` (run #${run})` : ''}`

  switch (op) {
    case 'TEMPLATE_INSTANTIATION_STARTED':
      return group ? (
        <>
          Started creating {runLabel} in {groupRef(group)}
        </>
      ) : (
        `Started creating ${runLabel}`
      )
    case 'TEMPLATE_INSTANTIATION_RETRIED':
      return group ? (
        <>
          Retried {runLabel} in {groupRef(group)}
        </>
      ) : (
        `Retried ${runLabel}`
      )
    case 'PROJECT_GROUP_CREATED':
      return (
        <>
          Created {groupRef(group)}
          {serviceIds.length > 0 ? ` with ${services(serviceIds.length)}` : ''}
        </>
      )
    case 'PROJECT_GROUP_UPDATED':
      return <>Updated {groupRef(group)}</>
    case 'PROJECT_GROUP_DELETED':
      return `Deleted ${groupRef(group, false)}${serviceIds.length > 0 ? `; its ${services(serviceIds.length)} are now ungrouped` : ''}`
    case 'PROJECT_GROUP_PROJECT_ADDED': {
      const previous = get<number>(data, 'previous_group_id')
      return (
        <>
          Added {service} to {groupRef(group)}
          {previous != null ? ` (moved from project ID ${previous})` : ''}
        </>
      )
    }
    case 'PROJECT_GROUP_PROJECT_REMOVED':
      return (
        <>
          Removed {service} from {groupRef(group)}
        </>
      )
    case 'PROJECT_GROUP_ENV_VAR_CREATED':
      return (
        <>
          Created shared variable{variable ? ` ${variable}` : ''} in{' '}
          {groupRef(group)}
        </>
      )
    case 'PROJECT_GROUP_ENV_VAR_UPDATED':
      return (
        <>
          Updated shared variable{variable ? ` ${variable}` : ''} in{' '}
          {groupRef(group)}
        </>
      )
    case 'PROJECT_GROUP_ENV_VAR_DELETED':
      return (
        <>
          Deleted shared variable{variable ? ` ${variable}` : ''} from{' '}
          {groupRef(group)}
        </>
      )
    case 'PROJECT_GROUP_REPOSITORY_SET':
      return (
        <>
          Set the repository of {groupRef(group)}
          {repository ? ` to ${repository}` : ''}
          {serviceIds.length > 0
            ? ` and pointed ${services(serviceIds.length)} at it`
            : ''}
        </>
      )
    case 'PROJECT_GROUP_REPOSITORY_CLEARED':
      return <>Disconnected the repository of {groupRef(group)}</>
    case 'PROJECT_GROUP_PROJECT_FOLLOWS_REPOSITORY':
      return (
        <>
          Made {service} follow the repository of {groupRef(group)}
        </>
      )
    case 'PROJECT_GROUP_PROJECT_UNFOLLOWS_REPOSITORY':
      return (
        <>
          Stopped {service} following the repository of {groupRef(group)}
        </>
      )
    case 'PROJECT_GROUP_ROUTE_ADDED':
      return (
        <>
          Added route{route ? ` ${route}` : ''} to {groupRef(group)}
        </>
      )
    case 'PROJECT_GROUP_ROUTE_REMOVED':
      return (
        <>
          Removed route{route ? ` ${route}` : ''} from {groupRef(group)}
        </>
      )
    default:
      return undefined
  }
}

const PREVIEW_RETIRED_BECAUSE: Record<string, string> = {
  branch_deleted: 'its branch was deleted',
  pull_request_closed: 'its pull request was closed',
  pull_request_merged: 'its pull request was merged',
}

function describeEnvironmentCreated(data?: Record<string, unknown>): string {
  const name = get<string>(data, 'environment_name')
  const branch = get<string>(data, 'branch')
  return `Created ${name ? `environment "${name}"` : 'an environment'}${branch ? ` from branch "${branch}"` : ''}`
}

function describeEnvironmentRestored(data?: Record<string, unknown>): string {
  const name = get<string>(data, 'environment_name')
  const branch = get<string>(data, 'branch')
  const previous = get<string>(data, 'previous_branch')
  const onBranch = branch ? ` on branch "${branch}"` : ''
  const moved = previous && previous !== branch ? `, was "${previous}"` : ''
  return `Restored deleted ${name ? `environment "${name}"` : 'environment'} with its variables and secrets${onBranch}${moved}`
}

function describeDomain(data?: Record<string, unknown>): string {
  const domain = get<string>(data, 'domain')
  return domain ? `domain ${domain}` : 'a domain'
}

function describePreviewRetired(data?: Record<string, unknown>): string {
  const branch = get<string>(data, 'branch')
  const kind = get<{ kind?: string }>(data, 'reason')?.kind
  const subject = branch ? `the preview of branch "${branch}"` : 'a preview'
  const because = kind ? PREVIEW_RETIRED_BECAUSE[kind] : undefined
  return because
    ? `Retired ${subject} because ${because}`
    : `Retired ${subject}`
}

function describe(
  op: string,
  data?: Record<string, unknown>,
  user?: AuditLogUserInfo
): ReactNode {
  if (
    op.startsWith('PROJECT_GROUP_') ||
    op.startsWith('TEMPLATE_INSTANTIATION_')
  ) {
    const described = describeGroupEvent(op, data)
    if (described !== undefined) return described
  }
  const slug = get<string>(data, 'slug')
  const name = get<string>(data, 'name')
  const projectSlug = get<string>(data, 'project_slug')
  const scope = get<string>(data, 'scope') // "global" | "project"
  // The API's "project" scope is a single service in console wording.
  const scopeLabel = !scope || scope === 'project' ? 'service' : scope
  const serviceName = get<string>(data, 'service_name')
  const sourceServiceName = get<string>(data, 'source_service_name')
  const sourceName = get<string>(data, 'source_name')
  const username = get<string>(data, 'username')
  const role = get<string>(data, 'role')
  const status = get<string>(data, 'status')
  const backupId = get<string | number>(data, 'backup_id')
  const secretName = get<string>(data, 'secret_name')
  const domain = get<string>(data, 'domain')
  const imageRef = get<string>(data, 'image_ref')
  const containerId = get<string>(data, 'container_id')
  const action = get<string>(data, 'action')
  const agentSlug = get<string>(data, 'agent_slug')
  const webhookName = get<string>(data, 'webhook_name')
  const providerName = get<string>(data, 'provider_name')
  const sessionId = get<string | number>(data, 'session_id')
  const attemptedEmail = get<string>(data, 'attempted_email')
  const displayedAttemptedEmail = attemptedEmail
    ? truncateDisplay(attemptedEmail)
    : undefined
  const failureReason = get<string>(data, 'reason')

  const vaultLabel = vaultAuditLabel(op)
  if (vaultLabel) return vaultLabel
  const hostLabel = describeHostOperation(op, data)
  if (hostLabel) return hostLabel
  switch (op) {
    case 'EXTERNAL_PLUGIN_HOST_OPERATION_ALLOWED':
    case 'EXTERNAL_PLUGIN_HOST_OPERATION_DENIED':
    case 'EXTERNAL_PLUGIN_HOST_OPERATION_SUCCEEDED':
    case 'EXTERNAL_PLUGIN_HOST_OPERATION_FAILED': {
      const operation =
        typeof data?.operation === 'string'
          ? humanize(data.operation.replace(/([a-z0-9])([A-Z])/g, '$1_$2'))
          : 'host operation'
      const result = op.endsWith('_DENIED')
        ? 'Denied'
        : op.endsWith('_SUCCEEDED')
          ? 'Completed'
          : op.endsWith('_FAILED')
            ? 'Failed'
            : 'Allowed'
      return `${result} plugin ${operation.toLowerCase()}`
    }
    case 'EXTERNAL_PLUGIN_GRANTS_CHANGED':
      return 'Changed plugin permissions'
    case 'EXTERNAL_PLUGIN_GRANTS_CHANGE_REQUESTED':
      return 'Requested a plugin permission change'
    case 'EXTERNAL_PLUGIN_INSTALL_GRANTS_APPROVED':
      return 'Approved plugin installation permissions'
    // Auth
    case 'LOGIN_SUCCESS':
      return 'Logged in successfully'
    case 'LOGIN_FAILURE':
      return `Failed login attempt${displayedAttemptedEmail ? ` for ${displayedAttemptedEmail}` : ''}${failureReason ? ` (${humanize(failureReason).toLowerCase()})` : ''}`
    case 'PERMISSION_DENIED':
      return describePermissionDenial(data)
    case 'USER_LOGOUT':
      return 'Logged out'
    case 'AUTH_INITIATED':
      return 'Started an authentication flow'
    case 'AUTH_CALLBACK_SUCCESS':
      return 'Completed authentication callback'
    case 'AUTH_CALLBACK_FAILURE':
      return 'Authentication callback failed'

    // Users
    case 'USER_CREATED':
      return `Created user account${username ? ` for ${username}` : ''}`
    case 'USER_UPDATED':
      return `Updated user account${username ? ` for ${username}` : ''}`
    case 'USER_DELETED':
      return `Deleted user account${username ? ` for ${username}` : ''}`
    case 'USER_RESTORED':
      return `Restored user account${username ? ` for ${username}` : ''}`
    case 'ROLE_ASSIGNED':
      return `Assigned role ${role ?? 'unknown'}${username ? ` to ${username}` : ''}`
    case 'ROLE_REMOVED':
      return `Removed role ${role ?? 'unknown'}${username ? ` from ${username}` : ''}`
    case 'ADMIN_PASSWORD_RESET':
      return `Reset the password of ${username ?? 'a user'}`

    // MFA
    case 'MFA_SETUP_STARTED':
      return `${user?.name ?? 'User'} started multi-factor authentication setup`
    case 'MFA_ENABLED':
      return `${user?.name ?? 'User'} enabled multi-factor authentication`
    case 'SECOND_FACTOR_RULE_TURNED_ON':
      return 'Sensitive actions need a second factor, now that an administrator has one'
    case 'MFA_DISABLED':
      return `${user?.name ?? 'User'} disabled multi-factor authentication`
    case 'MFA_VERIFIED':
      return `${user?.name ?? 'User'} verified multi-factor authentication`
    case 'MFA_VERIFICATION_FAILED':
      return 'Rejected an MFA verification attempt'
    case 'MFA_AUTHENTICATOR_APP_REMOVED':
      return `${user?.name ?? 'User'} removed their authenticator app`
    case 'PASSKEY_REGISTRATION_STARTED':
      return `${user?.name ?? 'User'} started adding a passkey`
    case 'PASSKEY_REGISTERED':
      return `${user?.name ?? 'User'} added a passkey`
    case 'PASSKEY_RENAMED':
      return `${user?.name ?? 'User'} renamed a passkey`
    case 'PASSKEY_REMOVED':
      return `${user?.name ?? 'User'} removed a passkey`

    // External services
    case 'EXTERNAL_SERVICE_CREATED':
      return `Created external service${serviceName ? ` "${serviceName}"` : ''}`
    case 'EXTERNAL_SERVICE_UPDATED':
      return `Updated external service${serviceName ? ` "${serviceName}"` : ''}`
    case 'EXTERNAL_SERVICE_DELETED':
      return `Deleted external service${serviceName ? ` "${serviceName}"` : ''}`
    case 'EXTERNAL_SERVICE_STATUS_CHANGED':
      return `Changed status of external service${serviceName ? ` "${serviceName}"` : ''} to ${status ?? 'unknown'}`
    case 'EXTERNAL_SERVICE_RESTORE_RUN': {
      const verb =
        status === 'completed'
          ? 'Restored'
          : status === 'failed'
            ? 'Failed to restore'
            : 'Started restoring'
      // `source_service_name` is the service the restore was started on. The
      // backup may come from another one, so its origin is not named here.
      const restored =
        get<string>(data, 'target_service_name') ?? sourceServiceName
      return `${verb} external service${restored ? ` "${restored}"` : ''} from a backup`
    }
    case 'EXTERNAL_SERVICE_PROJECT_LINKED':
      return projectSlug ? (
        <>Linked external service to {projectLink(projectSlug)}</>
      ) : (
        'Linked external service to a service'
      )
    case 'EXTERNAL_SERVICE_PROJECT_UNLINKED':
      return projectSlug ? (
        <>Unlinked external service from {projectLink(projectSlug)}</>
      ) : (
        'Unlinked external service from a service'
      )

    // Projects
    case 'PROJECT_CREATED':
      return projectSlug ? (
        <>Created service {projectLink(projectSlug)}</>
      ) : (
        'Created a new service'
      )
    case 'PROJECT_UPDATED':
      return projectSlug ? (
        <>Updated service {projectLink(projectSlug)}</>
      ) : (
        'Updated a service'
      )
    case 'PROJECT_DELETED':
      return `Deleted service ${projectSlug ?? 'unknown'}`
    case 'PROJECT_GITHUB_UPDATED':
      return projectSlug ? (
        <>Updated GitHub settings for {projectLink(projectSlug)}</>
      ) : (
        'Updated service GitHub settings'
      )
    case 'PROJECT_SETTINGS_UPDATED':
      return projectSlug ? (
        <>Updated settings for {projectLink(projectSlug)}</>
      ) : (
        'Updated service settings'
      )
    case 'ENVIRONMENT_SETTINGS_UPDATED':
      return projectSlug ? (
        <>Updated environment settings for {projectLink(projectSlug)}</>
      ) : (
        'Updated environment settings'
      )

    // Backups
    case 'S3_SOURCE_CREATED':
      return `Created S3 source${sourceName ? ` "${sourceName}"` : ''}`
    case 'S3_SOURCE_UPDATED':
      return `Updated S3 source${sourceName ? ` "${sourceName}"` : ''}`
    case 'S3_SOURCE_DELETED':
      return `Deleted S3 source${sourceName ? ` "${sourceName}"` : ''}`
    case 'BACKUP_SCHEDULE_STATUS_CHANGED':
      return `Changed backup schedule status to ${status ?? 'unknown'}`
    case 'BACKUP_RUN':
      return `Ran backup${backupId != null ? ` (ID: ${backupId})` : ''}`

    // Pipeline
    case 'PIPELINE_TRIGGERED':
      return projectSlug ? (
        <>Triggered pipeline for {projectLink(projectSlug)}</>
      ) : (
        'Triggered a pipeline'
      )

    // Skills (new)
    case 'SKILL_CREATED':
      return `Created ${scopeLabel} skill${slug ? ` "${slug}"` : ''}`
    case 'SKILL_UPDATED':
      return `Updated ${scopeLabel} skill${slug ? ` "${slug}"` : ''}`
    case 'SKILL_DELETED':
      return `Deleted ${scopeLabel} skill${slug ? ` "${slug}"` : ''}`
    case 'SKILL_UPLOADED':
      return `Uploaded archive for ${scopeLabel} skill${slug ? ` "${slug}"` : ''}`

    // MCP servers (new)
    case 'MCP_CREATED':
      return `Created ${scopeLabel} MCP server${slug ? ` "${slug}"` : ''}`
    case 'MCP_UPDATED':
      return `Updated ${scopeLabel} MCP server${slug ? ` "${slug}"` : ''}`
    case 'MCP_DELETED':
      return `Deleted ${scopeLabel} MCP server${slug ? ` "${slug}"` : ''}`

    // Secrets
    case 'SECRET_UPSERTED':
      return `Saved agent secret${secretName ? ` "${secretName}"` : ''}`
    case 'SECRET_DELETED':
      return `Deleted agent secret${secretName ? ` "${secretName}"` : ''}`

    // Auth extras
    case 'PASSWORD_RESET':
      return 'Reset password'
    case 'EMAIL_VERIFIED':
      return 'Verified email address'

    // Projects / environments extras
    case 'DEPLOYMENT_CONFIG_UPDATED':
      return projectSlug ? (
        <>Updated deployment config for {projectLink(projectSlug)}</>
      ) : (
        'Updated deployment config'
      )
    case 'ENVIRONMENT_CREATED':
      return describeEnvironmentCreated(data)
    case 'ENVIRONMENT_RESTORED':
      return describeEnvironmentRestored(data)
    case 'ENVIRONMENT_DOMAIN_ADDED':
      return `Added ${describeDomain(data)} to an environment`
    case 'ENVIRONMENT_DOMAIN_DELETED':
      return `Removed ${describeDomain(data)} from an environment`
    case 'ENVIRONMENT_DELETED':
      return 'Deleted an environment'
    case 'PREVIEW_ENVIRONMENT_RETIRED':
      return describePreviewRetired(data)
    case 'ENVIRONMENT_SLEEP_STATE_CHANGED':
      return `Changed environment sleep state${status ? ` to ${status}` : ''}`

    // Deployments
    case 'DEPLOYMENT_ROLLBACK':
      return 'Rolled back deployment'
    case 'DEPLOYMENT_PAUSED':
      return 'Paused deployment'
    case 'DEPLOYMENT_RESUMED':
      return 'Resumed deployment'
    case 'DEPLOYMENT_CANCELLED':
      return 'Cancelled deployment'
    case 'DEPLOYMENT_TEARDOWN':
      return 'Tore down deployment'
    case 'DEPLOYMENT_PROMOTED':
      return 'Promoted deployment to environment'
    case 'ENVIRONMENT_TEARDOWN':
      return 'Tore down environment'
    case 'DEPLOYMENT_OPERATION_EXECUTED':
      return `Executed deployment operation${action ? ` (${action})` : ''}`
    case 'DEPLOY_FROM_IMAGE':
      return `Deployed from image${imageRef ? ` "${imageRef}"` : ''}`
    case 'DEPLOY_FROM_STATIC':
      return 'Deployed from static bundle'
    case 'DEPLOY_FROM_IMAGE_UPLOAD':
      return 'Deployed from uploaded image'
    case 'STATIC_BUNDLE_UPLOADED':
      return 'Uploaded static bundle'
    case 'STATIC_BUNDLE_DELETED':
      return 'Deleted static bundle'
    case 'EXTERNAL_IMAGE_REGISTERED':
      return `Registered external image${imageRef ? ` "${imageRef}"` : ''}`
    case 'EXTERNAL_IMAGE_PUSHED':
      return `Pushed external image${imageRef ? ` "${imageRef}"` : ''}`
    case 'EXTERNAL_IMAGE_DELETED':
      return 'Deleted external image'

    // Containers
    case 'CONTAINER_ACTION': {
      const verb = action ?? 'action'
      const tail = containerId
        ? ` on container ${containerId.slice(0, 12)}`
        : ''
      return `Performed ${verb}${tail}`
    }
    case 'CONTAINER_COMMAND':
    case 'CONTAINER_TERMINAL':
      return describeContainerAccess(op, data)

    // Workspaces
    case 'WORKSPACE_TERMINAL_ATTACHED':
      return `Attached to workspace terminal${sessionId != null ? ` (session ${sessionId})` : ''}`
    case 'WORKSPACE_TERMINAL_DETACHED':
      return `Detached from workspace terminal${sessionId != null ? ` (session ${sessionId})` : ''}`

    // Agents & Autofixer
    case 'AGENT_CREATED':
      return `Created agent${agentSlug ? ` "${agentSlug}"` : name ? ` "${name}"` : ''}`
    case 'AGENT_UPDATED':
      return `Updated agent${agentSlug ? ` "${agentSlug}"` : name ? ` "${name}"` : ''}`
    case 'AGENT_DELETED':
      return `Deleted agent${agentSlug ? ` "${agentSlug}"` : name ? ` "${name}"` : ''}`
    case 'AGENT_RUN_TRIGGERED':
      return `Triggered agent run${agentSlug ? ` for "${agentSlug}"` : ''}`
    case 'AUTOFIXER_ANALYSIS_STARTED':
      return 'Started autofixer analysis'
    case 'AUTOFIXER_FIX_STARTED':
      return 'Started autofixer fix'
    case 'AUTOFIXER_PR_CREATED':
      return 'Autofixer opened a pull request'

    // Domains
    case 'DOMAIN_CREATED':
      return `Created domain${domain ? ` "${domain}"` : ''}`
    case 'DOMAIN_DELETED':
      return `Deleted domain${domain ? ` "${domain}"` : ''}`
    case 'DOMAIN_PROVISIONED':
      return `Provisioned domain${domain ? ` "${domain}"` : ''}`
    case 'DOMAIN_RENEWED':
      return `Renewed domain${domain ? ` "${domain}"` : ''}`
    case 'DOMAIN_ORDER_CREATED':
      return `Created domain order${domain ? ` for "${domain}"` : ''}`
    case 'DOMAIN_ORDER_FINALIZED':
      return `Finalized domain order${domain ? ` for "${domain}"` : ''}`
    case 'DOMAIN_ORDER_CANCELLED':
      return `Cancelled domain order${domain ? ` for "${domain}"` : ''}`
    case 'DNS_CHALLENGE_SETUP':
      return `Set up DNS challenge${domain ? ` for "${domain}"` : ''}`

    // Email
    case 'EMAIL_DOMAIN_CREATED':
      return `Added email domain${domain ? ` "${domain}"` : ''}`
    case 'EMAIL_DOMAIN_VERIFIED':
      return `Verified email domain${domain ? ` "${domain}"` : ''}`
    case 'EMAIL_DOMAIN_DNS_SETUP':
      return `Set up DNS records for email domain${domain ? ` "${domain}"` : ''}`
    case 'EMAIL_DOMAIN_DELETED':
      return `Removed email domain${domain ? ` "${domain}"` : ''}`
    case 'EMAIL_PROVIDER_CREATED':
      return `Added email provider${providerName ? ` "${providerName}"` : ''}`
    case 'EMAIL_PROVIDER_TESTED':
      return `Tested email provider${providerName ? ` "${providerName}"` : ''}`
    case 'EMAIL_PROVIDER_DELETED':
      return `Removed email provider${providerName ? ` "${providerName}"` : ''}`
    case 'EMAIL_SENT':
      return 'Sent an email'

    // Webhooks
    case 'WEBHOOK_CREATED':
      return `Created webhook${webhookName ? ` "${webhookName}"` : ''}`
    case 'WEBHOOK_UPDATED':
      return `Updated webhook${webhookName ? ` "${webhookName}"` : ''}`
    case 'WEBHOOK_DELETED':
      return `Deleted webhook${webhookName ? ` "${webhookName}"` : ''}`
    case 'WEBHOOK_DELIVERY_RETRIED':
      return 'Retried webhook delivery'

    // Notifications
    case 'NOTIFICATION_PROVIDER_CREATED':
      return `Added notification provider${providerName ? ` "${providerName}"` : ''}`
    case 'NOTIFICATION_PROVIDER_UPDATED':
      return `Updated notification provider${providerName ? ` "${providerName}"` : ''}`
    case 'NOTIFICATION_PROVIDER_TESTED':
      return `Tested notification provider${providerName ? ` "${providerName}"` : ''}`
    case 'NOTIFICATION_PROVIDER_DELETED':
      return `Removed notification provider${providerName ? ` "${providerName}"` : ''}`
    case 'NOTIFICATION_PREFERENCES_UPDATED':
      return 'Updated notification preferences'
    case 'NOTIFICATION_PREFERENCES_DELETED':
      return 'Deleted notification preferences'
    case 'WEEKLY_DIGEST_TRIGGERED':
      return 'Triggered weekly digest'

    // Storage
    case 'BLOB_SERVICE_ENABLED':
      return 'Enabled blob storage'
    case 'BLOB_SERVICE_UPDATED':
      return 'Updated blob storage settings'
    case 'BLOB_SERVICE_DISABLED':
      return 'Disabled blob storage'
    case 'KV_SERVICE_ENABLED':
      return 'Enabled KV storage'
    case 'KV_SERVICE_UPDATED':
      return 'Updated KV storage settings'
    case 'KV_SERVICE_DISABLED':
      return 'Disabled KV storage'

    // Analytics
    case VISITOR_ENRICHED_OPERATION:
      return describeVisitorEnrichment(data)

    // Platform
    case 'SETTINGS_UPDATED':
      return 'Updated platform settings'
    case 'JOIN_TOKEN_GENERATED':
      return 'Generated join token'
    case 'JOIN_TOKEN_REVOKED':
      return 'Revoked join token'
    case 'LOGS_PURGED':
      return 'Purged logs'
    case 'AUDIT_LOG_EXPORTED':
      return 'Exported the audit log'

    default: {
      // Graceful fallback: turn UNKNOWN_OP into "Unknown Op"
      const pretty = humanize(op)
      const target = name || slug || serviceName || sourceName
      return target
        ? `${pretty}: ${target}`
        : pretty || 'Performed an operation'
    }
  }
}

/** How a deployment token is named in the Actor column and on mobile. */
function deploymentTokenLabel(actor: DeploymentTokenAuditActor): string {
  return actor.name ? `Deployment token · ${actor.name}` : 'Deployment token'
}

/**
 * Who performed the action. Records written by a non-user actor (a plugin, a
 * deployment token enriching a visitor, or a command run on the server host)
 * carry their identity in the payload — showing "system" for those would hide
 * what did the write.
 */
function actorCell(
  user: AuditLogUserInfo | undefined,
  pluginActor: { id: string; name: string } | null,
  tokenActor: DeploymentTokenAuditActor | null,
  hostActor: { command: string } | null
): ReactNode {
  if (pluginActor) {
    return (
      <div title={`Plugin actor ${pluginActor.id}`}>
        <span className="inline-flex items-center gap-1.5">
          <Plug className="size-3.5" aria-hidden="true" />
          {pluginActor.name}
        </span>
        <span className="block text-xs text-muted-foreground">
          {user ? `Plugin acting for ${user.name}` : 'Plugin'}
        </span>
      </div>
    )
  }
  if (tokenActor) {
    return (
      <div
        title={
          tokenActor.id != null
            ? `Deployment token #${tokenActor.id}`
            : 'Deployment token'
        }
      >
        <span className="inline-flex items-center gap-1.5">
          <KeyRound className="size-3.5" aria-hidden="true" />
          {deploymentTokenLabel(tokenActor)}
        </span>
        <span className="block text-xs text-muted-foreground">
          {tokenActor.id != null
            ? `Token #${tokenActor.id}`
            : 'No user account'}
        </span>
      </div>
    )
  }
  if (hostActor) {
    return (
      <div title={`Run on the server host: ${hostActor.command}`}>
        <span className="inline-flex items-center gap-1.5">
          <Server className="size-3.5" aria-hidden="true" />
          {HOST_ACTOR_LABEL}
        </span>
        <span className="block font-mono text-xs text-muted-foreground">
          {hostActor.command}
        </span>
      </div>
    )
  }
  return (
    user?.name ?? <span className="text-muted-foreground italic">system</span>
  )
}

export function AuditLogItemRow({
  operation_type,
  audit_date,
  user,
  ip_address,
  data,
}: AuditLogItemProps) {
  const [expanded, setExpanded] = useState(false)
  const category = categorize(operation_type)
  const meta = CATEGORY_META[category]
  const Icon = meta.icon
  const hasData = data && Object.keys(data).length > 0
  const pluginActor = pluginAuditActor(operation_type, data)
  // A deployment token has no `users` row, so it only stands in where the
  // record genuinely has no user attached.
  const tokenActor = user
    ? null
    : (deploymentTokenAuditActor(operation_type, data) ??
      containerAccessTokenActor(operation_type, data))
  const hostActor = user ? null : hostAuditActor(data)
  const location = ip_address
    ? [ip_address.city, ip_address.country].filter(Boolean).join(', ')
    : ''

  return (
    <>
      <TableRow
        className={cn(hasData && 'cursor-pointer')}
        onClick={() => hasData && setExpanded((e) => !e)}
      >
        <TableCell className="w-8 pr-0">
          {hasData ? (
            expanded ? (
              <ChevronDown className="h-4 w-4 text-muted-foreground" />
            ) : (
              <ChevronRight className="h-4 w-4 text-muted-foreground" />
            )
          ) : null}
        </TableCell>
        <TableCell className="w-[110px]">
          <Badge
            variant="secondary"
            className={cn('gap-1 font-medium', meta.tone)}
          >
            <Icon className="h-3 w-3" />
            {meta.label}
          </Badge>
        </TableCell>
        <TableCell className="min-w-0">
          <div className="font-medium text-sm [overflow-wrap:anywhere]">
            {describe(operation_type, data, user)}
          </div>
          <div className="text-xs text-muted-foreground font-mono mt-0.5 [overflow-wrap:anywhere]">
            {operation_type}
          </div>
          {pluginActor && (
            <div className="mt-1 text-xs text-muted-foreground [overflow-wrap:anywhere] @2xl:hidden">
              Plugin: {pluginActor.name}
            </div>
          )}
          {tokenActor && (
            <div className="mt-1 text-xs text-muted-foreground [overflow-wrap:anywhere] @2xl:hidden">
              {deploymentTokenLabel(tokenActor)}
            </div>
          )}
          {hostActor && (
            <div className="mt-1 text-xs text-muted-foreground [overflow-wrap:anywhere] @2xl:hidden">
              {HOST_ACTOR_LABEL} · {hostActor.command}
            </div>
          )}
        </TableCell>
        <TableCell className="hidden text-sm [overflow-wrap:anywhere] @2xl:table-cell">
          {actorCell(user, pluginActor, tokenActor, hostActor)}
        </TableCell>
        <TableCell className="hidden text-sm text-muted-foreground @4xl:table-cell">
          {ip_address ? (
            <div className="flex flex-col">
              <IpLink ip={ip_address.ip} />
              {location && <span className="text-xs">{location}</span>}
            </div>
          ) : (
            <span className="italic">—</span>
          )}
        </TableCell>
        <TableCell className="text-right text-sm text-muted-foreground whitespace-nowrap">
          {format(new Date(audit_date), 'PP p')}
        </TableCell>
        <TableCell className="w-8 pl-0">
          {hasData && (
            <Button
              variant="ghost"
              size="icon"
              className="h-7 w-7"
              onClick={(e) => {
                e.stopPropagation()
                setExpanded((x) => !x)
              }}
            >
              {expanded ? (
                <ChevronDown className="h-4 w-4" />
              ) : (
                <ChevronRight className="h-4 w-4" />
              )}
              <span className="sr-only">Toggle details</span>
            </Button>
          )}
        </TableCell>
      </TableRow>
      {expanded && hasData && (
        <TableRow className="bg-muted/30 hover:bg-muted/30">
          <TableCell />
          <TableCell colSpan={6} className="py-3">
            <div className="space-y-1.5 text-sm">
              {Object.entries(data).map(([key, value]) => (
                <div
                  key={key}
                  className="flex flex-col gap-1 sm:flex-row sm:gap-3"
                >
                  <span className="font-medium text-muted-foreground sm:w-[160px] sm:shrink-0">
                    {key}
                  </span>
                  <pre className="flex-1 whitespace-pre-wrap break-all font-mono text-xs">
                    <HighlightedCode
                      code={
                        typeof value === 'object'
                          ? JSON.stringify(value, null, 2)
                          : String(value)
                      }
                      language={'json'}
                    />
                  </pre>
                </div>
              ))}
            </div>
          </TableCell>
        </TableRow>
      )}
    </>
  )
}
