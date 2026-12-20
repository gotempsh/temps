// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/** An administrative action on another user's sign-in. */
export type UserAccessAction = 'reset_sso_link' | 'revoke_sessions'

export type UserAccessActionTarget = {
  id: number
  name: string
  email: string
  action: UserAccessAction
}

/**
 * What each action's confirmation says. The dialog reads
 * "{verb} {resourceType} {name}?", so the person's name stays the last word.
 */
export function userAccessActionCopy(action: UserAccessAction): {
  verb: string
  resourceType: string
  consequences: string
} {
  switch (action) {
    case 'reset_sso_link':
      return {
        verb: 'Reset',
        resourceType: 'single sign-on for',
        consequences:
          'Unlinks the identity providers they sign in with and signs out all of their sessions. Their next single sign-on links an identity again. Use this when their account at the provider was replaced.',
      }
    case 'revoke_sessions':
      return {
        verb: 'Sign out',
        resourceType: 'every session of',
        consequences:
          'Ends every console session they have and their sign-ins to apps. Their password, second factor, roles and API keys are kept.',
      }
  }
}

/** The toast after an action, from how many sessions it ended. */
export function userAccessActionDone(
  action: UserAccessAction,
  name: string,
  sessionsRevoked: number
): string {
  const sessions =
    sessionsRevoked === 1 ? '1 session' : `${sessionsRevoked} sessions`
  return action === 'reset_sso_link'
    ? `Single sign-on reset for ${name}; ${sessions} signed out`
    : `${name} signed out of ${sessions}`
}
