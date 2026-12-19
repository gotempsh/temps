// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * The coding agents `temps run` knows how to start in a sandbox.
 *
 * Each entry says which binary to run, which flag turns off the agent's own
 * per-command approval prompts (the sandbox is the isolation boundary, so
 * the prompts only get in the way, exactly as `sbx run claude` does it), and
 * which of the caller's environment variables carry its credential. Only
 * those variables leave the caller's machine; the rest of the environment
 * stays local.
 */

export interface AgentSpec {
  /** Executable name inside the sandbox. */
  binary: string
  /** Prepended unless already present or `--no-bypass` was given. */
  bypassArgs: string[]
  /** Forwarded to the agent process when set locally. */
  credentialEnv: string[]
  /** At least one of these should be set; otherwise warn. */
  requiredOneOf: string[]
}

export const AGENTS: Record<string, AgentSpec> = {
  claude: {
    binary: 'claude',
    bypassArgs: ['--dangerously-skip-permissions'],
    credentialEnv: [
      'CLAUDE_CODE_OAUTH_TOKEN',
      'ANTHROPIC_API_KEY',
      'ANTHROPIC_AUTH_TOKEN',
      'ANTHROPIC_BASE_URL',
      'ANTHROPIC_MODEL',
    ],
    requiredOneOf: ['CLAUDE_CODE_OAUTH_TOKEN', 'ANTHROPIC_API_KEY', 'ANTHROPIC_AUTH_TOKEN'],
  },
  codex: {
    binary: 'codex',
    bypassArgs: ['--dangerously-bypass-approvals-and-sandbox'],
    credentialEnv: ['OPENAI_API_KEY', 'OPENAI_BASE_URL', 'CODEX_API_KEY'],
    requiredOneOf: ['OPENAI_API_KEY', 'CODEX_API_KEY'],
  },
  opencode: {
    binary: 'opencode',
    bypassArgs: [],
    credentialEnv: ['ANTHROPIC_API_KEY', 'OPENAI_API_KEY', 'OPENROUTER_API_KEY'],
    requiredOneOf: [],
  },
}

/** Look up an agent, or describe one we have no defaults for. */
export function agentSpec(name: string): AgentSpec {
  return (
    AGENTS[name] ?? {
      binary: name,
      bypassArgs: [],
      credentialEnv: [],
      requiredOneOf: [],
    }
  )
}

/** The agent's arguments with its approval bypass in front, once. */
export function agentArgs(spec: AgentSpec, args: string[], bypass: boolean): string[] {
  if (!bypass) return args
  const missing = spec.bypassArgs.filter((flag) => !args.includes(flag))
  return [...missing, ...args]
}

/**
 * Variables to hand to the agent process: its credential variables that are
 * set locally, plus any the caller named with `--env NAME` or `--env NAME=VALUE`.
 */
export function sessionEnv(
  spec: AgentSpec,
  extra: string[],
  env: Record<string, string | undefined>,
): Record<string, string> {
  const vars: Record<string, string> = {}
  for (const key of spec.credentialEnv) {
    const value = env[key]
    if (value !== undefined && value !== '') vars[key] = value
  }
  for (const item of extra) {
    const eq = item.indexOf('=')
    if (eq === -1) {
      const value = env[item]
      if (value === undefined) {
        throw new Error(`--env ${item}: ${item} is not set in your environment`)
      }
      vars[item] = value
    } else {
      vars[item.slice(0, eq)] = item.slice(eq + 1)
    }
  }
  return vars
}

/** The sentence to warn with when no credential will reach the agent, or null. */
export function missingCredentialWarning(
  name: string,
  spec: AgentSpec,
  vars: Record<string, string>,
): string | null {
  if (spec.requiredOneOf.length === 0) return null
  if (spec.requiredOneOf.some((key) => key in vars)) return null
  const hint =
    name === 'claude'
      ? ' Create a long-lived token with `claude setup-token` and export CLAUDE_CODE_OAUTH_TOKEN.'
      : ''
  return (
    `No ${name} credential set (${spec.requiredOneOf.join(', ')}); the agent ` +
    `will only work if you already logged in inside this sandbox.${hint}`
  )
}
