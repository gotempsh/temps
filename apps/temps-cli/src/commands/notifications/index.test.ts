// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { test, expect, describe } from 'bun:test'
import {
  parseEnabledFlag,
  hasSlackConfigChanges,
  hasEmailConfigChanges,
  hasWebhookConfigChanges,
  buildSlackConfigUpdate,
  buildEmailConfigUpdate,
  buildWebhookConfigUpdate,
  collectHeaderFlag,
  parseHeaderFlags,
  withHeaderHint,
  parseProviderIds,
  parseRouteProjects,
  parseRouteSources,
  routeProjectsText,
  ROUTE_FILTER_PROBE_SOURCE,
  hasTelegramConfigChanges,
  parseTopicId,
  buildTelegramConfigUpdate,
  telegramChatChanges,
  KEEP_STORED_SECRET,
  addTelegramProvider,
  updateTelegramProviderAction,
} from './index.js'
import { registerNotificationsCommands } from './index.js'
import { runWithApi } from '../../lib/mock-api.js'

describe('parseEnabledFlag', () => {
  test('leaves the flag untouched when not provided', () => {
    expect(parseEnabledFlag(undefined)).toBeUndefined()
  })

  test('parses the literal strings "true" and "false"', () => {
    expect(parseEnabledFlag('true')).toBe(true)
    expect(parseEnabledFlag('false')).toBe(false)
  })

  test('flags anything else as invalid instead of silently coercing it', () => {
    expect(parseEnabledFlag('yes')).toBe('invalid')
    expect(parseEnabledFlag('1')).toBe('invalid')
  })
})

describe('hasSlackConfigChanges / hasEmailConfigChanges / hasWebhookConfigChanges', () => {
  test('slack: true only when webhook-url or channel is present', () => {
    expect(hasSlackConfigChanges({})).toBe(false)
    expect(hasSlackConfigChanges({ webhookUrl: 'https://hooks.slack.com/x' })).toBe(true)
    expect(hasSlackConfigChanges({ channel: '#alerts' })).toBe(true)
  })

  test('email: true when any SMTP field is present', () => {
    expect(hasEmailConfigChanges({})).toBe(false)
    expect(hasEmailConfigChanges({ smtpHost: 'smtp.example.com' })).toBe(true)
    expect(hasEmailConfigChanges({ toAddresses: 'a@example.com' })).toBe(true)
  })

  test('webhook: true only when url or method is present', () => {
    expect(hasWebhookConfigChanges({})).toBe(false)
    expect(hasWebhookConfigChanges({ url: 'https://example.com/hook' })).toBe(true)
    expect(hasWebhookConfigChanges({ method: 'PUT' })).toBe(true)
    expect(hasWebhookConfigChanges({ header: ['X-Foo: bar'] })).toBe(true)
  })

  test('name/enabled-only updates are correctly detected as "no type-specific config"', () => {
    // This is what routes `notifications update --id 1 --enabled false` to
    // the generic update instead of a type-specific one that would otherwise
    // require (and default) fields the caller never asked to change.
    expect(hasSlackConfigChanges({})).toBe(false)
    expect(hasEmailConfigChanges({})).toBe(false)
    expect(hasWebhookConfigChanges({})).toBe(false)
  })
})

describe('buildSlackConfigUpdate', () => {
  test('uses supplied values when present', () => {
    expect(buildSlackConfigUpdate(
      { webhookUrl: 'https://hooks.slack.com/new', channel: '#new-channel' },
      { webhook_url: 'https://hooks.slack.com/old', channel: '#old-channel' },
    )).toEqual({ webhook_url: 'https://hooks.slack.com/new', channel: '#new-channel' })
  })

  test('falls back to the current config for fields not supplied', () => {
    // A partial update (only --name or --enabled) must not wipe out the
    // webhook URL that was already configured.
    expect(buildSlackConfigUpdate(
      {},
      { webhook_url: 'https://hooks.slack.com/old', channel: '#old-channel' },
    )).toEqual({ webhook_url: 'https://hooks.slack.com/old', channel: '#old-channel' })
  })

  test('clearing the channel with an empty string sets it to null rather than keeping the old value', () => {
    expect(buildSlackConfigUpdate(
      { channel: '' },
      { webhook_url: 'https://hooks.slack.com/old', channel: '#old-channel' },
    )).toEqual({ webhook_url: 'https://hooks.slack.com/old', channel: null })
  })

  test('defaults to empty/null when there is no current config at all', () => {
    expect(buildSlackConfigUpdate({}, null)).toEqual({ webhook_url: '', channel: null })
  })
})

describe('buildEmailConfigUpdate', () => {
  const current = {
    smtp_host: 'smtp.old.com',
    smtp_port: 25,
    username: 'old-user',
    password: 'old-pass',
    from_address: 'old@example.com',
    from_name: 'Old Name',
    to_addresses: ['a@example.com'],
  }

  test('merges supplied fields over the current config', () => {
    expect(buildEmailConfigUpdate({ smtpHost: 'smtp.new.com', toAddresses: 'b@example.com, c@example.com' }, current)).toEqual({
      smtp_host: 'smtp.new.com',
      smtp_port: 25,
      username: 'old-user',
      password: 'old-pass',
      from_address: 'old@example.com',
      from_name: 'Old Name',
      to_addresses: ['b@example.com', 'c@example.com'],
    })
  })

  test('parses smtp-port from a string and preserves the current port when omitted', () => {
    expect(buildEmailConfigUpdate({ smtpPort: '2525' }, current).smtp_port).toBe(2525)
    expect(buildEmailConfigUpdate({}, current).smtp_port).toBe(25)
  })

  test('defaults smtp-port to 587 when there is no current config', () => {
    expect(buildEmailConfigUpdate({}, null).smtp_port).toBe(587)
  })

  test('clearing from-name with an empty string sets it to null', () => {
    expect(buildEmailConfigUpdate({ fromName: '' }, current).from_name).toBeNull()
  })
})

describe('buildWebhookConfigUpdate', () => {
  test('merges supplied fields over the current config', () => {
    expect(buildWebhookConfigUpdate(
      { method: 'PUT' },
      { url: 'https://example.com/hook', method: 'POST', headers: { 'X-Foo': 'bar' }, timeout_secs: 15 },
    )).toEqual({
      url: 'https://example.com/hook',
      method: 'PUT',
      headers: { 'X-Foo': 'bar' },
      timeout_secs: 15,
    })
  })

  test('defaults method to POST and timeout to 30s when there is no current config', () => {
    expect(buildWebhookConfigUpdate({ url: 'https://example.com/hook' }, null)).toEqual({
      url: 'https://example.com/hook',
      method: 'POST',
      headers: {},
      timeout_secs: 30,
    })
  })

  test('supplied headers replace the stored ones', () => {
    expect(buildWebhookConfigUpdate(
      { url: 'https://other.example.net/hook', headers: { Authorization: 'Bearer new' } },
      { url: 'https://example.com/hook', method: 'POST', headers: { Authorization: '***' }, timeout_secs: 30 },
    ).headers).toEqual({ Authorization: 'Bearer new' })
  })

  test('without supplied headers the stored (hidden) ones are sent back unchanged', () => {
    expect(buildWebhookConfigUpdate(
      { method: 'PUT' },
      { url: 'https://example.com/hook', method: 'POST', headers: { Authorization: '***' }, timeout_secs: 30 },
    ).headers).toEqual({ Authorization: '***' })
  })
})

describe('collectHeaderFlag / parseHeaderFlags', () => {
  test('commander collector accumulates repeated flags', () => {
    expect(collectHeaderFlag('A: 1', collectHeaderFlag('B: 2'))).toEqual(['B: 2', 'A: 1'])
  })

  test('no flag leaves headers untouched', () => {
    expect(parseHeaderFlags(undefined)).toEqual({ headers: undefined })
  })

  test('trims spaces and tabs around the name and value', () => {
    expect(parseHeaderFlags(['  X-Foo \t:  \tbar baz \t '])).toEqual({ headers: { 'X-Foo': 'bar baz' } })
  })

  test('parses "Name: value", keeping colons inside the value', () => {
    expect(parseHeaderFlags(['Authorization: Bearer abc', 'X-Url:https://x.example/a:b'])).toEqual({
      headers: { Authorization: 'Bearer abc', 'X-Url': 'https://x.example/a:b' },
    })
  })

  test('rejects a flag without a colon, a bad name, an empty value or a duplicate name', () => {
    expect(parseHeaderFlags(['Authorization'])).toHaveProperty('error')
    expect(parseHeaderFlags(['Bad Name: x'])).toHaveProperty('error')
    expect(parseHeaderFlags(['X-Foo:   '])).toHaveProperty('error')
    expect(parseHeaderFlags(['X-Foo: 1', 'x-foo: 2'])).toHaveProperty('error')
  })

  test('rejects control characters in a value, but allows tabs, spaces and non-ASCII text', () => {
    expect(parseHeaderFlags(['X-Foo: a\nb'])).toHaveProperty('error')
    expect(parseHeaderFlags(['X-Foo: a\u0000b'])).toHaveProperty('error')
    expect(parseHeaderFlags(['X-Foo: a\u007fb'])).toHaveProperty('error')
    // A CR/LF at the edge is rejected, not silently trimmed away.
    expect(parseHeaderFlags(['X-Foo: value\n'])).toHaveProperty('error')
    expect(parseHeaderFlags(['X-Foo: \rvalue'])).toHaveProperty('error')
    expect(parseHeaderFlags(['\nX-Foo: value'])).toHaveProperty('error')
    expect(parseHeaderFlags(['X-Foo: a\tb c'])).toEqual({ headers: { 'X-Foo': 'a\tb c' } })
    expect(parseHeaderFlags(['X-Foo: caf\u00e9'])).toEqual({ headers: { 'X-Foo': 'caf\u00e9' } })
  })

  test('errors never repeat the raw flag, which may contain a credential', () => {
    for (const bad of [
      'Bad Name: secret-token',
      'Authorization Bearer secret-token',
      'secret-token:',
      'secret-token: ***',
      'secret-token: a\nb',
    ]) {
      const result = parseHeaderFlags([bad])
      expect(result).toHaveProperty('error')
      expect(JSON.stringify(result)).not.toContain('secret-token')
    }
    const duplicate = parseHeaderFlags(['secret-token: 1', 'Secret-Token: 2'])
    expect(duplicate).toHaveProperty('error')
    expect(JSON.stringify(duplicate)).not.toContain('ecret-')
  })

  test('keeps a header named __proto__ as an own property', () => {
    const result = parseHeaderFlags(['__proto__: x'])
    expect('headers' in result && Object.keys(result.headers ?? {})).toEqual(['__proto__'])
    expect('headers' in result && JSON.stringify(result.headers)).toBe('{"__proto__":"x"}')
  })

  test('rejects the hidden placeholder as a real value', () => {
    expect(parseHeaderFlags(['Authorization: ***'])).toHaveProperty('error')
  })
})

describe('withHeaderHint', () => {
  const refusal = "'url' was changed, so the masked value at 'headers.Authorization' must be entered again instead of '***'"

  test('points at --header when the server refuses to restore hidden headers', () => {
    expect(withHeaderHint(refusal, {})).toBe(`${refusal}. Pass each header again with --header "Name: value".`)
  })

  test('leaves other errors, and updates that already pass --header, alone', () => {
    expect(withHeaderHint('Provider not found', {})).toBe('Provider not found')
    expect(withHeaderHint(refusal, { header: ['A: b'] })).toBe(refusal)
  })
})

describe('parseProviderIds', () => {
  test('parses a comma-separated list of IDs', () => {
    expect(parseProviderIds('1,2,3')).toEqual([1, 2, 3])
  })

  test('trims whitespace around each ID', () => {
    expect(parseProviderIds(' 1 , 2 ,3')).toEqual([1, 2, 3])
  })

  test('ignores empty segments from trailing/duplicate commas', () => {
    expect(parseProviderIds('1,,2,')).toEqual([1, 2])
  })

  test('a single ID parses to a one-element array', () => {
    expect(parseProviderIds('42')).toEqual([42])
  })
})

describe('route filter flags', () => {
  test('parses whole projects and project:environment pairs', () => {
    expect(parseRouteProjects('3, 4:12,')).toEqual([
      { project_id: 3 },
      { project_id: 4, environment_id: 12 },
    ])
  })

  test('an empty value clears the project filter', () => {
    expect(parseRouteProjects('')).toEqual([])
  })

  test('refuses entries that are not project or project:environment IDs', () => {
    for (const value of ['shop', '3:x', '3:4:5', '0', '-1:2']) {
      expect(() => parseRouteProjects(value)).toThrow('Invalid --projects entry')
    }
  })

  test('parses sources and drops empty segments', () => {
    expect(parseRouteSources(' uptime,,error_tracking ')).toEqual(['uptime', 'error_tracking'])
    expect(parseRouteSources('')).toEqual([])
  })
})

describe('telegram helpers', () => {
  test('hasTelegramConfigChanges: true only when a telegram flag is present', () => {
    expect(hasTelegramConfigChanges({})).toBe(false)
    expect(hasTelegramConfigChanges({ botToken: '123:abc' })).toBe(true)
    expect(hasTelegramConfigChanges({ chatId: '-1001' })).toBe(true)
    // An empty --topic-id is a deliberate "clear the topic", not an absent flag.
    expect(hasTelegramConfigChanges({ topicId: '' })).toBe(true)
  })

  test('parseTopicId: integers parse, empty clears, anything else is invalid', () => {
    expect(parseTopicId(undefined)).toBeUndefined()
    expect(parseTopicId('42')).toBe(42)
    expect(parseTopicId(' 7 ')).toBe(7)
    expect(parseTopicId('')).toBeNull()
    expect(parseTopicId('0')).toBe('invalid')
    expect(parseTopicId('-3')).toBe('invalid')
    expect(parseTopicId('4.5')).toBe('invalid')
    expect(parseTopicId('general')).toBe('invalid')
    expect(parseTopicId('99999999999999999999')).toBe('invalid')
  })

  test('buildTelegramConfigUpdate keeps the stored token when --bot-token is omitted', () => {
    const current = { bot_token: '***', chat_id: '-1001234567890', message_thread_id: 12 }
    expect(buildTelegramConfigUpdate({ chatId: '-1001234567890' }, undefined, current)).toEqual({
      bot_token: KEEP_STORED_SECRET,
      chat_id: '-1001234567890',
      message_thread_id: 12,
    })
  })

  test('buildTelegramConfigUpdate clears the topic when --chat-id moves to another chat', () => {
    const current = { bot_token: '***', chat_id: -1001234567890, message_thread_id: 12 }
    expect(buildTelegramConfigUpdate({ chatId: '@alerts' }, undefined, current).message_thread_id).toBeNull()
    // An explicit topic for the new chat is used as given.
    expect(buildTelegramConfigUpdate({ chatId: '@alerts' }, 7, current).message_thread_id).toBe(7)
    // Token-only and topic-only updates keep the stored chat's topic.
    expect(buildTelegramConfigUpdate({ botToken: '123:new' }, undefined, current).message_thread_id).toBe(12)
    expect(buildTelegramConfigUpdate({}, 9, current).message_thread_id).toBe(9)
    // The same chat, numeric in storage and a string on the command line.
    expect(buildTelegramConfigUpdate({ chatId: ' -1001234567890 ' }, undefined, current).message_thread_id).toBe(12)
  })

  test('telegramChatChanges only reports a different chat', () => {
    const current = { bot_token: '***', chat_id: '-1001' }
    expect(telegramChatChanges(undefined, current)).toBe(false)
    expect(telegramChatChanges('-1001', current)).toBe(false)
    expect(telegramChatChanges('-1002', current)).toBe(true)
    expect(telegramChatChanges('-1002', null)).toBe(true)
  })

  test('buildTelegramConfigUpdate never echoes back a revealed token from the current config', () => {
    const current = { bot_token: '123:revealed-secret', chat_id: '-1001' }
    expect(buildTelegramConfigUpdate({}, undefined, current).bot_token).toBe(KEEP_STORED_SECRET)
  })

  test('buildTelegramConfigUpdate applies a new token, clears the topic, and stringifies a numeric chat id', () => {
    const current = { bot_token: '***', chat_id: -1001234567890, message_thread_id: 12 }
    expect(buildTelegramConfigUpdate({ botToken: '123:new' }, null, current)).toEqual({
      bot_token: '123:new',
      chat_id: '-1001234567890',
      message_thread_id: null,
    })
  })
})

describe('invalid --topic-id', () => {
  // Rejecting (rather than warning and returning) is what makes the command
  // exit nonzero, so automation can tell the provider was not written.
  test('fails telegram add before anything is sent', async () => {
    await expect(
      addTelegramProvider({ yes: true, name: 'alerts', botToken: '123:AA', chatId: '-1001', topicId: 'abc' }),
    ).rejects.toThrow('Invalid value for --topic-id')
  })

  test('fails telegram update before anything is sent', async () => {
    const provider = {
      id: 7,
      name: 'alerts',
      provider_type: 'telegram',
      enabled: true,
      use_for_account_email: false,
      created_at: '1970-01-01T00:00:00Z',
      updated_at: '1970-01-01T00:00:00Z',
      config: { bot_token: KEEP_STORED_SECRET, chat_id: '-1001', message_thread_id: null },
    }
    await expect(updateTelegramProviderAction(7, provider, { id: '7', topicId: '4.2' })).rejects.toThrow(
      'Invalid value for --topic-id',
    )
  })
})

// --- Credential file/stdin sources (shared value-source helper) ---

const CREDENTIAL_SENTINEL = 's3cr3t-test-value'

async function credentialFile(contents: string): Promise<string> {
  const { mkdtemp, writeFile, chmod } = await import('node:fs/promises')
  const { tmpdir } = await import('node:os')
  const { join } = await import('node:path')
  const path = join(await mkdtemp(join(tmpdir(), 'temps-credential-')), 'credential.txt')
  await writeFile(path, contents)
  await chmod(path, 0o600)
  return path
}

function credentialBody(run: { bodies: Array<{ request: string; body: unknown }> }, request: string): Record<string, unknown> {
  const sent = run.bodies.find((b) => b.request === request)
  expect(sent).toBeDefined()
  return sent!.body as Record<string, unknown>
}

describe('notifications add credential sources', () => {
  test('--bot-token-file sends the Telegram bot token from the file exactly', async () => {
    const path = await credentialFile(CREDENTIAL_SENTINEL)
    const run = await runWithApi(registerNotificationsCommands,
      ['notifications', 'add', '-t', 'telegram', '-n', 'tg', '--bot-token-file', path, '--chat-id', '-1001234567890', '-y'],
      { 'POST /notification-providers/telegram': { id: 1, name: 'tg', provider_type: 'telegram', enabled: true, config: {}, created_at: '2026-01-01T00:00:00Z', updated_at: '2026-01-01T00:00:00Z' } })
    expect(run.error).toBeUndefined()
    expect(JSON.stringify(credentialBody(run, 'POST /notification-providers/telegram'))).toContain(`"bot_token":"${CREDENTIAL_SENTINEL}"`)
  })
})

describe('notifications update --use-for-account-email', () => {
  const emailProvider = {
    id: 7,
    name: 'Account mail',
    provider_type: 'email',
    enabled: false,
    use_for_account_email: false,
    config: {
      smtp_host: 'smtp.example.com',
      smtp_port: 587,
      username: 'mailer',
      password: '***',
      from_address: 'accounts@example.com',
      to_addresses: ['ops@example.com'],
    },
    created_at: '2026-01-01T00:00:00Z',
    updated_at: '2026-01-01T00:00:00Z',
  }
  const routes = {
    'GET /notification-providers/7': emailProvider,
    'PUT /notification-providers/7': (_url: URL, body: unknown) => ({ ...emailProvider, ...(body as object) }),
    'PUT /notification-providers/email/7': (_url: URL, body: unknown) => ({ ...emailProvider, ...(body as object) }),
  }
  const update = (...flags: string[]) =>
    runWithApi(registerNotificationsCommands, ['notifications', 'update', '--id', '7', ...flags], routes)

  test('alone, it sends only that field', async () => {
    const run = await update('--use-for-account-email')
    expect(run.error).toBeUndefined()
    expect(run.exitCode).toBe(0)
    expect(credentialBody(run, 'PUT /notification-providers/7')).toEqual({ use_for_account_email: true })
  })

  test('--no-use-for-account-email sends false', async () => {
    const run = await update('--no-use-for-account-email')
    expect(run.error).toBeUndefined()
    expect(credentialBody(run, 'PUT /notification-providers/7')).toEqual({ use_for_account_email: false })
  })

  test('combined with --enabled, both are sent together', async () => {
    const run = await update('--use-for-account-email', '--enabled', 'true')
    expect(run.error).toBeUndefined()
    expect(credentialBody(run, 'PUT /notification-providers/7')).toEqual({ enabled: true, use_for_account_email: true })
  })

  test('combined with an SMTP change, it goes with the email update', async () => {
    const run = await update('--no-use-for-account-email', '--smtp-host', 'smtp2.example.com')
    expect(run.error).toBeUndefined()
    const body = credentialBody(run, 'PUT /notification-providers/email/7')
    expect(body.use_for_account_email).toBe(false)
    expect((body.config as Record<string, unknown>).smtp_host).toBe('smtp2.example.com')
    expect(run.requests.filter((r) => r.startsWith('PUT'))).toEqual(['PUT /notification-providers/email/7'])
  })

  test('without the flag, the field is not sent', async () => {
    const run = await update('--enabled', 'true')
    expect(run.error).toBeUndefined()
    expect(credentialBody(run, 'PUT /notification-providers/7')).toEqual({ enabled: true })
  })

  test('a non-email provider is refused before anything is sent', async () => {
    const run = await runWithApi(registerNotificationsCommands,
      ['notifications', 'update', '--id', '8', '--use-for-account-email'],
      { 'GET /notification-providers/8': { ...emailProvider, id: 8, provider_type: 'slack', config: {} } })
    expect(run.exitCode).not.toBe(0)
    expect(run.stderr).toContain('applies to email providers only')
    expect(run.requests.filter((r) => r.startsWith('PUT'))).toEqual([])
  })
})

describe('notifications update --[no-]use-for-account-email against an older server', () => {
  // A server that predates the choice: providers carry no such field.
  const oldProvider = {
    id: 7,
    name: 'Account mail',
    provider_type: 'email',
    enabled: true,
    config: {
      smtp_host: 'smtp.example.com',
      smtp_port: 587,
      username: 'mailer',
      password: '***',
      from_address: 'accounts@example.com',
      to_addresses: ['ops@example.com'],
    },
    created_at: '2026-01-01T00:00:00Z',
    updated_at: '2026-01-01T00:00:00Z',
  }
  const newProvider = { ...oldProvider, use_for_account_email: false }
  const echo = (base: object) => (_url: URL, body: unknown) => {
    const { use_for_account_email: _ignored, ...rest } = body as Record<string, unknown>
    return { ...base, ...rest }
  }
  const oldServer = {
    'GET /notification-providers/7': oldProvider,
    'PUT /notification-providers/7': echo(oldProvider),
    'PUT /notification-providers/email/7': echo(oldProvider),
  }
  const puts = (run: { requests: string[] }) => run.requests.filter((r) => r.startsWith('PUT'))

  for (const flags of [
    ['--use-for-account-email'],
    ['--no-use-for-account-email'],
    ['--use-for-account-email', '--from-name', 'Accounts'],
  ]) {
    test(`refuses ${flags.join(' ')} before sending anything`, async () => {
      const run = await runWithApi(registerNotificationsCommands, ['notifications', 'update', '--id', '7', ...flags], oldServer)
      expect(run.exitCode).not.toBe(0)
      expect(run.stderr).toContain(
        'This server does not support choosing the account email provider; upgrade the server first.'
      )
      expect(puts(run)).toEqual([])
    })
  }

  test('a save whose reply lacks the field is a failure, not success', async () => {
    const run = await runWithApi(registerNotificationsCommands, ['notifications', 'update', '--id', '7', '--use-for-account-email'], {
      'GET /notification-providers/7': newProvider,
      'PUT /notification-providers/7': echo(oldProvider),
    })
    expect(puts(run)).toEqual(['PUT /notification-providers/7'])
    expect(run.exitCode).not.toBe(0)
    expect(run.stderr).toContain('did not report the account email choice')
    expect(run.stdout).not.toContain('updated successfully')
  })

  test('a save that left the old value is a failure, on the email path too', async () => {
    const run = await runWithApi(registerNotificationsCommands,
      ['notifications', 'update', '--id', '7', '--use-for-account-email', '--from-name', 'Accounts'], {
        'GET /notification-providers/7': newProvider,
        'PUT /notification-providers/email/7': echo(newProvider),
      })
    expect(puts(run)).toEqual(['PUT /notification-providers/email/7'])
    expect(run.exitCode).not.toBe(0)
    expect(run.stderr).toContain('--use-for-account-email was not applied')
  })

  test('a current server applies it and succeeds', async () => {
    const run = await runWithApi(registerNotificationsCommands,
      ['notifications', 'update', '--id', '7', '--no-use-for-account-email', '--from-name', 'Accounts'], {
        'GET /notification-providers/7': { ...newProvider, use_for_account_email: true },
        'PUT /notification-providers/email/7': (_url: URL, body: unknown) => ({ ...newProvider, ...(body as object) }),
      })
    expect(run.error).toBeUndefined()
    expect(run.exitCode).toBe(0)
    expect(run.stdout).toContain('updated successfully')
  })

  test('without the flags, an older server still takes other changes', async () => {
    const run = await runWithApi(registerNotificationsCommands, ['notifications', 'update', '--id', '7', '--enabled', 'false'], oldServer)
    expect(run.exitCode).toBe(0)
    expect(puts(run)).toEqual(['PUT /notification-providers/7'])
  })
})

describe('notifications add starting route', () => {
  const telegram = { id: 1, name: 'tg', provider_type: 'telegram', enabled: true, config: {}, created_at: '2026-01-01T00:00:00Z', updated_at: '2026-01-01T00:00:00Z' }
  const add = async (provider: Record<string, unknown>) => {
    const path = await credentialFile(CREDENTIAL_SENTINEL)
    return runWithApi(registerNotificationsCommands,
      ['notifications', 'add', '-t', 'telegram', '-n', 'tg', '--bot-token-file', path, '--chat-id', '-1001234567890', '-y'],
      { 'POST /notification-providers/telegram': provider })
  }

  test('says what the server reports about a starting route that is not for every notification', async () => {
    const notice = 'No route was created for this provider: you can access no project'
    const run = await add({ ...telegram, route_notice: notice })
    expect(run.error).toBeUndefined()
    expect(run.stdout).toContain('created successfully')
    expect(run.stderr).toContain(notice)
  })

  test('says nothing more when the provider got the usual route', async () => {
    const run = await add(telegram)
    expect(run.error).toBeUndefined()
    expect(run.stdout).toContain('created successfully')
    expect(run.stderr).not.toContain('route')
  })
})

describe('notification routes against a server without route filters', () => {
  // What a server older than route filters returns: no `projects`,
  // `project_filter` or `sources`, because it dropped them from the request.
  const legacyRoute = {
    id: 5,
    name: 'ops',
    enabled: false,
    min_severity: 'warning',
    max_severity: 'emergency',
    provider_ids: [2],
    created_at: '2026-01-01T00:00:00Z',
    updated_at: '2026-01-01T00:00:00Z',
  }
  const filteredRoute = { ...legacyRoute, projects: [{ project_id: 3, environment_id: null }], project_filter: true, sources: [] }

  test('show prints a legacy route instead of crashing on the missing filters', async () => {
    const run = await runWithApi(registerNotificationsCommands, ['notifications', 'routes', 'show', '--id', '5'], {
      'GET /notification-routes/5': legacyRoute,
    })
    expect(run.error).toBeUndefined()
    expect(run.stdout).toContain('Sources')
    expect(run.stdout).toContain('Status')
  })

  const createArgs = ['notifications', 'routes', 'create', '-n', 'ops', '--min-severity', 'warning', '--max-severity', 'emergency', '--provider-ids', '2', '--projects', '3', '-y']
  const output = (run: { error?: Error; stderr: string; stdout: string }) => `${run.error?.message ?? ''}${run.stderr}${run.stdout}`
  const COVERAGE = 'GET /notification-routes/coverage'
  const problem = (status: number, body: Record<string, unknown>) =>
    new Response(JSON.stringify(body), { status, headers: { 'Content-Type': 'application/problem+json' } })
  // How each kind of server answers the probe for an unknown source.
  const withFilters = () =>
    problem(400, { type: 'https://temps.sh/probs/notification-route', title: 'Invalid notification route', detail: 'Unknown notification source' })
  const withoutFilters = { severity: 'info', configured: false, route_ids: [], provider_ids: [], cloud_delivery: false }
  const cannotRead = () => problem(403, { type: 'https://temps.sh/probs/permission-denied', title: 'Forbidden' })
  const sentBodies = (run: { bodies: Array<{ request: string; body: unknown }> }, request: string) =>
    run.bodies
      .filter((entry) => entry.request === request)
      .map((entry) => entry.body as { enabled?: boolean; expected_updated_at?: string })

  test('the probe asks coverage about a source no server accepts', async () => {
    const run = await runWithApi(registerNotificationsCommands, createArgs, {
      [COVERAGE]: withFilters,
      'POST /notification-routes': { ...filteredRoute, enabled: true },
    })
    expect(run.requests[0]).toBe(`${COVERAGE}?severity=info&source=${ROUTE_FILTER_PROBE_SOURCE}`)
  })

  test('create on a server with filters sends the final enabled state in one call', async () => {
    const run = await runWithApi(registerNotificationsCommands, createArgs, {
      [COVERAGE]: withFilters,
      'POST /notification-routes': { ...filteredRoute, enabled: true },
    })
    expect(run.error).toBeUndefined()
    expect(sentBodies(run, 'POST /notification-routes')[0]?.enabled).toBe(true)
    expect(run.requests.filter((request) => !request.startsWith('GET '))).toEqual(['POST /notification-routes'])
    expect(run.stdout).toContain('created successfully')
  })

  for (const [server, answer] of [
    ['that ignores the source', withoutFilters],
    ['with no coverage endpoint', () => problem(404, { title: 'Not Found' })],
  ] as const) {
    test(`create on a server without filters (${server}) creates nothing`, async () => {
      const run = await runWithApi(registerNotificationsCommands, createArgs, {
        [COVERAGE]: answer,
        'POST /notification-routes': { ...legacyRoute, enabled: true },
      })
      expect(run.requests).toEqual([`${COVERAGE}?severity=info&source=${ROUTE_FILTER_PROBE_SOURCE}`])
      expect(output(run)).toContain('does not support filtering')
      expect(output(run)).toContain('Nothing was created')
      expect(run.stdout).not.toContain('created successfully')
    })
  }

  test('create that cannot probe creates the route disabled and enables it once the filters are stored', async () => {
    const run = await runWithApi(registerNotificationsCommands, createArgs, {
      [COVERAGE]: cannotRead,
      'POST /notification-routes': { ...filteredRoute, enabled: false },
      'PUT /notification-routes/5': { ...filteredRoute, enabled: true },
    })
    expect(run.error).toBeUndefined()
    expect(sentBodies(run, 'POST /notification-routes')).toEqual([expect.objectContaining({ enabled: false })])
    // Enabled only as created: the update names the version the create returned.
    expect(sentBodies(run, 'PUT /notification-routes/5')).toEqual([
      { enabled: true, expected_updated_at: filteredRoute.updated_at },
    ])
    expect(run.stdout).toContain('created successfully')
  })

  test('create that cannot probe leaves the route disabled when it was changed before it is enabled', async () => {
    // Someone lifted the filters between the two calls: the server refuses an
    // update naming the older version, so nothing is enabled for every project.
    const run = await runWithApi(registerNotificationsCommands, createArgs, {
      [COVERAGE]: cannotRead,
      'POST /notification-routes': { ...filteredRoute, enabled: false },
      'PUT /notification-routes/5': () =>
        problem(409, { title: 'Notification route changed', detail: 'Notification route 5 was changed by someone else' }),
    })
    expect(sentBodies(run, 'PUT /notification-routes/5')).toEqual([
      { enabled: true, expected_updated_at: filteredRoute.updated_at },
    ])
    expect(output(run)).toContain('created disabled')
    expect(output(run)).toContain('was changed by someone else')
    expect(run.stdout).not.toContain('created successfully')
  })

  test('create that cannot probe leaves the filtered route disabled when enabling it fails', async () => {
    const run = await runWithApi(registerNotificationsCommands, createArgs, {
      [COVERAGE]: cannotRead,
      'POST /notification-routes': { ...filteredRoute, enabled: false },
      'PUT /notification-routes/5': () => problem(403, { title: 'Forbidden', detail: 'notification_providers:write is required' }),
    })
    expect(output(run)).toContain('created disabled')
    // The printed retry names the version that was created, so it cannot
    // enable the route after someone lifted its filters.
    expect(output(run)).toContain(`--enabled true --expected-updated-at ${filteredRoute.updated_at}`)
    // This key could not read routes, which the retry needs.
    expect(output(run)).toContain('need a key or login that can read notification routes')
    expect(run.stdout).not.toContain('created successfully')
  })

  test('update sends the version it is meant for', async () => {
    const run = await runWithApi(
      registerNotificationsCommands,
      ['notifications', 'routes', 'update', '--id', '5', '--enabled', 'true', '--expected-updated-at', filteredRoute.updated_at],
      { [COVERAGE]: withFilters, 'PUT /notification-routes/5': { ...filteredRoute, enabled: true } }
    )
    expect(run.error).toBeUndefined()
    expect(sentBodies(run, 'PUT /notification-routes/5')).toEqual([
      { enabled: true, expected_updated_at: filteredRoute.updated_at },
    ])
  })

  // A server that ignores the version would apply the change to a route
  // someone else saved since, and answer as if it had checked.
  for (const [server, answer, message] of [
    ['that ignores versions', withoutFilters, 'does not check --expected-updated-at'],
    ['it cannot probe', cannotRead, 'Could not confirm that this Temps server supports --expected-updated-at'],
  ] as const) {
    test(`update meant for one version changes nothing on a server ${server}`, async () => {
      const run = await runWithApi(
        registerNotificationsCommands,
        ['notifications', 'routes', 'update', '--id', '5', '--name', 'renamed', '--expected-updated-at', legacyRoute.updated_at],
        { [COVERAGE]: answer, 'PUT /notification-routes/5': { ...legacyRoute, name: 'renamed' } }
      )
      expect(run.requests.some((request) => request.startsWith('PUT '))).toBe(false)
      expect(output(run)).toContain(message)
      expect(output(run)).toContain('Route 5 was not changed')
    })
  }

  test('update without a version or filters does not probe', async () => {
    const run = await runWithApi(
      registerNotificationsCommands,
      ['notifications', 'routes', 'update', '--id', '5', '--name', 'renamed'],
      { 'PUT /notification-routes/5': { ...legacyRoute, name: 'renamed' } }
    )
    expect(run.error).toBeUndefined()
    expect(run.requests).toEqual(['PUT /notification-routes/5'])
  })

  test('create that cannot probe never sends an enabled route to a server that drops the filters', async () => {
    const run = await runWithApi(registerNotificationsCommands, createArgs, {
      [COVERAGE]: cannotRead,
      'POST /notification-routes': legacyRoute,
      'DELETE /notification-routes/5': new Response(null, { status: 204 }),
    })
    expect(sentBodies(run, 'POST /notification-routes')).toEqual([expect.objectContaining({ enabled: false })])
    expect(run.requests.some((request) => request.startsWith('PUT '))).toBe(false)
    expect(run.requests).toContain('DELETE /notification-routes/5')
    expect(output(run)).toContain('does not support filtering')
    expect(output(run)).toContain('was removed')
  })

  test('create without filters does not probe', async () => {
    const run = await runWithApi(
      registerNotificationsCommands,
      ['notifications', 'routes', 'create', '-n', 'ops', '--min-severity', 'warning', '--max-severity', 'emergency', '--provider-ids', '2', '-y'],
      { 'POST /notification-routes': { ...legacyRoute, enabled: true } }
    )
    expect(run.error).toBeUndefined()
    expect(run.requests).toEqual(['POST /notification-routes'])
  })

  const updateArgs = ['notifications', 'routes', 'update', '--id', '5', '--sources', 'uptime', '--enabled', 'true']

  test('update with --sources on a server with filters probes, then sends one update', async () => {
    const run = await runWithApi(registerNotificationsCommands, updateArgs, {
      [COVERAGE]: withFilters,
      'PUT /notification-routes/5': { ...filteredRoute, enabled: true, sources: ['uptime'] },
    })
    expect(run.error).toBeUndefined()
    expect(run.requests.filter((request) => !request.startsWith('GET '))).toEqual(['PUT /notification-routes/5'])
  })

  for (const [server, answer, message] of [
    ['without filters', withoutFilters, 'does not support filtering'],
    ['it cannot probe', cannotRead, 'Could not confirm'],
  ] as const) {
    test(`update with --sources on a server ${server} changes nothing`, async () => {
      const run = await runWithApi(registerNotificationsCommands, updateArgs, {
        [COVERAGE]: answer,
        'PUT /notification-routes/5': { ...legacyRoute, enabled: true },
      })
      expect(run.requests.some((request) => request.startsWith('PUT '))).toBe(false)
      expect(output(run)).toContain(message)
      expect(output(run)).toContain('Route 5 was not changed')
    })
  }

  test('update with --sources disables the route when the server drops the filters after the probe', async () => {
    let puts = 0
    const run = await runWithApi(registerNotificationsCommands, updateArgs, {
      [COVERAGE]: withFilters,
      'PUT /notification-routes/5': () => {
        puts += 1
        return { ...legacyRoute, enabled: puts === 1 }
      },
    })
    expect(sentBodies(run, 'PUT /notification-routes/5')[1]).toEqual({ enabled: false })
    expect(output(run)).toContain('does not support filtering')
    expect(output(run)).toContain('was disabled')
  })
})

describe('routeProjectsText', () => {
  test('says a route also forwards projects the caller cannot access, without their IDs', () => {
    expect(
      routeProjectsText({
        project_filter: true,
        projects: [{ project_id: 3, environment_id: null }],
        has_hidden_projects: true,
      }),
    ).toBe('3, and projects you cannot access')
  })

  test('lists the projects of a route the caller sees whole', () => {
    expect(
      routeProjectsText({
        project_filter: true,
        projects: [
          { project_id: 3, environment_id: null },
          { project_id: 4, environment_id: 9 },
        ],
        has_hidden_projects: false,
      }),
    ).toBe('3, 4:9')
    expect(routeProjectsText({ project_filter: false, projects: [] })).toBe('all')
    expect(routeProjectsText({ project_filter: true, projects: [] })).toBe('(deleted: forwards nothing)')
  })
})
