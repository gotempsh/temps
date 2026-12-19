// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'

import { agentArgs, agentSpec, missingCredentialWarning, sessionEnv } from './agents'

describe('agentArgs', () => {
  test('puts the approval bypass in front of the caller\'s arguments', () => {
    expect(agentArgs(agentSpec('claude'), ['-p', 'hi'], true)).toEqual([
      '--dangerously-skip-permissions',
      '-p',
      'hi',
    ])
  })

  test('does not add the bypass twice when an ADE already passes it', () => {
    expect(agentArgs(agentSpec('claude'), ['--dangerously-skip-permissions', '-c'], true)).toEqual([
      '--dangerously-skip-permissions',
      '-c',
    ])
  })

  test('--no-bypass leaves the arguments alone', () => {
    expect(agentArgs(agentSpec('codex'), ['exec', 'x'], false)).toEqual(['exec', 'x'])
  })

  test('an unknown agent runs as a plain binary with no extras', () => {
    const spec = agentSpec('aider')
    expect(spec.binary).toBe('aider')
    expect(agentArgs(spec, ['--yes'], true)).toEqual(['--yes'])
  })
})

describe('sessionEnv', () => {
  const local = {
    CLAUDE_CODE_OAUTH_TOKEN: 'tok',
    ANTHROPIC_API_KEY: '',
    AWS_SECRET_ACCESS_KEY: 'must-not-leak',
    MY_FLAG: '1',
  }

  test('forwards only the agent\'s credential variables that are set', () => {
    expect(sessionEnv(agentSpec('claude'), [], local)).toEqual({ CLAUDE_CODE_OAUTH_TOKEN: 'tok' })
  })

  test('never forwards unrelated secrets from the local environment', () => {
    expect(sessionEnv(agentSpec('codex'), [], local)).toEqual({})
  })

  test('--env NAME copies a local variable and NAME=VALUE sets one', () => {
    expect(sessionEnv(agentSpec('codex'), ['MY_FLAG', 'X=a=b'], local)).toEqual({
      MY_FLAG: '1',
      X: 'a=b',
    })
  })

  test('--env NAME that is not set is an error naming it', () => {
    expect(() => sessionEnv(agentSpec('codex'), ['NOPE'], local)).toThrow(/NOPE is not set/)
  })
})

describe('missingCredentialWarning', () => {
  test('warns and points at setup-token when Claude has no credential', () => {
    const msg = missingCredentialWarning('claude', agentSpec('claude'), {})
    expect(msg).toContain('CLAUDE_CODE_OAUTH_TOKEN')
    expect(msg).toContain('claude setup-token')
  })

  test('is quiet when a credential is present or none is expected', () => {
    expect(missingCredentialWarning('claude', agentSpec('claude'), { ANTHROPIC_API_KEY: 'k' })).toBeNull()
    expect(missingCredentialWarning('aider', agentSpec('aider'), {})).toBeNull()
  })
})
