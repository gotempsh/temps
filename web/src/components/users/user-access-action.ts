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

/** What each action says before and after it runs. */
export function userAccessActionCopy(
  action: UserAccessAction,
  name: string
): { title: string; description: string; confirm: string } {
  switch (action) {
    case 'reset_sso_link':
      return {
        title: `Reset single sign-on for ${name}?`,
        description:
          'Unlinks the identity providers they sign in with and signs out all of their sessions. Their next single sign-on links an identity again. Use this when their account at the provider was replaced.',
        confirm: 'Reset link',
      }
    case 'revoke_sessions':
      return {
        title: `Sign out ${name} everywhere?`,
        description:
          'Ends every console session they have and their sign-ins to apps. Their password, second factor, roles and API keys are kept.',
        confirm: 'Sign out',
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
