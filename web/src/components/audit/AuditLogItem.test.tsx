// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { AuditLogItemRow } from './AuditLogItem'

test('autonomous plugin activity is attributed to its plugin, not system', () => {
  const markup = renderToStaticMarkup(
    <table>
      <tbody>
        <AuditLogItemRow
          id={1}
          audit_date="1970-01-01T00:00:00Z"
          operation_type="EXTERNAL_PLUGIN_HOST_OPERATION_DENIED"
          data={{
            actor: { id: 'actor-id', kind: 'plugin', name: 'example-plugin' },
            operation: 'generate_ai',
            outcome: 'denied',
          }}
        />
      </tbody>
    </table>
  )
  expect(markup).toContain('example-plugin')
  expect(markup).toContain('Plugin actor actor-id')
  expect(markup).toContain('Denied plugin generate ai')
  expect(markup).not.toContain('>system<')
})

test('visitor enrichment by a deployment token is attributed to that token', () => {
  const markup = renderToStaticMarkup(
    <table>
      <tbody>
        <AuditLogItemRow
          id={3}
          audit_date="1970-01-01T00:00:00Z"
          operation_type="VISITOR_ENRICHED"
          data={{
            actor_kind: 'deployment_token',
            deployment_token_id: 42,
            deployment_token_name: 'checkout-app',
            project_id: 5,
            visitor_row_id: 11,
            custom_data_keys: ['email', 'name', 'plan', 'company'],
            custom_data_key_count: 4,
          }}
        />
      </tbody>
    </table>
  )
  expect(markup).toContain('Deployment token · checkout-app')
  expect(markup).toContain('Deployment token #42')
  expect(markup).toContain('Enriched visitor 11 (email, name, plan, +1 more)')
  expect(markup).toContain('Analytics')
  expect(markup).not.toContain('>system<')
})

test('a malformed enrichment payload still renders the generic row', () => {
  const markup = renderToStaticMarkup(
    <table>
      <tbody>
        <AuditLogItemRow
          id={4}
          audit_date="1970-01-01T00:00:00Z"
          operation_type="VISITOR_ENRICHED"
          data={{ actor_kind: 12, custom_data_keys: 'nope' }}
        />
      </tbody>
    </table>
  )
  expect(markup).toContain('Enriched a visitor')
  expect(markup).toContain('>system<')
})

test.each([
  ['SUCCEEDED', 'Completed'],
  ['FAILED', 'Failed'],
])('plugin completion outcome %s is visible', (outcome, label) => {
  const markup = renderToStaticMarkup(
    <table>
      <tbody>
        <AuditLogItemRow
          id={2}
          audit_date="1970-01-01T00:00:00Z"
          operation_type={`EXTERNAL_PLUGIN_HOST_OPERATION_${outcome}`}
          data={{
            actor: { id: 'actor-id', kind: 'plugin', name: 'example-plugin' },
            operation: 'GenerateAi',
          }}
        />
      </tbody>
    </table>
  )
  expect(markup).toContain(`${label} plugin generate ai`)
})

test('a retired preview names its branch and why it closed', () => {
  const markup = renderToStaticMarkup(
    <table>
      <tbody>
        <AuditLogItemRow
          id={4}
          audit_date="1970-01-01T00:00:00Z"
          operation_type="PREVIEW_ENVIRONMENT_RETIRED"
          data={{
            project_id: 3,
            environment_id: 7,
            environment_name: 'feature-login',
            branch: 'feature/login',
            reason: { kind: 'pull_request_merged', number: 12 },
          }}
        />
      </tbody>
    </table>
  )
  expect(markup).toContain(
    'Retired the preview of branch &quot;feature/login&quot; because its pull request was merged'
  )
})

test('a new environment and its domain changes say what was touched', () => {
  const row = (operation: string, data: Record<string, unknown>) =>
    renderToStaticMarkup(
      <table>
        <tbody>
          <AuditLogItemRow
            id={5}
            audit_date="1970-01-01T00:00:00Z"
            operation_type={operation}
            data={data}
          />
        </tbody>
      </table>
    )
  expect(
    row('ENVIRONMENT_CREATED', {
      environment_name: 'staging',
      branch: 'develop',
    })
  ).toContain(
    'Created environment &quot;staging&quot; from branch &quot;develop&quot;'
  )
  const restored = { environment_name: 'staging', previous_branch: 'main' }
  expect(
    row('ENVIRONMENT_RESTORED', { ...restored, branch: 'develop' })
  ).toContain(
    'Restored deleted environment &quot;staging&quot; with its variables and secrets on branch &quot;develop&quot;, was &quot;main&quot;'
  )
  expect(
    row('ENVIRONMENT_RESTORED', { ...restored, branch: 'main' })
  ).not.toContain('was')
  const domain = { domain: 'staging.example.test' }
  expect(row('ENVIRONMENT_DOMAIN_ADDED', domain)).toContain(
    'Added domain staging.example.test to an environment'
  )
  expect(row('ENVIRONMENT_DOMAIN_DELETED', domain)).toContain(
    'Removed domain staging.example.test from an environment'
  )
})

test('a change made on the server host names the command, not system', () => {
  const markup = renderToStaticMarkup(
    <table>
      <tbody>
        <AuditLogItemRow
          id={7}
          audit_date="1970-01-01T00:00:00Z"
          operation_type="ADMIN_PASSWORD_RESET"
          data={{
            actor: {
              kind: 'host_command',
              command: 'temps reset-admin-password',
            },
            target_user_id: 1,
            username: 'Ada',
          }}
        />
      </tbody>
    </table>
  )
  expect(markup).toContain('Reset the password of Ada')
  expect(markup).toContain('Server host')
  expect(markup).toContain('Server host · temps reset-admin-password')
  expect(markup).not.toContain('>system<')
})

test('a record with a user is attributed to them whatever its payload says', () => {
  const markup = renderToStaticMarkup(
    <table>
      <tbody>
        <AuditLogItemRow
          id={8}
          audit_date="1970-01-01T00:00:00Z"
          operation_type="SETTINGS_UPDATED"
          user={{ id: 1, name: 'Ada', email: 'ada@example.com' }}
          data={{ actor: { kind: 'host_command', command: 'temps setup' } }}
        />
      </tbody>
    </table>
  )
  expect(markup).toContain('Ada')
  expect(markup).not.toContain('Server host')
})

test.each([
  ['started', 'Started restoring'],
  ['completed', 'Restored'],
  ['failed', 'Failed to restore'],
])('a %s service restore says so', (status, verb) => {
  const markup = renderToStaticMarkup(
    <table>
      <tbody>
        <AuditLogItemRow
          id={9}
          audit_date="1970-01-01T00:00:00Z"
          operation_type="EXTERNAL_SERVICE_RESTORE_RUN"
          data={{ status, source_service_name: 'orders-db' }}
        />
      </tbody>
    </table>
  )
  expect(markup).toContain(`${verb} external service`)
  expect(markup).toContain('orders-db')
})

test('a restore into a new service names it and does not guess where the backup came from', () => {
  const markup = renderToStaticMarkup(
    <table>
      <tbody>
        <AuditLogItemRow
          id={10}
          audit_date="1970-01-01T00:00:00Z"
          operation_type="EXTERNAL_SERVICE_RESTORE_RUN"
          data={{
            status: 'started',
            source_service_name: 'reports-db',
            target_service_name: 'new-db',
            backup_origin_service_ids: [7],
            cross_service: true,
          }}
        />
      </tbody>
    </table>
  )
  expect(markup).toContain(
    'Started restoring external service &quot;new-db&quot; from a backup'
  )
  expect(markup).not.toContain('reports-db')
})
