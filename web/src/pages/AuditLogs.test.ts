// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'

import { buildOperationOptions } from './AuditLogs'

describe('audit operation filters', () => {
  test('offers plugin permission and activity filters', () => {
    const options = buildOperationOptions()
    expect(
      options.find(
        (option) => option.value === 'EXTERNAL_PLUGIN_HOST_OPERATION_DENIED'
      )?.group
    ).toBe('Plugins')
    expect(
      options.find(
        (option) => option.value === 'EXTERNAL_PLUGIN_GRANTS_CHANGED'
      )?.label
    ).toBe('Plugin permissions changed')
  })
  test('offers visitor enrichment so token writes are filterable', () => {
    expect(
      buildOperationOptions().find(
        (option) => option.value === 'VISITOR_ENRICHED'
      )
    ).toEqual({
      value: 'VISITOR_ENRICHED',
      label: 'Visitor enriched',
      group: 'Analytics & visitors',
      keywords: 'VISITOR_ENRICHED',
    })
  })
  test('offers the creation of an environment and its domain changes', () => {
    const values = buildOperationOptions().map((option) => option.value)
    expect(values).toContain('ENVIRONMENT_CREATED')
    expect(values).toContain('ENVIRONMENT_RESTORED')
    expect(values).toContain('ENVIRONMENT_DOMAIN_ADDED')
    expect(values).toContain('ENVIRONMENT_DOMAIN_DELETED')
  })
  test('offers container commands and terminals', () => {
    const containers = buildOperationOptions().filter(
      (option) => option.group === 'Containers'
    )
    expect(containers.map((option) => option.value)).toEqual([
      'CONTAINER_ACTION',
      'CONTAINER_COMMAND',
      'CONTAINER_TERMINAL',
    ])
  })
  test('offers every project group operation under Projects', () => {
    const projectOptions = buildOperationOptions().filter(
      (option) => option.group === 'Projects'
    )
    expect(projectOptions.map((option) => option.value)).toEqual([
      'TEMPLATE_INSTANTIATION_STARTED',
      'TEMPLATE_INSTANTIATION_RETRIED',
      'PROJECT_GROUP_CREATED',
      'PROJECT_GROUP_UPDATED',
      'PROJECT_GROUP_DELETED',
      'PROJECT_GROUP_PROJECT_ADDED',
      'PROJECT_GROUP_PROJECT_REMOVED',
      'PROJECT_GROUP_ENV_VAR_CREATED',
      'PROJECT_GROUP_ENV_VAR_UPDATED',
      'PROJECT_GROUP_ENV_VAR_DELETED',
      'PROJECT_GROUP_REPOSITORY_SET',
      'PROJECT_GROUP_REPOSITORY_CLEARED',
      'PROJECT_GROUP_PROJECT_FOLLOWS_REPOSITORY',
      'PROJECT_GROUP_PROJECT_UNFOLLOWS_REPOSITORY',
      'PROJECT_GROUP_ROUTE_ADDED',
      'PROJECT_GROUP_ROUTE_REMOVED',
    ])
    expect(
      projectOptions.find(
        (option) => option.value === 'PROJECT_GROUP_PROJECT_ADDED'
      )?.label
    ).toBe('Service added to project')
  })
  test('offers audit log exports, so taking a copy can be found', () => {
    expect(
      buildOperationOptions().find(
        (option) => option.value === 'AUDIT_LOG_EXPORTED'
      )
    ).toMatchObject({ label: 'Audit log exported', group: 'Platform' })
  })
  test('offers permission denials in the authentication group', () => {
    expect(
      buildOperationOptions().find(
        (option) => option.value === 'PERMISSION_DENIED'
      )
    ).toEqual({
      value: 'PERMISSION_DENIED',
      label: 'Permission denied',
      group: 'Authentication',
      keywords: 'PERMISSION_DENIED',
    })
  })
})

test('Vault operations are selectable in the shared audit table', () => {
  const operations = buildOperationOptions().filter(
    (entry) => entry.group === 'Vault'
  )
  expect(operations).toHaveLength(17)
  expect(
    operations.find((entry) => entry.value === 'CREATE_ACCESS_SESSION')?.label
  ).toBe('Vault session issued')
  expect(
    operations.find((entry) => entry.value === 'SANDBOX_SERVICE_GRANT_REVOKED')
      ?.label
  ).toBe('Service access revoked')
})

test('operations recorded by commands run on the server host are selectable', () => {
  const offered = buildOperationOptions().map((option) => option.value)
  for (const operation of [
    'ADMIN_PASSWORD_RESET',
    'ADMIN_MFA_RESET',
    'API_KEY_CREATED',
    'CLUSTER_COMPUTE_POOL_CHANGED',
    'CONTROL_PLANE_NETWORK_CONFIGURED',
    'CONTROL_PLANE_RESTORE_RUN',
    'DNS_PROVIDER_CREATED',
    'DOMAIN_CERTIFICATE_IMPORTED',
    'EXTERNAL_SERVICE_RESTORE_RUN',
    'GIT_CONNECTION_CREATED',
    'GIT_CONNECTION_OWNER_CHANGED',
    'GIT_PROVIDER_CREATED',
    'SETTINGS_UPDATED',
    'STATELESS_CONTROL_PLANE_BOUND',
    'USER_CREATED',
    'WIREGUARD_MESH_ENABLED',
  ]) {
    expect(offered).toContain(operation)
  }
  expect(new Set(offered).size).toBe(offered.length)
})
