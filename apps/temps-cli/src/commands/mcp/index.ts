// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { Command } from 'commander'
import { createApiKey, deleteApiKey, getApiKey, getCredentialLimits, getSettings, updateSettings } from '../../api/sdk.gen.js'
import type { AppSettings } from '../../api/types.gen.js'
import { loginWithDevice } from '../auth/login.js'
import { getActiveContext, getContext, listContexts } from '../../config/contexts.js'
import { credentials, getApiUrl, requireAuth } from '../../config/store.js'
import { client, getErrorMessage, getWebUrl, latestExpiryAllowed, setupClient } from '../../lib/api-client.js'
import { settingsWriteBody, settingsWriteError } from '../../lib/settings-revision.js'
import { header, icons, info, keyValue, newline, success, warning, failure, cancelled } from '../../ui/output.js'
import { promptConfirm, promptSearch, promptSelect, promptText } from '../../ui/prompts.js'
import { withSpinner } from '../../ui/spinner.js'
import { shellQuote } from '../../ui/terminal.js'
import { printTable, type TableColumn } from '../../ui/table.js'
import { CLIENT_ADAPTERS, getClientAdapter, getPluginClientAdapter, listClientIds } from './clients/index.js'
import { TOKEN_ENV_VAR as CODEX_TOKEN_ENV_VAR } from './clients/codex.js'
import type { InstallResult, McpClientAdapter, McpServerEntry } from './clients/base.js'
import { buildMcpUrl, isValidGroupKey, parseMcpUrl, TOOL_GROUPS } from './groups.js'
import { checkMcpKey, probeMcpEndpoint } from './probe.js'
import {
  isPluginMcpUrl,
  PLUGIN_CLIENT_IDS,
  pluginKeyBody,
  pluginMcpUrl,
  pluginNameProblem,
  probePluginMcp,
} from './plugin.js'
import { bridgeAction, bridgePackageSpec, checkBridgeAddress, resolveFolder } from './bridge.js'
import * as fs from 'node:fs'
import { randomBytes } from 'node:crypto'
import { addCredentialSources } from '../../lib/value-source.js'
import {
  forgetMintedKey,
  installScope,
  isRecordedKey,
  keyDigest,
  mintedKeyFor,
  mintedKeysFor,
  recordedDigests,
  recordMintedKey,
  type MintedKey,
} from './minted-keys.js'

/**
 * The scheme+host+port a URL resolves to, for comparing whether two URLs
 * point at the same Temps instance. Deliberately includes the scheme, not
 * just host:port -- a saved https:// context's bearer key must never be
 * treated as valid for an http:// target sharing the same hostname, which
 * would bind (and potentially transmit) that credential over plaintext.
 * Returns null for an unparsable URL so callers treat it as "no match"
 * rather than crashing.
 */
export function originOf(url: string): string | null {
  try {
    return new URL(url).origin
  } catch {
    return null
  }
}

/**
 * Finds a saved CLI context whose URL points at the same origin (scheme,
 * host, and port) as `url`, if any. Used to decide whether a credential is
 * actually bound to a target -- see `ensureMcpAuth`'s doc comment for why
 * this matters.
 */
async function findContextByUrl(url: string): Promise<{ url: string; apiKey: string } | null> {
  const target = originOf(url)
  if (!target) return null
  // The one in use (or named with --target-context) first: two accounts may
  // be saved for one instance, and the other is not who this was asked as.
  const active = await getActiveContext()
  if (active && originOf(active.url) === target) return active
  const contexts = await listContexts()
  return contexts.find((c) => originOf(c.url) === target) ?? null
}

/**
 * Auth gate for the mcp command family. Unlike the plain `requireAuth()` used
 * by every other command (which just errors out with "run `temps login`"),
 * this offers to run the device-flow login right here -- the mcp wizard is
 * commonly someone's first CLI interaction on a machine, so making them stop,
 * remember the separate `login` command, and re-run `mcp add` is unnecessary
 * friction. Skipped entirely in `--yes` (non-interactive) mode, where the
 * caller must already have a valid context or pass `--api-key`.
 *
 * SECURITY: when `urlOverride` names a specific target, this must NEVER fall
 * back to whatever credential happens to be ambiently active for a
 * *different* server. `credentials.isAuthenticated()` / `requireAuth()` are
 * URL-agnostic -- they answer "is *some* session active", not "is a session
 * active *for this host*". Without this check, `mcp add --url <anything>`
 * (or the "Enter a different URL..." wizard prompt) would silently reuse the
 * active context's API key for whatever URL was given, which sends that key
 * as an Authorization header to it -- e.g. a mistyped or malicious URL would
 * receive a fully working credential for the real instance it belongs to.
 */
async function ensureMcpAuth(opts: { yes?: boolean; urlOverride?: string } = {}): Promise<string> {
  if (opts.urlOverride) {
    const matched = await findContextByUrl(opts.urlOverride)
    if (matched) {
      return matched.apiKey
    }

    if (opts.yes) {
      console.error(
        `Not authenticated to ${opts.urlOverride} and no --api-key provided. ` +
          'Refusing to reuse a credential from a different Temps instance.',
      )
      process.exit(1)
    }

    warning(`No saved login is bound to ${opts.urlOverride}.`)
    info("Your active session's key belongs to a different server and will not be reused for it.")
    const wantsLogin = await promptConfirm({
      message: `Log in to ${opts.urlOverride} now?`,
      default: true,
    })
    if (!wantsLogin) {
      console.error(`Not authenticated to ${opts.urlOverride}. Please run: temps login ${opts.urlOverride}`)
      process.exit(1)
    }

    await loginWithDevice({ url: opts.urlOverride })
    const ctx = await findContextByUrl(opts.urlOverride)
    if (ctx) return ctx.apiKey
    // loginWithDevice always establishes a context for the URL it was given;
    // this is an unreachable safety net, not an expected path.
    console.error(`Login to ${opts.urlOverride} did not produce a usable session.`)
    process.exit(1)
  }

  // No specific target named -- fall back to the ambient session, same as
  // every other CLI command.
  if (await credentials.isAuthenticated()) {
    return requireAuth()
  }
  if (opts.yes) {
    return requireAuth() // prints "Not authenticated..." and exits, same as before
  }

  warning('Not logged in to the Temps CLI yet.')
  const wantsLogin = await promptConfirm({
    message: 'Log in now?',
    default: true,
  })
  if (!wantsLogin) {
    return requireAuth() // reuses the standard "run `temps login`" exit
  }

  const url = await promptText({
    message: 'Temps server URL (leave blank to use the default)',
    default: getApiUrl(),
  })

  await loginWithDevice({ url: url || undefined })
  return requireAuth()
}

/**
 * Normalizes an explicit --url override to the same "web root, no /api
 * suffix" shape getWebUrl() returns, so callers can pass either form.
 * Undefined falls through to the existing context/env-resolved default.
 */
function resolveWebUrl(urlOverride: string | undefined): string {
  if (!urlOverride) return getWebUrl()
  return urlOverride.replace(/\/+$/, '').replace(/\/api$/, '')
}

const URL_OPTION_DESCRIPTION =
  'Target this Temps instance directly (e.g. copied from the Settings UI), without needing a saved CLI context or changing the active one. Defaults to the current context/login when omitted.'

/** Sentinel choice value for "type a URL instead of picking a saved context". */
const CUSTOM_TARGET = '__custom_url__'

interface McpTarget {
  url?: string
  apiKey?: string
}

/**
 * The wizard's first step: which Temps instance to configure. Defaults to
 * the active context (Enter reproduces today's behavior) so this never adds
 * friction for the common case, but makes the choice explicit instead of
 * silently trusting whatever happens to be active -- especially important
 * for `mcp add`, which can end up embedding the wrong server's API key into
 * an AI client's config if the wrong instance is picked (see addAction).
 *
 * Skipped (returns { url: options.url }) when --url was already passed
 * explicitly, in --yes mode (must stay non-interactive), or when there are
 * no saved contexts at all -- ensureMcpAuth's own "log in now?" prompt
 * covers that last case instead.
 */
async function selectMcpTarget(options: { url?: string; yes?: boolean }): Promise<McpTarget> {
  if (options.url || options.yes) return { url: options.url }

  const contexts = await listContexts()
  if (contexts.length === 0) return {}

  const active = await getActiveContext()
  // Active context first so it's always in view on the initial (unfiltered)
  // page, regardless of how many contexts are configured -- this is the
  // "just press Enter" fast path. Typing filters by name OR url (the search
  // term is matched against `description` too), which matters once there
  // are more contexts than fit on one page.
  const ordered = active ? [active, ...contexts.filter((c) => c.name !== active.name)] : contexts

  const selected = await promptSearch({
    message: 'Which Temps instance do you want to configure? (type to search)',
    choices: [
      ...ordered.map((c) => ({
        name: `${c.name}${active?.name === c.name ? '  [current]' : ''}`,
        value: c.name,
        description: c.url,
      })),
      {
        name: 'Enter a different URL...',
        value: CUSTOM_TARGET,
        alwaysShow: true,
      },
    ],
  })

  if (selected === CUSTOM_TARGET) {
    const url = await promptText({ message: 'Temps server URL' })
    if (!url) return {}
    // If the typed URL happens to match a saved context (same host), bind
    // its known-good credential instead of leaving this unbound -- avoids
    // an unnecessary re-login and, more importantly, ensures the credential
    // ensureMcpAuth resolves later is actually known to belong to this URL
    // rather than falling through to an ambient key for a different server.
    const matched = await findContextByUrl(url)
    return matched ? { url, apiKey: matched.apiKey } : { url }
  }

  const ctx = await getContext(selected)
  return ctx ? { url: ctx.url, apiKey: ctx.apiKey } : {}
}

interface AddOptions {
  groups?: string
  write?: boolean
  yes?: boolean
  apiKey?: string
  url?: string
  deployFolder?: string[]
  plugin?: string
}

/** Collects a repeatable option's values. */
function collect(value: string, previous: string[] = []): string[] {
  return [...previous, value]
}

/** The version `mcp add` pins the bridge to: this CLI's own. */
let cliVersion = 'latest'

export function registerMcpCommands(program: Command): void {
  cliVersion = program.version() ?? 'latest'
  const mcp = program
    .command('mcp')
    .description(
      'Configure this Temps instance as an MCP server for AI clients (Claude Code, Claude Desktop, Codex, Cursor, VS Code, Windsurf, Zed)',
    )

  mcp
    .command('enable')
    .description('Enable the Temps MCP server on this instance (admin, one-time per instance)')
    .option('-u, --url <url>', URL_OPTION_DESCRIPTION)
    .action(enableAction)

  mcp
    .command('disable')
    .description('Disable the Temps MCP server on this instance (admin)')
    .option('-u, --url <url>', URL_OPTION_DESCRIPTION)
    .action(disableAction)

  const addCommand = mcp
    .command('add [client]')
    .description(
      `Configure an AI client to connect to this Temps instance over MCP. Clients: ${listClientIds().join(', ')}`,
    )
    .option(
      '-g, --groups <groups>',
      'Legacy tool-group filter (optional; does not restrict temps/temps_write permissions)',
    )
    .option('-w, --write', 'Enable write tools (deploy, delete, restart, etc). Default: read-only')
    .option('-k, --api-key <key>', 'Use this API key instead of creating or prompting for one')
    .option('-u, --url <url>', URL_OPTION_DESCRIPTION)
    .option(
      '-y, --yes',
      'Skip prompts and confirmation (uses defaults; requires --api-key or an existing login; creates a key for the app: read-only, or with --write one that can make changes)',
    )
    .option(
      '-d, --deploy-folder <dir>',
      'Let the agent deploy project folders from this computer, from inside this folder (repeatable). The app then runs the Temps bridge locally (temps mcp bridge) instead of connecting over HTTP. Implies --write',
      collect,
    )
    .option(
      '-p, --plugin <name>',
      `Connect to the MCP endpoint this plugin serves itself instead of to Temps: its tools appear by name and run without Temps confirming them. Creates a 90-day key with projects:read (and projects:write with --write). Clients: ${PLUGIN_CLIENT_IDS.join(', ')}`,
    )
    .action(addAction)
  addCredentialSources(addCommand, [{ flag: 'api-key', what: 'the API key' }])

  mcp
    .command('bridge')
    .description(
      'Run the Temps MCP server on this computer over stdio, adding a tool that deploys local folders. AI apps start this themselves (see mcp add --deploy-folder); the API key comes from TEMPS_API_KEY',
    )
    .option('-u, --url <url>', 'The address of your Temps console (default: TEMPS_URL)')
    .option('-f, --folder <dir>', 'A folder the agent may deploy from, with everything inside it (repeatable)', collect)
    .action(bridgeAction)

  mcp
    .command('remove [client]')
    .description('Remove the Temps MCP server from an AI client')
    .option('-p, --plugin <name>', "Remove this plugin's own MCP endpoint instead (see mcp add --plugin)")
    .action(removeAction)

  mcp
    .command('status')
    .description('Show whether this instance has MCP enabled and which AI clients are configured')
    .option('-u, --url <url>', URL_OPTION_DESCRIPTION)
    .action(statusAction)
}

async function setMcpServerEnabled(enabled: boolean, urlOverride?: string): Promise<void> {
  // The resolved key must actually be wired into setupClient -- passing it
  // no apiKeyOverride would fall through to the ambient credential
  // regardless of what ensureMcpAuth just verified for urlOverride.
  const apiKey = await ensureMcpAuth({ urlOverride })
  await setupClient(urlOverride, apiKey)

  await withSpinner(enabled ? 'Enabling the Temps MCP server...' : 'Disabling the Temps MCP server...', async () => {
    // PUT /settings replaces every field not present in the body with its
    // Rust default, so this must send the full current settings with only
    // mcp_server changed -- same rule as apps/temps-cli/src/commands/settings/index.ts.
    const { data: currentSettings, error: getError } = await getSettings({
      client,
    })
    if (getError) throw new Error(getErrorMessage(getError))

    const { error } = await updateSettings({
      client,
      body: settingsWriteBody(currentSettings, {
        mcp_server: { enabled },
      }) as AppSettings,
    })
    if (error) throw new Error(settingsWriteError(error))
  })
}

async function enableAction(options: { url?: string }): Promise<void> {
  await setMcpServerEnabled(true, options.url)
  success('MCP server enabled.')
  info(
    'Run `bunx @temps-sdk/cli mcp add <client>` to connect an AI client (Claude Code, Claude Desktop, Codex, Cursor, VS Code, Windsurf, Zed).',
  )
}

async function disableAction(options: { url?: string }): Promise<void> {
  await setMcpServerEnabled(false, options.url)
  success('MCP server disabled.')
  info('AI clients configured with `mcp add` will stop working until this is enabled again.')
}

/** Say why nothing was done; a script must not carry on as if it were. */
function refuse(message: string): void {
  warning(message)
  process.exitCode = 1
}

/** The app's adapter for a plugin's own entry; says why there is none. */
function pluginAdapter(clientId: string, plugin: string) {
  const adapter = getPluginClientAdapter(clientId, plugin)
  if (!adapter) {
    refuse(
      `"${clientId}" cannot connect to a plugin's own endpoint. Clients: ${PLUGIN_CLIENT_IDS.join(', ')}. Connect it through Temps instead: run this without --plugin.`,
    )
  }
  return adapter
}

async function addAction(clientArg: string | undefined, options: AddOptions): Promise<void> {
  const { plugin } = options
  if (plugin !== undefined) {
    const problem = pluginNameProblem(plugin)
    if (problem) return refuse(problem)
    if (options.groups || options.deployFolder?.length) {
      return refuse("--groups and --deploy-folder are Temps's own; they cannot be combined with --plugin.")
    }
    // Nothing between the app and the plugin holds a key back, so the key's
    // own permissions are what makes a connection read-only.
    if (options.apiKey) {
      return refuse('--plugin creates a key limited to what it is for; it cannot be combined with --api-key.')
    }
  }
  const target = await selectMcpTarget({ url: options.url, yes: options.yes })
  // The credential ensureMcpAuth resolves here is guaranteed bound to
  // target.url (or the process exits) -- never an ambient key for a
  // different server. Reused below instead of re-deriving via requireAuth().
  const authenticatedApiKey = await ensureMcpAuth({
    yes: options.yes,
    urlOverride: target.url,
  })
  await setupClient(target.url, target.apiKey ?? authenticatedApiKey)

  const clientId =
    clientArg ||
    (await promptSelect({
      message: 'Which AI client do you want to configure?',
      choices: CLIENT_ADAPTERS.filter(
        (c) => plugin === undefined || getPluginClientAdapter(c.id, plugin) !== undefined,
      ).map((c) => ({ name: c.label, value: c.id })),
    }))

  const adapter = plugin === undefined ? getClientAdapter(clientId) : pluginAdapter(clientId, plugin)
  if (!adapter) {
    if (plugin === undefined) failure(`Unknown client "${clientId}". Available: ${listClientIds().join(', ')}`)
    return
  }

  // MCP endpoints (/mcp, /mcp/tools) are mounted at the server root, not under
  // /api like the REST API -- getApiUrl() (used by the generated client) would
  // build a URL that always 404s here. resolveWebUrl() strips the /api suffix
  // (and honors the instance chosen above, whether via --url or the picker).
  const mcpBaseUrl = resolveWebUrl(target.url)

  const pluginUrl = plugin === undefined ? undefined : pluginMcpUrl(mcpBaseUrl, plugin)
  if (plugin !== undefined && pluginUrl !== undefined) {
    const answer = await withSpinner(`Checking for the MCP endpoint of ${plugin}...`, () =>
      probePluginMcp(pluginUrl, target.apiKey ?? authenticatedApiKey),
    )
    if (!answer.supported) {
      return refuse(`Plugin ${plugin} cannot be connected at ${pluginUrl}: ${answer.reason}.`)
    }
    // Another server may have the plugin's name, or the plugin be connected
    // on another instance: that entry is kept.
    const installedUrl = (await adapter.isServerInstalled()) ? await adapter.getServerUrl() : pluginUrl
    if (installedUrl !== pluginUrl) {
      return refuse(
        isPluginMcpUrl(installedUrl, plugin)
          ? `${adapter.label} already has ${plugin} of another instance (${installedUrl}). Run temps mcp remove ${adapter.id} --plugin ${plugin}, then run this again.`
          : `${adapter.label} already has another server named ${plugin}. Remove or rename it there, then run this again.`,
      )
    }
  }

  const probe =
    pluginUrl !== undefined
      ? { supported: true }
      : await withSpinner('Checking for Temps MCP support...', () => probeMcpEndpoint(mcpBaseUrl))
  if (!probe.supported) {
    failure(`This Temps instance does not expose an MCP endpoint (${probe.reason}).`)
    info('Run `bunx @temps-sdk/cli mcp enable` as an admin to turn it on (or this instance may predate MCP support).')
    return
  }

  const clientSupported = await adapter.isClientSupported()
  if (!clientSupported) {
    warning(`${adapter.label} was not detected on this machine -- continuing anyway.`)
  }

  let groups: string[]
  if (options.groups) {
    groups = options.groups
      .split(',')
      .map((g) => g.trim())
      .filter(Boolean)
    const invalid = groups.filter((g) => !isValidGroupKey(g))
    if (invalid.length > 0) {
      failure(`Unknown tool group(s): ${invalid.join(', ')}. Available: ${TOOL_GROUPS.map((g) => g.key).join(', ')}`)
      process.exitCode = 1
      return
    }
  } else {
    // The virtual CLI discovers operations through --help; no group selection
    // is needed. Keep explicit --groups for older clients and servers.
    groups = []
  }

  let deployFolders: string[]
  try {
    deployFolders = (options.deployFolder ?? []).map(resolveFolder)
  } catch (error) {
    failure(error instanceof Error ? error.message : String(error))
    process.exitCode = 1
    return
  }
  if (deployFolders.length > 0 && groups.length > 0) {
    // The bridge connects with write access and no group filter; installing
    // it would silently drop the groups asked for.
    failure(
      '--groups cannot be combined with --deploy-folder: the local bridge serves every tool group. Run it again without --groups.',
    )
    process.exitCode = 1
    return
  }
  for (const folder of deployFolders) {
    if (!fs.existsSync(folder) || !fs.statSync(folder).isDirectory()) {
      failure(
        `${folder} is not a folder on this computer. Pass the folder that holds your projects to --deploy-folder.`,
      )
      // Nothing was installed: a script must not carry on as if it were.
      process.exitCode = 1
      return
    }
  }
  if (deployFolders.length > 0) {
    // The bridge refuses some addresses (plain HTTP beyond this computer or
    // a tailnet); say so now, before a key exists, rather than in the app.
    try {
      checkBridgeAddress(mcpBaseUrl)
    } catch (error) {
      failure(error instanceof Error ? error.message : String(error))
      process.exitCode = 1
      return
    }
  }

  // Deploying is a change, so a bridge always gets the write tools; the
  // key's role still decides what runs.
  const write =
    (deployFolders.length > 0 ? true : undefined) ??
    options.write ??
    (options.yes
      ? false
      : await promptConfirm({
          message:
            plugin === undefined
              ? 'Enable temps_write? Writes are proposed first and require confirm_action before execution.'
              : `Let the agent change things in ${plugin}? Its tools run at once, without Temps confirming them.`,
          default: false,
        }))

  // Before any key exists: this throws for an app this system cannot have.
  let installTarget: string
  try {
    installTarget = await adapter.describeTarget()
  } catch (error) {
    return refuse(error instanceof Error ? error.message : String(error))
  }

  let apiKey = options.apiKey
  // Whether this command minted the key: only then may it be shown, once.
  let mintedKey = false
  // The key this command minted, deleted again if the app is not configured
  // with it, so a failed or retried install leaves no unused credential.
  let mintedKeyId: number | undefined
  let mintedKeyNameUsed = ''
  // When the minted key stops working: the server's default lifetime.
  let mintedKeyExpiresAt: string | null = null
  if (!apiKey) {
    // -y always mints a key for the app, as the prompt's default does: a
    // reader key without --write, which must not install this login's
    // credential (it may be able to write), and a user key with it. The
    // login never lands in an app's settings file, the key can be revoked
    // for that app alone, and its name (mcp-<app>-...) is how the console
    // tells that the app connected.
    const wantsNewKey = options.yes || plugin !== undefined
      ? true
      : await promptConfirm({
          message: 'Create a new dedicated API key scoped for MCP access? (recommended over reusing an existing key)',
          default: true,
        })

    if (wantsNewKey) {
      const created = await withSpinner('Creating a scoped API key...', async () => {
        const body =
          plugin === undefined
            ? {
                name: mintedKeyName(adapter.id),
                role_type: write ? 'user' : 'reader',
                expires_at: null,
                permissions: null,
              }
            : pluginKeyBody(plugin, adapter.id, write)
        let { data, error } = await createApiKey({ client, body })
        // A key never outlives the login that creates it, nor the server's
        // longest lifetime: when either ends sooner than the date asked for,
        // the key ends then.
        const latest = latestExpiryAllowed(error)
        if (latest !== null) {
          ;({ data, error } = await createApiKey({ client, body: { ...body, expires_at: latest } }))
        }
        if (error) throw new Error(getErrorMessage(error))
        if (!data) throw new Error('No response data from create API key')
        return data
      })
      apiKey = created.api_key
      mintedKey = true
      mintedKeyId = created.id
      mintedKeyNameUsed = created.name
      newline()
      success(`Created API key "${created.name}" (${created.key_prefix}...)`)
      mintedKeyExpiresAt = created.expires_at ?? null
    } else {
      // authenticatedApiKey (from ensureMcpAuth, above) is already bound to
      // target.url -- never requireAuth()'s ambient resolution, which
      // reflects whatever context is globally active and could be a
      // *different* server than the one just chosen, which would otherwise
      // embed the wrong credentials into this client's config.
      apiKey = target.apiKey ?? authenticatedApiKey
    }
  }

  const url = pluginUrl ?? buildMcpUrl(mcpBaseUrl, groups, write)
  const bridge =
    deployFolders.length > 0 ? { folders: deployFolders, packageSpec: bridgePackageSpec(cliVersion) } : undefined

  const key = apiKey
  const install = async () => {
    newline()
    header(`Configure ${adapter.label}`)
    keyValue('Target', installTarget)
    keyValue('URL', url)
    if (bridge) {
      keyValue('Runs locally', `npx ${bridge.packageSpec} mcp bridge`)
      keyValue('Deploys from', bridge.folders.join(', '))
    }
    keyValue(
      'Primary tools',
      plugin !== undefined
        ? `${plugin}'s own (${write ? 'read and write' : 'read-only'})`
        : bridge
          ? 'temps, temps_write, confirm_action, temps_deploy_folder'
          : write
            ? 'temps, temps_write, confirm_action'
            : 'temps (read-only)',
    )
    if (options.groups) keyValue('Legacy groups', groups.join(', '))
    if (plugin === undefined) info('Start with temps --help. Available operations follow the API key permissions.')
    newline()

    if (!options.yes) {
      const proceed = await promptConfirm({
        message: 'Apply this configuration?',
        default: true,
      })
      if (!proceed) {
        if (mintedKeyId !== undefined) await deleteMintedKey(mintedKeyId)
        cancelled('Cancelled -- no changes made.')
        return undefined
      }
    }

    // The key the entry sends now, and its record when `mcp add` minted it
    // for this very install: read before the entry is replaced.
    const scope = installScope(adapter.id, installTarget)
    // The keys recorded already: any recorded from now on is another install
    // running at the same time.
    // `null` when the ledger cannot be listed: then no key recorded by
    // another install is deleted, as none can be told from an older one.
    const earlier = await recordedDigests(scope).catch(() => null)
    const before = await adapter.installedApiKey().catch(() => undefined)
    const recorded = await mintedKeyFor(scope, before)

    return { scope, earlier, before, recorded, result: await adapter.addServer({ url, apiKey: key, bridge }) }
  }
  const installed = await install().catch(async (error: unknown) => {
    // Nothing is known to send the key, and nothing would find it later.
    if (mintedKeyId !== undefined) await deleteMintedKey(mintedKeyId)
    throw error
  })
  if (!installed) return
  const { scope, earlier, before, recorded } = installed
  let result = installed.result
  if (result.success && result.alreadyInstalled) {
    // The app kept its entry, and with it the key that entry sends.
    result = await replaceRejectedKey(adapter, plugin, { url, apiKey: key, bridge }, before, mintedKey).catch(
      async (error: unknown) => {
        if (mintedKeyId !== undefined) await deleteMintedKey(mintedKeyId)
        throw error
      },
    )
  }
  if (!result.success) {
    warning(`Failed to configure ${adapter.label}: ${result.reason}`)
    if (mintedKeyId !== undefined) await deleteMintedKey(mintedKeyId)
    // The app was not configured as asked: a script must not carry on as
    // if it were.
    process.exitCode = 1
    return
  }

  if (result.alreadyInstalled) {
    info(`${adapter.label} is already configured with this exact setup.`)
    // The existing entry kept its own key, so the one minted above is unused
    // and goes: it is never shown below as the one to use.
    if (mintedKeyId !== undefined) await deleteMintedKey(mintedKeyId)
    mintedKey = false
  } else {
    success(`${adapter.label} configured.`)
    const origin = originOf(mcpBaseUrl)
    // The login this command works with, for keys on this same instance.
    const current: Login = { url: target.url, apiKey: target.apiKey ?? authenticatedApiKey, origin }
    const sent = apiKey ? keyDigest(apiKey) : undefined
    const minted =
      mintedKeyId !== undefined && origin && sent
        ? { origin, id: mintedKeyId, name: mintedKeyNameUsed, sha256: sent }
        : undefined
    // Recorded before anything else, so a removal finds it whatever happens next.
    if (minted) await rememberMintedKey(scope, minted)
    // Another mcp add for the same settings may have written its entry
    // since this one did: only the key the entry sends now is in use. Read
    // once before the record is settled and once after, so an install that
    // replaces this entry later sees it settled and deletes its key.
    // An entry that cannot be read back (Codex keeps an HTTP entry's key in
    // the user's shell) leaves the record unsettled: no other install takes
    // its key for one replaced.
    let entry = await entrySends(adapter, sent)
    if (minted && entry === 'sent') {
      await rememberMintedKey(scope, { ...minted, settled: true })
      entry = await entrySends(adapter, sent)
    }
    if (minted && entry === 'replaced') {
      warning(
        `Another temps mcp add changed ${adapter.label} at the same time and its setup is the one kept; the API key created here is unused.`,
      )
      await deleteMintedKey(minted.id)
      await forgetRecordedKey(scope, minted.sha256)
      mintedKey = false
    } else if (recorded) {
      // The entry sent a key `mcp add` minted for it. The new entry still
      // sends it (passed again with --api-key) to the same instance: kept
      // and recorded. To another instance: kept, and forgotten here, so
      // removing this entry never deletes it on the first one. Otherwise
      // nothing sends it any more: deleted on its own instance.
      const stillSent = recorded.sha256 === sent
      if (!stillSent && isRecordedKey(recorded, before, recorded.origin)) {
        await retireOnItsInstance(recorded, before, current)
        await forgetRecordedKey(scope, recorded.sha256)
      } else if (stillSent && recorded.origin !== origin) {
        await forgetRecordedKey(scope, recorded.sha256)
      }
    } else if (before && before !== apiKey) {
      // Another profile's, another computer's, one the user supplied or
      // named by hand: never touched.
      info(
        `The API key ${adapter.label} used before was not created for it by mcp add on this computer, so it was kept. Delete it under Settings > API keys if nothing else uses it.`,
      )
    }
    if (entry === 'sent' && earlier) await retireReplaced(adapter, scope, earlier, current)
    // Only now is the minted key recorded and known to be the one the app
    // sends; the server's limit is read last, as nothing depends on it.
    const expiry = mintedKey && mintedKeyExpiresAt
      ? mintedKeyExpiryNotice(
          { clientId: adapter.id, plugin, url: target.url, deployFolders, groups, write },
          mintedKeyExpiresAt,
          target.url ?? getApiUrl(),
          new Date(),
          await serverMaxKeyDays(),
        )
      : null
    if (expiry) info(expiry)
  }
  info(`Restart ${adapter.label} to pick up the change.`)
  if (!bridge && plugin === undefined) {
    // Claude Code refuses a second entry under the same name, so its entry
    // is removed first; the other apps replace theirs.
    const first = adapter.id === 'claude-code' ? `run temps mcp remove ${adapter.id}, then ` : ''
    info(
      `To let ${adapter.label} deploy project folders from this computer, ${first}run this again with --deploy-folder <folder that holds your projects>.`,
    )
  }

  // Codex resolves its bearer token from its OWN process environment at
  // connect time -- config.toml only stores the env var's name, never the
  // value (see codex.ts's TOKEN_ENV_VAR doc comment). Without this export,
  // `codex mcp add` reports success but real codex sessions will silently
  // fail to authenticate.
  if (adapter.id === 'codex' && !bridge) {
    newline()
    warning(
      `Codex reads its bearer token from the ${CODEX_TOKEN_ENV_VAR} environment variable at connect time -- export it in your shell profile, or every codex session will fail to authenticate to Temps:`,
    )
    info(codexTokenExportLine(apiKey, mintedKey))
    // The key an earlier install exported is in the user's shell, not in
    // Codex's config, so it is never deleted here: sessions still running
    // with it keep working until the user replaces it.
    if (mintedKey) {
      info(
        'A key an earlier install of Codex exported stays valid: once your shell exports this one, delete the old one under Settings > API keys.',
      )
    }
  }
}

/**
 * The key an app's entry sends. Codex keeps an HTTP entry's key in the
 * user's shell, so it is the one this shell exports, if any.
 */
function sentKey(adapter: McpClientAdapter, installed: string | undefined, entry: McpServerEntry): string | undefined {
  if (installed !== undefined || adapter.id !== 'codex' || entry.bridge) return installed
  return process.env[CODEX_TOKEN_ENV_VAR]?.trim().replace(/^Bearer\s+/i, '') || undefined
}

/**
 * The app already has the entry asked for, with the key it was given then.
 * A key the instance no longer accepts (deleted, expired, or from before it
 * was set up again) leaves the app connected to nothing, so the entry is
 * replaced with one that sends the key asked for now. A key that works, or
 * that cannot be checked, is left alone; the latter is said.
 */
/** The install a hint names: the app, the plugin whose own entry it is, and the instance. */
export interface McpInstall {
  clientId: string
  plugin?: string
  /** The instance chosen with --url or the picker; none means the default one. */
  url?: string
  /** The folders a local bridge deploys from (--deploy-folder), already resolved. */
  deployFolders?: string[]
  /** The legacy --groups filter. */
  groups?: string[]
  /** Whether the install has the write tools. A bridge always does. */
  write?: boolean
}

/**
 * The `mcp remove` line for this install's own entry. A plugin's entry is
 * removed only with --plugin: without it the app's Temps entry goes instead.
 */
export function mcpRemoveLine({ clientId, plugin }: McpInstall): string {
  return `temps mcp remove ${clientId}${plugin === undefined ? '' : ` --plugin ${plugin}`}`
}

/**
 * The `mcp add` line that makes this install again: the same plugin, the
 * same instance (without --url it would configure the default one), the same
 * bridge folders (without them it would connect over HTTP), and the same
 * write access and groups.
 */
export function mcpAddLine({ clientId, plugin, url, deployFolders = [], groups = [], write }: McpInstall): string {
  const args = [`temps mcp add ${clientId}`]
  if (plugin !== undefined) args.push(`--plugin ${shellQuote(plugin)}`)
  if (url) args.push(`--url ${shellQuote(url)}`)
  for (const folder of deployFolders) args.push(`--deploy-folder ${shellQuote(folder)}`)
  // --deploy-folder implies --write, so it is named only without a bridge.
  if (write && deployFolders.length === 0) args.push('--write')
  if (groups.length > 0) args.push(`--groups ${shellQuote(groups.join(','))}`)
  return args.join(' ')
}

/** The server's lifetime for a key created without an expiry. */
const DEFAULT_KEY_DAYS = 90
const DAY_MS = 24 * 60 * 60 * 1000

/**
 * What to say about a minted key's expiry once the app is configured with
 * it: when it stops working, and how to renew it before then. Running
 * `mcp add` again keeps a key the server still accepts, so renewing is a
 * remove and an add of this same install. A key that got less than the
 * default life was cut short by the server's longest lifetime
 * (`serverMaxDays`) when it lives that long, and else by the login that
 * created it, which it never outlives. Both renew after a new login: under
 * a server limit the login is held to it too, so it may end with the key,
 * and a key made with it then would end on the same day. That line names the
 * instance: `temps login` alone does nothing while a login is saved.
 */
export function mintedKeyExpiryNotice(
  install: McpInstall,
  expiresAt: string | null,
  instanceUrl: string,
  now: Date = new Date(),
  serverMaxDays: number | null = null,
): string | null {
  if (!expiresAt) return null
  const day = new Date(expiresAt)
  if (Number.isNaN(day.getTime())) return null
  const life = day.getTime() - now.getTime()
  // A limit of the default life or less holds the login too: even a key that
  // got the whole default life ends no later than the login that made it.
  const limited = serverMaxDays !== null && serverMaxDays <= DEFAULT_KEY_DAYS
  const cutShort = limited || life < (DEFAULT_KEY_DAYS - 1) * DAY_MS
  // An hour covers the request and a clock that differs from the server's.
  const byServer = limited && life >= serverMaxDays * DAY_MS - 60 * 60 * 1000
  const login = cutShort ? `temps login ${shellQuote(instanceUrl)}, then ` : ''
  const why = byServer
    ? `, the longest this server allows (${serverMaxDays} ${serverMaxDays === 1 ? 'day' : 'days'})`
    : cutShort
      ? ', with this login'
      : ''
  return `Its API key expires on ${day.toLocaleDateString()}${why}. To renew it, run ${login}${mcpRemoveLine(install)}, then ${mcpAddLine(install)}`
}

/** The server's longest key lifetime; `null` without one, or when it cannot be read in a few seconds. */
async function serverMaxKeyDays(): Promise<number | null> {
  try {
    const { data } = await getCredentialLimits({ client, signal: AbortSignal.timeout(5_000) })
    return data?.max_lifetime_days ?? null
  } catch {
    return null
  }
}

async function replaceRejectedKey(
  adapter: McpClientAdapter,
  plugin: string | undefined,
  entry: McpServerEntry,
  installed: string | undefined,
  minted: boolean,
): Promise<InstallResult> {
  const kept: InstallResult = { success: true, alreadyInstalled: true }
  const again = `run ${mcpRemoveLine({ clientId: adapter.id, plugin })}, then this again`
  const sends = sentKey(adapter, installed, entry)
  if (sends === undefined) {
    warning(
      adapter.id === 'codex' && !entry.bridge
        ? `Whether Temps accepts the API key Codex sends was not checked: ${CODEX_TOKEN_ENV_VAR} is not set in this shell.`
        : `Whether Temps accepts the API key ${adapter.label} sends was not checked: it could not be read. If ${adapter.label} cannot connect, ${again}.`,
    )
    return kept
  }
  const check = await checkMcpKey(entry.url, sends)
  if (check.state === 'accepted') return kept
  if (check.state === 'unknown') {
    warning(
      `Whether Temps accepts the API key ${adapter.label} sends was not checked: ${check.reason}. If ${adapter.label} cannot connect, ${again}.`,
    )
    return kept
  }
  // A key just made here is good; one the user supplied may be the same one,
  // or another the instance does not accept either.
  if (sends === entry.apiKey || (!minted && (await checkMcpKey(entry.url, entry.apiKey)).state !== 'accepted')) {
    return {
      success: false,
      reason: `it is set up with an API key Temps no longer accepts, and the one given was not accepted either. Run this again without --api-key and let it make a new one.`,
    }
  }
  // Another mcp add may have replaced the entry meanwhile: its key stays.
  const now = sentKey(adapter, await adapter.installedApiKey().catch(() => undefined), entry)
  if (now !== sends) {
    return { success: false, reason: 'its configuration changed while it was being checked. Run this again.' }
  }
  warning(`Temps no longer accepts the API key ${adapter.label} was set up with, so its entry is replaced.`)
  const removed = await adapter.removeServer()
  if (!removed.success) return removed
  const added = await adapter.addServer(entry)
  if (!added.success) {
    return {
      success: false,
      reason: `${added.reason} Its old entry, whose API key Temps no longer accepts, was removed; run this again.`,
    }
  }
  return added
}

/**
 * The shell line that exports Codex's bearer token. A key this command just
 * minted is shown, exactly once, because there is no other way to get it; a
 * key the user supplied (e.g. with --api-key-file) or one reused from a saved
 * context is never printed, so it cannot end up in captured output or CI logs.
 */
export function codexTokenExportLine(apiKey: string, minted: boolean): string {
  return minted
    ? `  export ${CODEX_TOKEN_ENV_VAR}='Bearer ${apiKey}'`
    : `  export ${CODEX_TOKEN_ENV_VAR}='Bearer <your Temps API key>'`
}

/**
 * The name of a key `mcp add` creates: the app and the day, plus a random
 * suffix, because names are unique per user and a second install on the same
 * day (a retry after a failure, or after `mcp remove`) must not be refused.
 */
export function mintedKeyName(clientId: string, now: Date = new Date()): string {
  return `mcp-${clientId}-${now.toISOString().slice(0, 10)}-${randomBytes(3).toString('hex')}`
}

/** Record a key `mcp add` minted for an install; says so if it cannot. */
async function rememberMintedKey(scope: string, key: MintedKey): Promise<void> {
  try {
    await recordMintedKey(scope, key)
  } catch (error) {
    warning(
      `Could not record the API key this install uses: ${error instanceof Error ? error.message : String(error)}. A later mcp add or mcp remove will not delete it; delete it under Settings > API keys once it is unused.`,
    )
  }
}

/** Forget a recorded key; a record left behind only names a key that is gone. */
async function forgetRecordedKey(scope: string, sha256: string): Promise<void> {
  await forgetMintedKey(scope, sha256).catch(() => undefined)
}

/** The login `mcp add` works with: `setupClient`'s arguments, and its instance's origin. */
interface Login {
  url?: string
  apiKey: string
  origin: string | null
}

/**
 * Delete `recorded` on the instance it belongs to: with `current` when that
 * is the instance, or else the login saved there, then point the API client
 * back at `current`. Without a login for it, the user is told which key to
 * delete.
 */

async function retireOnItsInstance(
  recorded: MintedKey,
  installed: string | undefined,
  current: Login | null,
): Promise<void> {
  // A key on the instance this command already works with is deleted with
  // its login, saved or not (TEMPS_API_KEY in CI).
  if (current?.origin && current.origin === recorded.origin) {
    await retireRecordedKey(recorded, installed)
    return
  }
  const context = await findContextByUrl(recorded.origin)
  if (!context) {
    warning(
      `The API key ${recorded.name} on ${recorded.origin} is unused now. Delete it under Settings > API keys (no login for that instance is saved here).`,
    )
    return
  }
  await setupClient(context.url, context.apiKey)
  try {
    await retireRecordedKey(recorded, installed)
  } finally {
    if (current) await setupClient(current.url, current.apiKey)
  }
}

/**
 * What the entry sends now: the key with digest `sent`, another one (an
 * install that replaced it), or nothing that can be read.
 */
async function entrySends(
  adapter: { installedApiKey(): Promise<string | undefined> },
  sent: string | undefined,
): Promise<'sent' | 'replaced' | 'unknown'> {
  const now = await adapter.installedApiKey().catch(() => undefined)
  if (sent === undefined || now === undefined) return 'unknown'
  return keyDigest(now) === sent ? 'sent' : 'replaced'
}

/**
 * Delete the keys of installs into the same settings that ran at the same
 * time as this one and whose entries this one replaced: recorded since this
 * command started (`earlier` are the ones it found), and settled, so their
 * install had written its entry and will not write it again. The entry is
 * read again before each, so a key it sends is never taken for unused; one
 * that cannot be read stops this. An install still writing its entry has
 * not settled its record yet, and finds out itself that it lost.
 */
async function retireReplaced(
  adapter: { installedApiKey(): Promise<string | undefined> },
  scope: string,
  earlier: Set<string>,
  current: Login,
): Promise<void> {
  for (const other of await mintedKeysFor(scope).catch(() => [])) {
    if (earlier.has(other.sha256) || !other.settled) continue
    const sending = await adapter.installedApiKey().catch(() => undefined)
    if (sending === undefined) return
    if (keyDigest(sending) === other.sha256) continue
    await retireOnItsInstance(other, undefined, current)
    await forgetRecordedKey(scope, other.sha256)
  }
}

/**
 * Delete the key `mcp add` recorded for an install whose entry sent it
 * (`installed`) and no longer does. It is first read back by its ID: a key
 * with another name, or whose prefix `installed` does not start with, is
 * another one (an instance set up again under the same address) and is kept.
 * Best effort: when it cannot be deleted, the user is told which to delete.
 */
export async function retireRecordedKey(recorded: MintedKey, installed: string | undefined): Promise<void> {
  try {
    const { data, error, response } = await getApiKey({
      client,
      path: { id: recorded.id },
    })
    // Already deleted, by hand or by another install: nothing left to do.
    if (response?.status === 404) return
    if (error) throw new Error(getErrorMessage(error))
    // Without the key itself (one only recorded), its name, unique to it,
    // is what tells it is still the same key.
    const prefixDiffers = installed !== undefined && (!data?.key_prefix || !installed.startsWith(data.key_prefix))
    if (!data || data.name !== recorded.name || prefixDiffers) {
      failure(
        `The API key with ID ${recorded.id} is not the ${recorded.name} this computer recorded, so it was kept. Delete ${recorded.name} under Settings > API keys if it still exists.`,
      )
      return
    }
    const deleted = await deleteApiKey({ client, path: { id: recorded.id } })
    if (deleted.error) throw new Error(getErrorMessage(deleted.error))
    info(`Deleted the API key ${recorded.name}, which nothing uses any more.`)
  } catch (error) {
    warning(
      `The API key ${recorded.name} (ID ${recorded.id}) was not deleted: ${error instanceof Error ? error.message : String(error)}. Delete it under Settings > API keys.`,
    )
  }
}

/** Delete a key this command created for an install that did not happen; says so if it cannot. */
async function deleteMintedKey(id: number): Promise<void> {
  try {
    const { error } = await deleteApiKey({ client, path: { id } })
    if (error) throw new Error(getErrorMessage(error))
    info('Deleted the API key created for this install.')
  } catch (error) {
    warning(
      `The API key created for this install (ID ${id}) was not deleted: ${error instanceof Error ? error.message : String(error)}. Delete it under Settings > API keys.`,
    )
  }
}

async function removeAction(clientArg: string | undefined, options: { plugin?: string } = {}): Promise<void> {
  const { plugin } = options
  if (plugin !== undefined) {
    const problem = pluginNameProblem(plugin)
    if (problem) return refuse(problem)
  }
  const clientId =
    clientArg ||
    (await promptSelect({
      message: 'Which AI client do you want to remove the Temps MCP server from?',
      choices: CLIENT_ADAPTERS.map((c) => ({ name: c.label, value: c.id })),
    }))

  const adapter = plugin === undefined ? getClientAdapter(clientId) : pluginAdapter(clientId, plugin)
  if (!adapter) {
    if (plugin === undefined) failure(`Unknown client "${clientId}". Available: ${listClientIds().join(', ')}`)
    return
  }
  const what = plugin === undefined ? 'Temps MCP server' : `MCP server of ${plugin}`
  // Another server may have the plugin's name: it is the user's, and kept.
  if (
    plugin !== undefined &&
    (await adapter.isServerInstalled()) &&
    !isPluginMcpUrl(await adapter.getServerUrl(), plugin)
  ) {
    return refuse(`The server named ${plugin} in ${adapter.label} is not a Temps plugin, so it was kept.`)
  }

  // Read before the entry goes: the key it sends, and the one `mcp add`
  // minted for this install.
  const scope = installScope(adapter.id, await adapter.describeTarget())
  const before = await adapter.installedApiKey().catch(() => undefined)
  const recorded = await mintedKeyFor(scope, before)

  const result = await adapter.removeServer()
  if (!result.success) {
    failure(`Failed to remove from ${adapter.label}: ${result.reason}`)
    process.exitCode = 1
    return
  }

  if (result.alreadyInstalled) {
    info(`${adapter.label} had no ${what} configured.`)
    return
  }
  success(`Removed the ${what} from ${adapter.label}.`)
  if (recorded && isRecordedKey(recorded, before, recorded.origin)) {
    // The key was minted for this entry alone and nothing sends it now: it
    // is deleted with the login saved for its instance.
    await retireOnItsInstance(recorded, before, null)
    await forgetRecordedKey(scope, recorded.sha256)
  } else if (before) {
    info(
      `The API key ${adapter.label} used was not created for it by mcp add on this computer, so it was kept. Delete it under Settings > API keys if nothing else uses it.`,
    )
  }
}

interface StatusRow {
  label: string
  detected: string
  installed: string
  access: string
}

/** Shows connection access without presenting legacy groups as permissions. */
export function formatMcpAccess(url: string | null): string {
  if (!url) return '-'
  const parsed = parseMcpUrl(url)
  if (!parsed) return '-'
  const access = parsed.write ? 'Read/write (confirmation)' : 'Read-only'
  const legacyGroups = new URL(url).searchParams.get('groups')
  return legacyGroups ? `${access}; legacy groups: ${parsed.groups.join(', ')}` : access
}

async function statusAction(options: { url?: string }): Promise<void> {
  const mcpBaseUrl = resolveWebUrl(options.url)
  const probe = await withSpinner('Checking this instance...', () => probeMcpEndpoint(mcpBaseUrl))

  header('Temps MCP status')
  newline()
  keyValue(
    'This instance',
    probe.supported ? `${icons.success} enabled (${mcpBaseUrl})` : `${icons.bullet} disabled (${mcpBaseUrl})`,
  )
  if (!probe.supported) {
    info('Run `bunx @temps-sdk/cli mcp enable` as an admin to turn it on.')
  }
  newline()

  const rows: StatusRow[] = await Promise.all(
    CLIENT_ADAPTERS.map(async (adapter) => {
      const [detected, installed] = await Promise.all([adapter.isClientSupported(), adapter.isServerInstalled()])
      const url = installed ? await adapter.getServerUrl() : null
      return {
        label: adapter.label,
        detected: detected ? `${icons.success} detected` : `${icons.bullet} not detected`,
        installed: installed ? `${icons.success} configured` : `${icons.bullet} not configured`,
        access: formatMcpAccess(url),
      }
    }),
  )

  const columns: TableColumn<StatusRow>[] = [
    { header: 'Client', key: 'label' },
    { header: 'On this machine', key: 'detected' },
    { header: 'Temps MCP server', key: 'installed' },
    { header: 'Access', key: 'access' },
  ]

  printTable(rows, columns)
}
