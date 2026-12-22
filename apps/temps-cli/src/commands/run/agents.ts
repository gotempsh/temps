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
  /**
   * Prepended unless `--no-bypass` was given or the caller's arguments
   * choose the agent's approval mode themselves (see `ownModeArgs`).
   */
  bypassArgs: string[]
  /**
   * Options by which a caller says how the agent asks for approval. With
   * one of them (or a bypass flag) among the arguments, no bypass is added:
   * it would override that choice, or be refused next to it.
   */
  ownModeArgs: string[]
  /** Configuration keys that do the same, as in `-c key=value`. */
  ownModeConfig: string[]
  /** Forwarded to the agent process when set locally. */
  credentialEnv: string[]
  /** At least one of these should be set; otherwise warn. */
  requiredOneOf: string[]
}

export const AGENTS: Record<string, AgentSpec> = {
  claude: {
    binary: 'claude',
    bypassArgs: ['--dangerously-skip-permissions'],
    ownModeArgs: ['--permission-mode', '--permission-prompt-tool', '--permission-prompts'],
    ownModeConfig: [],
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
    ownModeArgs: ['--yolo', '-a', '--ask-for-approval', '--approve-for-me', '-s', '--sandbox', '--full-auto'],
    ownModeConfig: ['approval_policy', 'sandbox_mode'],
    credentialEnv: ['OPENAI_API_KEY', 'OPENAI_BASE_URL', 'CODEX_API_KEY'],
    requiredOneOf: ['OPENAI_API_KEY', 'CODEX_API_KEY'],
  },
  opencode: {
    binary: 'opencode',
    bypassArgs: [],
    ownModeArgs: [],
    ownModeConfig: [],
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
      ownModeArgs: [],
      ownModeConfig: [],
      credentialEnv: [],
      requiredOneOf: [],
    }
  )
}

/** Whether `arg` is `option`, alone or with its value attached (`--mode=x`, `-ax`). */
function isOption(arg: string, option: string): boolean {
  if (arg === option) return true
  return option.startsWith('--') ? arg.startsWith(`${option}=`) : arg.startsWith(option) && !arg.startsWith('--')
}

/** Whether the caller's arguments already say how the agent asks for approval. */
function choosesOwnMode(spec: AgentSpec, args: string[]): boolean {
  const options = [...spec.bypassArgs, ...spec.ownModeArgs]
  return args.some((arg, i) => {
    if (options.some((option) => isOption(arg, option))) return true
    // `-c key=value`, `--config key=value` or `--config=key=value`.
    const setting = arg === '-c' || arg === '--config' ? args[i + 1] : /^--config=(.*)$/s.exec(arg)?.[1]
    return setting !== undefined && spec.ownModeConfig.some((key) => setting.startsWith(`${key}=`))
  })
}

/**
 * The agent's arguments with its approval bypass in front. Left as they are
 * when they choose an approval mode themselves: the bypass would override a
 * caller who asked to be asked (Claude) or make the agent refuse to start
 * (Codex takes one of the two, not both).
 */
export function agentArgs(spec: AgentSpec, args: string[], bypass: boolean): string[] {
  if (!bypass || choosesOwnMode(spec, args)) return args
  return [...spec.bypassArgs, ...args]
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
