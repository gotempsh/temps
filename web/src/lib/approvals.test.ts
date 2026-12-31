// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import {
  APPROVAL_REQUESTS_PATH,
  approvalActionLabel,
  approvalDecisions,
  approvalsForProjectPath,
  approvalRequestId,
  approvalRequesterKindLabel,
  approvalRequiredToast,
  approvalsNavDetail,
  approvalStatusBadge,
  isApprovalNotAvailable,
  isApprovalRequired,
  isApprovalsQuery,
  pendingApprovalsLine,
  reportApproveFailure,
  unlessHeldForApproval,
} from './approvals'

describe('a held change', () => {
  const held = {
    title: 'Approval Required',
    error_code: 'APPROVAL_REQUIRED',
    approval_request_id: 12,
  }

  test('is recognised whether the code is on the body or in extensions', () => {
    expect(isApprovalRequired(held)).toBe(true)
    expect(
      isApprovalRequired({ extensions: { error_code: 'APPROVAL_REQUIRED' } })
    ).toBe(true)
    expect(isApprovalRequired({ error_code: 'STEP_UP_REQUIRED' })).toBe(false)
    expect(isApprovalRequired(undefined)).toBe(false)
    expect(isApprovalRequired('APPROVAL_REQUIRED')).toBe(false)
  })

  test('is not confused with a path that cannot be held', () => {
    expect(isApprovalNotAvailable(held)).toBe(false)
    expect(
      isApprovalNotAvailable({ error_code: 'APPROVAL_NOT_AVAILABLE' })
    ).toBe(true)
  })

  test('names its request only when the id is an integer', () => {
    expect(approvalRequestId(held)).toBe(12)
    expect(approvalRequestId({ approval_request_id: '12' })).toBeUndefined()
    expect(approvalRequestId({ approval_request_id: 1.5 })).toBeUndefined()
  })

  test('tells the requester nothing changed yet and where to look', () => {
    const toast = approvalRequiredToast(held)
    expect(toast.description).toContain('Request #12')
    expect(toast.description).toContain('Nothing changed yet')
    expect(toast.actionPath).toBe(APPROVAL_REQUESTS_PATH)
    expect(approvalRequiredToast({}).description).not.toContain('#')
  })
})

test('every gated action has a readable label, and an unknown one is worded', () => {
  for (const action of [
    'create_project',
    'change_project_source',
    'update_compose_security_policy',
    'change_approval_settings',
    'deploy_to_protected_environment',
    'promote_to_protected_environment',
    'rollback_protected_environment',
    'unprotect_environment',
    'create_user',
    'restore_user',
    'assign_role',
    'change_user_email',
    'reset_user_password',
    'reset_user_mfa',
    'reset_user_sso_link',
    'create_oidc_provider',
    'update_oidc_provider',
    'create_oidc_role_mapping',
    'delete_oidc_role_mapping',
    'enable_cloud_console_access',
  ]) {
    expect(approvalActionLabel(action)).not.toContain('_')
  }
  expect(approvalActionLabel('rotate_cluster_ca')).toBe('Rotate cluster ca')
  expect(approvalActionLabel('')).toBe('Change')
})

test('requester kinds and statuses have labels, with a fallback', () => {
  expect(approvalRequesterKindLabel('api_key')).toBe('API key')
  expect(approvalRequesterKindLabel('new_kind')).toBe('new kind')
  expect(approvalStatusBadge('pending')).toEqual({
    label: 'Waiting',
    tone: 'warning-subtle',
  })
  // It may have changed its target: never shown as failed.
  expect(approvalStatusBadge('interrupted')).toEqual({
    label: 'Outcome unknown',
    tone: 'warning-subtle',
  })
  expect(approvalStatusBadge('mystery').label).toBe('mystery')
})

test('the count beside Approvals shows only what waits for this person', () => {
  expect(approvalsNavDetail(undefined)).toBeUndefined()
  expect(
    approvalsNavDetail({ configured: false, awaiting_my_decision: 3 })
  ).toBeUndefined()
  expect(
    approvalsNavDetail({ configured: true, awaiting_my_decision: 0 })
  ).toBeUndefined()
  expect(
    approvalsNavDetail({ configured: true, awaiting_my_decision: 3 })
  ).toBe('3')
  expect(
    approvalsNavDetail({ configured: true, awaiting_my_decision: 250 })
  ).toBe('99+')
})

test('a held change refreshes only the approvals reads', () => {
  expect(isApprovalsQuery([{ _id: 'listApprovalRequests', query: {} }])).toBe(
    true
  )
  expect(isApprovalsQuery([{ _id: 'getApprovalsStatus' }])).toBe(true)
  expect(isApprovalsQuery([{ _id: 'listProjects' }])).toBe(false)
  expect(isApprovalsQuery(['getApprovalsStatus'])).toBe(false)
  expect(isApprovalsQuery([])).toBe(false)
})

test('a project shows how many of its changes wait, and links to them', () => {
  expect(pendingApprovalsLine(0)).toBeUndefined()
  expect(pendingApprovalsLine(-1)).toBeUndefined()
  expect(pendingApprovalsLine(1)).toContain('1 change to this service waits')
  expect(pendingApprovalsLine(3)).toContain('3 changes to this service wait')
  expect(approvalsForProjectPath(7)).toBe('/settings/approvals?project=7')
})

describe('the decisions offered on a request', () => {
  test('a request someone else asked for can be approved or rejected', () => {
    expect(approvalDecisions({ can_decide: true, can_approve: true })).toEqual({
      approve: true,
      reject: true,
      rejectOnly: false,
    })
  })

  test('a request whose credential no longer stands can only be rejected', () => {
    expect(approvalDecisions({ can_decide: true, can_approve: false })).toEqual(
      {
        approve: false,
        reject: true,
        rejectOnly: true,
      }
    )
  })

  test('the requester, or whoever made their credential, is offered nothing', () => {
    expect(
      approvalDecisions({ can_decide: false, can_approve: false })
    ).toEqual({
      approve: false,
      reject: false,
      rejectOnly: false,
    })
  })
})

describe('failure handlers on gated actions', () => {
  const held = { error_code: 'APPROVAL_REQUIRED', approval_request_id: 41 }
  const refused = { error_code: 'FORBIDDEN', detail: 'No access' }

  test('a held change is not also reported as a failure', () => {
    const seen: unknown[] = []
    const onError = unlessHeldForApproval((error: unknown, variables: string) =>
      seen.push([error, variables])
    )
    onError(held, 'promote')
    expect(seen).toEqual([])
    onError(refused, 'promote')
    expect(seen).toEqual([[refused, 'promote']])
  })

  test('an approve the verification dialog does not take is announced', () => {
    const announced: unknown[] = []
    const tooRecent = { error_code: 'APPROVER_MFA_TOO_RECENT', detail: 'x' }
    reportApproveFailure(
      tooRecent,
      () => false,
      (error) => announced.push(error)
    )
    expect(announced).toEqual([tooRecent])

    reportApproveFailure(
      { error_code: 'STEP_UP_REQUIRED' },
      () => true,
      (error) => announced.push(error)
    )
    expect(announced).toEqual([tooRecent])
  })
})
