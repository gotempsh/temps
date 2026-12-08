// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { randomBytes } from 'node:crypto'
import * as fs from 'node:fs'
import * as os from 'node:os'
import * as path from 'node:path'
import { execFileSync } from 'node:child_process'
import {
  bridgeKeyFilePath,
  bridgeUrlFromText,
  entryApiKey,
  localBridgeCommand,
  MCP_SERVER_NAME,
  ownEntry,
  privateFilePath,
  readKeyFile,
  redactSecrets,
  removeBridgeKeyFiles,
  restoreBridgeKeyFile,
  sameOrigin,
  writeBridgeKeyFile,
  type CliAdapterOptions,
  type InstallResult,
  type McpClientAdapter,
  type McpServerEntry,
} from './base.js'
import { execErrorMessage, resolveOnPath } from './exec-utils.js'

/**
 * Pulls the connection URL out of `claude mcp get <name>` stdout. Pure and
 * exported so the parsing logic is unit-testable without shelling out to a
 * real `claude` binary or mocking `execFileSync`.
 */
export function parseClaudeCodeMcpGetOutput(output: string): string | null {
  const match = output.match(/^\s*URL:\s*(\S+)/m)
  return match?.[1] ?? bridgeUrlFromText(output)
}

const CLAUDE_CODE_ID = 'claude-code'

/** Longest a `claude` command that changes a plugin's entry may run. */
const CLAUDE_TIMEOUT_MS = 30_000

/** The command that prints a plugin entry's headers from their private file. */
export function claudeCodeHeadersHelper(file: string, platform: NodeJS.Platform = process.platform): string {
  return platform === 'win32' ? `type "${file}"` : `cat '${file.replace(/'/g, `'\\''`)}'`
}

/**
 * A printed bridge command from the package it runs on: the package (`@temps-sdk/cli@1.2.3`),
 * then `mcp bridge` and its `--url` and `--folder` arguments; null when `text` starts no bridge.
 */
function bridgeTarget(text: string): string | null {
  const match = text.match(/(\S+)\s+mcp\s+bridge\b([^\n]*)/)
  if (!match) return null
  return `${match[1]} mcp bridge ${(match[2] ?? '').trim()}`.trim()
}

/**
 * Whether the entry `claude mcp get` printed is the one `entry` would install:
 * the same transport, and the same URL (HTTP) or the same instance and
 * folders (bridge). Only then is a refused duplicate already installed; an
 * HTTP entry asked to deploy folders, or a bridge asked for other folders,
 * is not.
 *
 * A bridge's folders are compared on `installedArgs`, the arguments as
 * Claude Code saved them, when they could be read. The printed line joins
 * them with spaces, so it cannot tell one folder named `/a --folder /b`
 * from the two folders `/a` and `/b`: from it alone a bridge matches only
 * when no requested argument has whitespace in it, and otherwise is
 * reported as set up differently, never as installed.
 */
export function claudeCodeEntryMatches(
  installed: string,
  entry: McpServerEntry,
  installedArgs: string[] | null = null,
): boolean {
  const target = bridgeTarget(installed)
  if (!entry.bridge) return target === null && parseClaudeCodeMcpGetOutput(installed) === entry.url
  if (target === null) return false
  // From the package on: a bridge pinned to another CLI version (one
  // installed before an upgrade) is not the one asked for, so it is
  // replaced rather than kept as already installed.
  const command = localBridgeCommand(entry, entry.bridge).args
  const wanted = command.slice(command.indexOf(entry.bridge.packageSpec))
  if (installedArgs) {
    const at = installedArgs.indexOf('bridge')
    return at > 1 && JSON.stringify(installedArgs.slice(at - 2)) === JSON.stringify(wanted)
  }
  if (wanted.some((arg) => /\s/.test(arg))) return false
  return JSON.stringify(target.split(/\s+/).filter(Boolean)) === JSON.stringify(wanted)
}

/**
 * The `claude mcp add` arguments for an entry: the HTTP endpoint, or the
 * bridge over stdio when it deploys local folders. The name comes before
 * `-e`, which takes several values, and `--` ends the options. `-e` values
 * are arguments, visible in the process list while `claude mcp add` runs, so
 * the bridge entry names the private key file (`bridgeKeyFilePath`) that
 * `addServer` writes, never the key itself.
 */
export function claudeCodeAddArgs(
  entry: McpServerEntry,
  keyFile: string = bridgeKeyFilePath(CLAUDE_CODE_ID, entry.url),
): string[] {
  if (entry.bridge) {
    const command = localBridgeCommand(entry, entry.bridge, keyFile)
    return [
      'mcp',
      'add',
      '--scope',
      'user',
      MCP_SERVER_NAME,
      ...Object.entries(command.env).flatMap(([name, value]) => ['-e', `${name}=${value}`]),
      '--',
      command.command,
      ...command.args,
    ]
  }
  return [
    'mcp',
    'add',
    '--transport',
    'http',
    '--scope',
    'user',
    MCP_SERVER_NAME,
    entry.url,
    '--header',
    `Authorization: Bearer ${entry.apiKey}`,
  ]
}

// Claude Code owns its own config format/location, so this shells out to the
// `claude` CLI (same as PostHog's installer) instead of hand-writing a JSON
// file -- that survives Claude Code changing its config shape underneath us.
export class ClaudeCodeAdapter implements McpClientAdapter {
  readonly id = CLAUDE_CODE_ID
  readonly label = 'Claude Code'
  private binary: string | null | undefined

  constructor(private readonly options: CliAdapterOptions = {}) {}

  private get serverName(): string {
    return this.options.serverName ?? MCP_SERVER_NAME
  }

  /** Whether this is Temps's own entry, the only one a bridge is installed under. */
  private get isTemps(): boolean {
    return this.serverName === MCP_SERVER_NAME
  }

  private get home(): string {
    return this.options.home ?? os.homedir()
  }

  private get env(): NodeJS.ProcessEnv {
    return this.options.env ?? process.env
  }

  /** Claude Code keeps one user configuration per config directory; key files are kept apart the same way. */
  private profile(): string {
    return this.env.CLAUDE_CONFIG_DIR ? path.resolve(this.env.CLAUDE_CONFIG_DIR) : ''
  }

  /**
   * The arguments of the user-scope `temps` entry as Claude Code saved them
   * (`.claude.json` in its config directory), or null when they cannot be
   * read. Only used to tell whether a refused install is already in place.
   */
  private installedArgs(): string[] | null {
    const dir = this.profile() || this.home
    try {
      const config = JSON.parse(fs.readFileSync(path.join(dir, '.claude.json'), 'utf8')) as {
        mcpServers?: Record<string, { args?: unknown }>
      }
      const args = config.mcpServers?.[this.serverName]?.args
      return Array.isArray(args) && args.every((arg) => typeof arg === 'string') ? args : null
    } catch {
      return null
    }
  }

  /** The user-scope `temps` entry as Claude Code saved it, or null. */
  private installedEntry(): Record<string, unknown> | null {
    const dir = this.profile() || this.home
    try {
      const config = JSON.parse(fs.readFileSync(path.join(dir, '.claude.json'), 'utf8')) as {
        mcpServers?: Record<string, Record<string, unknown>>
      }
      return ownEntry(config.mcpServers, this.serverName) ?? null
    } catch {
      return null
    }
  }

  async installedApiKey(): Promise<string | undefined> {
    const entry = this.installedEntry()
    const file = this.headersFileOf(entry)
    if (!file) return entryApiKey(entry)
    try {
      return entryApiKey({ headers: JSON.parse(readKeyFile(file) ?? '') as Record<string, unknown> })
    } catch {
      return undefined
    }
  }

  private keyFile(entry: McpServerEntry): string {
    return bridgeKeyFilePath(CLAUDE_CODE_ID, entry.url, this.profile(), this.home)
  }

  private findBinary(): string | null {
    if (this.options.binary) return this.options.binary
    if (this.binary !== undefined) return this.binary
    const candidates = [
      path.join(this.home, '.claude', 'local', 'claude'),
      '/usr/local/bin/claude',
      '/opt/homebrew/bin/claude',
    ]
    for (const candidate of candidates) {
      if (fs.existsSync(candidate)) {
        this.binary = candidate
        return candidate
      }
    }
    this.binary = resolveOnPath('claude')
    return this.binary
  }

  async isClientSupported(): Promise<boolean> {
    return this.findBinary() !== null
  }

  // `mcp get <name>` exits non-zero when the name isn't configured, unlike
  // grepping `mcp list` output for this.serverName -- a substring match
  // there false-positives on any unrelated server whose URL merely contains
  // "temps" (e.g. a server hosted at some-app.temps.example.com).
  private getServerEntry(binary: string): string | null {
    try {
      return execFileSync(binary, ['mcp', 'get', this.serverName], {
        stdio: ['ignore', 'pipe', 'pipe'],
        env: this.env,
      }).toString()
    } catch {
      return null
    }
  }

  async isServerInstalled(): Promise<boolean> {
    const binary = this.findBinary()
    if (!binary) return false
    // The user entry, which is what is added and removed: `claude mcp get`
    // answers with a project's when there is one of the same name.
    if (!this.isTemps) return this.installedEntry() !== null
    return this.getServerEntry(binary) !== null
  }

  async getServerUrl(): Promise<string | null> {
    const binary = this.findBinary()
    if (!binary) return null
    if (!this.isTemps) {
      const url = this.installedEntry()?.url
      return typeof url === 'string' ? url : null
    }
    const entry = this.getServerEntry(binary)
    if (!entry) return null
    return parseClaudeCodeMcpGetOutput(entry)
  }

  async addServer(entry: McpServerEntry): Promise<InstallResult> {
    const binary = this.findBinary()
    if (!binary) return { success: false, reason: 'The claude CLI was not found on PATH.' }
    if (!this.isTemps) return this.addPlugin(binary, entry)
    const keyFile = entry.bridge ? this.keyFile(entry) : undefined
    let previousKey: string | null = null
    if (keyFile) {
      try {
        previousKey = await writeBridgeKeyFile(keyFile, entry.apiKey)
      } catch (error) {
        return {
          success: false,
          reason: `Could not save the API key to ${keyFile} (${redactSecrets(execErrorMessage(error))}).`,
        }
      }
    }
    try {
      // The claude CLI's HTTP transport only accepts headers as a literal
      // --header value (no env-var-substitution flag, unlike Codex's
      // --bearer-token-env-var below) -- confirmed against `claude mcp add
      // --help`, which offers -e/--env only for stdio servers. This means the
      // key is briefly visible in this process's argv (e.g. /proc/<pid>/cmdline
      // on Linux) for the duration of the exec call. Tracked as a known
      // upstream limitation rather than worked around with a fragile hack.
      execFileSync(binary, claudeCodeAddArgs(entry, keyFile), { stdio: ['ignore', 'pipe', 'pipe'], env: this.env })
      return { success: true }
    } catch (error) {
      const reason = redactSecrets(execErrorMessage(error))
      // Claude kept whatever it had, so the key file goes back to what that
      // entry reads: a refused install never changes the key it sends.
      if (keyFile) await restoreBridgeKeyFile(keyFile, previousKey, entry.apiKey).catch(() => undefined)
      if (/already exists/i.test(reason)) {
        const installedText = this.getServerEntry(binary)
        const installed = installedText ? parseClaudeCodeMcpGetOutput(installedText) : null
        if (installedText && claudeCodeEntryMatches(installedText, entry, this.installedArgs())) {
          return { success: true, alreadyInstalled: true }
        }
        const where = installed ? ` for ${new URL(installed).origin}` : ''
        const how = sameOrigin(installed, entry.url) ? ', set up differently' : ''
        return {
          success: false,
          reason: `Claude Code already has a ${this.serverName} server${where}${how}. Run temps mcp remove claude-code, then add it again.`,
        }
      }
      return { success: false, reason }
    }
  }

  /** A new file for a plugin entry's `Authorization` header: never the one an entry already reads. */
  private newHeadersFile(url: string): string {
    const unique = `${randomBytes(6).toString('hex')}.json`
    return privateFilePath(CLAUDE_CODE_ID, `${this.profile()}\n${this.serverName}`, url, unique, this.home)
  }

  /** The private file an entry's headers come from, when it is one `addPlugin` wrote. */
  private headersFileOf(entry: Record<string, unknown> | null): string | undefined {
    if (typeof entry?.headersHelper !== 'string') return undefined
    const helper = entry.headersHelper
    const dir = path.join(this.home, '.temps', 'mcp')
    try {
      const name = fs.readdirSync(dir).find((file) => claudeCodeHeadersHelper(path.join(dir, file)) === helper)
      return name === undefined ? undefined : path.join(dir, name)
    } catch {
      return undefined
    }
  }

  private claude(binary: string, args: string[]): void {
    execFileSync(binary, args, {
      stdio: ['ignore', 'pipe', 'pipe'],
      env: this.env,
      timeout: this.options.timeoutMs ?? CLAUDE_TIMEOUT_MS,
    })
  }

  /**
   * Add a plugin's endpoint. Its key is never an argument: `claude` takes a
   * header only as one, and reads no JSON from stdin inside a session of its
   * own, so the entry names the command that prints the header from a private
   * file, which Claude Code runs each time it connects.
   */
  private async addPlugin(binary: string, entry: McpServerEntry): Promise<InstallResult> {
    const file = this.newHeadersFile(entry.url)
    const helper = claudeCodeHeadersHelper(file)
    const installed = () => this.installedEntry()?.headersHelper === helper
    let reason: string
    try {
      await writeBridgeKeyFile(file, JSON.stringify({ Authorization: `Bearer ${entry.apiKey}` }))
      const json = JSON.stringify({ type: 'http', url: entry.url, headersHelper: helper })
      this.claude(binary, ['mcp', 'add-json', '--scope', 'user', this.serverName, json])
      if (installed()) return { success: true }
      // One that drops what it does not know would connect without the key.
      this.claude(binary, ['mcp', 'remove', '--scope', 'user', this.serverName])
      reason = 'This Claude Code is too old for it. Update it (claude update), then try again.'
    } catch (error) {
      // Stopped for taking too long, it may have saved the entry all the same.
      if (installed()) return { success: true }
      reason = redactSecrets(execErrorMessage(error)).trim()
    }
    await fs.promises.rm(file, { force: true }).catch(() => undefined)
    return {
      success: false,
      reason: /already exists/i.test(reason)
        ? `Claude Code already has a server named ${this.serverName}. Run temps mcp remove claude-code --plugin ${this.serverName}, then add it again.`
        : reason,
    }
  }

  /** Remove a plugin's user entry, the one `installedEntry` read, and its key's file. */
  private async removePlugin(binary: string): Promise<InstallResult> {
    const entry = this.installedEntry()
    if (!entry) return { success: true, alreadyInstalled: true }
    const file = this.headersFileOf(entry)
    try {
      this.claude(binary, ['mcp', 'remove', '--scope', 'user', this.serverName])
    } catch (error) {
      return { success: false, reason: redactSecrets(execErrorMessage(error)).trim() }
    }
    if (file) await fs.promises.rm(file, { force: true })
    return { success: true }
  }

  async removeServer(): Promise<InstallResult> {
    const binary = this.findBinary()
    if (!binary) return { success: false, reason: 'The claude CLI was not found on PATH.' }
    if (!this.isTemps) return this.removePlugin(binary)
    try {
      execFileSync(binary, ['mcp', 'remove', '--scope', 'user', this.serverName], {
        stdio: ['ignore', 'pipe', 'pipe'],
        env: this.env,
      })
      await removeBridgeKeyFiles(CLAUDE_CODE_ID, this.profile(), this.home)
      return { success: true }
    } catch (error) {
      const reason = redactSecrets(execErrorMessage(error))
      if (/no such|not found/i.test(reason)) {
        await removeBridgeKeyFiles(CLAUDE_CODE_ID, this.profile(), this.home).catch(() => undefined)
        return { success: true, alreadyInstalled: true }
      }
      return { success: false, reason }
    }
  }

  async describeTarget(): Promise<string> {
    // The profile's own settings file: each CLAUDE_CONFIG_DIR is another
    // install, with its own key.
    const settings = path.join(this.profile() || this.home, '.claude.json')
    return `claude mcp add --scope user ${this.serverName} (Claude Code's user settings in ${settings})`
  }
}
