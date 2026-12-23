// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { test, expect, describe } from 'bun:test'
import { parseRecordScope, resolveDnsProviderCredentials, resolveStdinSecret, rotatedCredentials } from './index.js'
import type { DnsProviderType } from '../../api/types.gen.js'

describe('resolveDnsProviderCredentials', () => {
  describe('cloudflare', () => {
    test('builds credentials from the api token alone', () => {
      expect(resolveDnsProviderCredentials('cloudflare', { apiToken: 'tok' })).toEqual({
        type: 'cloudflare',
        api_token: 'tok',
      })
    })

    test('includes the optional account id only when supplied', () => {
      expect(
        resolveDnsProviderCredentials('cloudflare', { apiToken: 'tok', accountId: 'acct' }),
      ).toEqual({ type: 'cloudflare', api_token: 'tok', account_id: 'acct' })
    })

    test('defers to interactive prompts when no flags and no --yes', () => {
      expect(resolveDnsProviderCredentials('cloudflare', {})).toBeUndefined()
    })

    test('throws under --yes so automation never silently prompts', () => {
      expect(() => resolveDnsProviderCredentials('cloudflare', { yes: true })).toThrow(
        '--api-token is required for Cloudflare when using --yes flag',
      )
    })
  })

  describe('bunny', () => {
    test('builds credentials from the api key', () => {
      expect(resolveDnsProviderCredentials('bunny', { apiKey: 'bunny-key' })).toEqual({
        type: 'bunny',
        api_key: 'bunny-key',
      })
    })

    test('defers to interactive prompts when no key and no --yes', () => {
      expect(resolveDnsProviderCredentials('bunny', {})).toBeUndefined()
    })

    test('throws under --yes without an api key', () => {
      expect(() => resolveDnsProviderCredentials('bunny', { yes: true })).toThrow(
        '--api-key-stdin (recommended) or --api-key is required for Bunny when using --yes flag',
      )
    })
  })

  describe('route53', () => {
    test('defaults region to us-east-1 when not given', () => {
      expect(
        resolveDnsProviderCredentials('route53', {
          accessKeyId: 'AKIA',
          secretAccessKey: 'shh',
        }),
      ).toEqual({
        type: 'route53',
        access_key_id: 'AKIA',
        secret_access_key: 'shh',
        region: 'us-east-1',
      })
    })

    test('uses an explicit region over the default', () => {
      expect(
        resolveDnsProviderCredentials('route53', {
          accessKeyId: 'AKIA',
          secretAccessKey: 'shh',
          region: 'eu-west-1',
        }),
      ).toEqual({
        type: 'route53',
        access_key_id: 'AKIA',
        secret_access_key: 'shh',
        region: 'eu-west-1',
      })
    })

    test('requires both key fields under --yes, not just one', () => {
      expect(() =>
        resolveDnsProviderCredentials('route53', { accessKeyId: 'AKIA', yes: true }),
      ).toThrow('--access-key-id and --secret-access-key are required for Route53 when using --yes flag')
    })
  })

  describe('digitalocean', () => {
    test('builds credentials from the api token', () => {
      expect(resolveDnsProviderCredentials('digitalocean', { apiToken: 'do-tok' })).toEqual({
        type: 'digitalocean',
        api_token: 'do-tok',
      })
    })

    test('throws under --yes without a token', () => {
      expect(() => resolveDnsProviderCredentials('digitalocean', { yes: true })).toThrow(
        '--api-token is required for DigitalOcean when using --yes flag',
      )
    })
  })

  describe('desec', () => {
    test('builds credentials from the API token', () => {
      expect(resolveDnsProviderCredentials('desec', { apiToken: 'desec-token' })).toEqual({
        type: 'desec',
        api_token: 'desec-token',
      })
    })

    test('throws under --yes without a token', () => {
      expect(() => resolveDnsProviderCredentials('desec', { yes: true })).toThrow(
        '--api-token is required for deSEC when using --yes flag',
      )
    })
  })

  describe('powerdns', () => {
    test('builds credentials from the api url and key', () => {
      expect(
        resolveDnsProviderCredentials('powerdns', {
          apiUrl: 'http://10.0.0.5:8081',
          apiKey: 'pdns-key',
        }),
      ).toEqual({ type: 'powerdns', api_url: 'http://10.0.0.5:8081', api_key: 'pdns-key' })
    })

    test('passes the server id through when given', () => {
      expect(
        resolveDnsProviderCredentials('powerdns', {
          apiUrl: 'http://10.0.0.5:8081',
          apiKey: 'pdns-key',
          serverId: 'ns1',
        }),
      ).toEqual({
        type: 'powerdns',
        api_url: 'http://10.0.0.5:8081',
        api_key: 'pdns-key',
        server_id: 'ns1',
      })
    })

    test('falls back to prompts without the url', () => {
      expect(resolveDnsProviderCredentials('powerdns', { apiKey: 'pdns-key' })).toBeUndefined()
    })

    test('throws under --yes without the url or key', () => {
      expect(() =>
        resolveDnsProviderCredentials('powerdns', { apiUrl: 'http://10.0.0.5:8081', yes: true }),
      ).toThrow('--api-url and --api-key-stdin (recommended) or --api-key are required for PowerDNS')
    })
  })

  describe('namecheap', () => {
    const full = { apiUser: 'user', apiKey: 'key', username: 'uname', clientIp: '1.2.3.4' }

    test('requires all four fields before building credentials', () => {
      expect(resolveDnsProviderCredentials('namecheap', full)).toEqual({
        type: 'namecheap',
        api_user: 'user',
        api_key: 'key',
        username: 'uname',
        client_ip: '1.2.3.4',
      })
    })

    test('a single missing field under --yes names every required flag', () => {
      const { clientIp: _clientIp, ...partial } = full
      expect(() =>
        resolveDnsProviderCredentials('namecheap', { ...partial, yes: true }),
      ).toThrow(
        '--api-user, --api-key, --username, and --client-ip are required for Namecheap when using --yes flag',
      )
    })
  })

  describe('gcp', () => {
    const full = {
      projectId: 'proj',
      serviceAccountEmail: 'sa@proj.iam.gserviceaccount.com',
      privateKeyId: 'kid',
      privateKey: '-----BEGIN PRIVATE KEY-----',
    }

    test('maps flags to the service-account credential shape', () => {
      expect(resolveDnsProviderCredentials('gcp', full)).toEqual({
        type: 'gcp',
        project_id: 'proj',
        service_account_email: 'sa@proj.iam.gserviceaccount.com',
        private_key_id: 'kid',
        private_key: '-----BEGIN PRIVATE KEY-----',
      })
    })

    test('throws under --yes when any field is missing', () => {
      const { privateKey: _privateKey, ...partial } = full
      expect(() => resolveDnsProviderCredentials('gcp', { ...partial, yes: true })).toThrow(
        '--project-id, --service-account-email, --private-key-id, and --private-key are required for GCP when using --yes flag',
      )
    })
  })

  describe('azure', () => {
    const full = {
      tenantId: 'tenant',
      clientId: 'client',
      clientSecret: 'secret',
      subscriptionId: 'sub',
      resourceGroup: 'rg',
    }

    test('maps flags to the service-principal credential shape', () => {
      expect(resolveDnsProviderCredentials('azure', full)).toEqual({
        type: 'azure',
        tenant_id: 'tenant',
        client_id: 'client',
        client_secret: 'secret',
        subscription_id: 'sub',
        resource_group: 'rg',
      })
    })

    test('throws under --yes when any field is missing', () => {
      const { resourceGroup: _resourceGroup, ...partial } = full
      expect(() => resolveDnsProviderCredentials('azure', { ...partial, yes: true })).toThrow(
        '--tenant-id, --client-id, --client-secret, --subscription-id, and --resource-group are required for Azure when using --yes flag',
      )
    })
  })

  describe('manual', () => {
    test('never requires flags, with or without --yes', () => {
      expect(resolveDnsProviderCredentials('manual', {})).toEqual({ type: 'manual' })
      expect(resolveDnsProviderCredentials('manual', { yes: true })).toEqual({ type: 'manual' })
    })
  })

  describe('pebble', () => {
    test('builds credentials from the management url', () => {
      expect(
        resolveDnsProviderCredentials('pebble', { managementUrl: 'http://localhost:8055' }),
      ).toEqual({ type: 'pebble', management_url: 'http://localhost:8055' })
    })

    test('defers to interactive prompt without --yes', () => {
      expect(resolveDnsProviderCredentials('pebble', {})).toBeUndefined()
    })

    test('throws under --yes without a management url', () => {
      expect(() => resolveDnsProviderCredentials('pebble', { yes: true })).toThrow(
        '--management-url is required for Pebble when using --yes flag',
      )
    })
  })

  test('rejects a provider type outside the supported set', () => {
    expect(() =>
      resolveDnsProviderCredentials('bogus' as DnsProviderType, {}),
    ).toThrow('Unsupported provider type: bogus')
  })
})

describe('resolveStdinSecret', () => {
  const piped = (value: string | undefined) => async () => value

  test('leaves options untouched when no stdin flag is given', async () => {
    const options = { apiKey: 'flag-key' }
    let read = false
    const result = await resolveStdinSecret(options, async () => {
      read = true
      return 'unused'
    })
    expect(result).toBe(options)
    expect(read).toBe(false)
  })

  test('--api-key-stdin fills the Bunny api key from stdin', async () => {
    const options = await resolveStdinSecret({ apiKeyStdin: true, yes: true }, piped('bunny-key'))
    expect(resolveDnsProviderCredentials('bunny', options)).toEqual({
      type: 'bunny',
      api_key: 'bunny-key',
    })
  })

  test('--api-token-stdin fills the Cloudflare api token from stdin', async () => {
    const options = await resolveStdinSecret({ apiTokenStdin: true }, piped('cf-tok'))
    expect(resolveDnsProviderCredentials('cloudflare', options)).toEqual({
      type: 'cloudflare',
      api_token: 'cf-tok',
    })
  })

  test('--secret-access-key-stdin fills the Route53 secret from stdin', async () => {
    const options = await resolveStdinSecret(
      { accessKeyId: 'AKIA', secretAccessKeyStdin: true },
      piped('shh'),
    )
    expect(resolveDnsProviderCredentials('route53', options)).toEqual({
      type: 'route53',
      access_key_id: 'AKIA',
      secret_access_key: 'shh',
      region: 'us-east-1',
    })
  })

  test('--client-secret-stdin and --private-key-stdin fill their fields', async () => {
    expect(
      await resolveStdinSecret({ clientSecretStdin: true }, piped('az-secret')),
    ).toMatchObject({ clientSecret: 'az-secret' })
    expect(
      await resolveStdinSecret({ privateKeyStdin: true }, piped('-----BEGIN PRIVATE KEY-----')),
    ).toMatchObject({ privateKey: '-----BEGIN PRIVATE KEY-----' })
  })

  test('errors when stdin is empty', async () => {
    await expect(resolveStdinSecret({ apiKeyStdin: true }, piped(undefined))).rejects.toThrow(
      '--api-key-stdin was given but no value was piped on stdin',
    )
  })

  test('rejects a flag combined with its stdin twin', async () => {
    await expect(
      resolveStdinSecret({ apiKey: 'flag-key', apiKeyStdin: true }, piped('stdin-key')),
    ).rejects.toThrow('Use either --api-key or --api-key-stdin, not both')
  })

  test('rejects more than one stdin flag since stdin can only be read once', async () => {
    await expect(
      resolveStdinSecret({ apiKeyStdin: true, apiTokenStdin: true }, piped('value')),
    ).rejects.toThrow(
      'Only one secret can be read from stdin per command, got --api-key-stdin, --api-token-stdin',
    )
  })
})

describe('rotatedCredentials', () => {
  test('keeps the stored PowerDNS API URL and server ID around the new key', () => {
    expect(
      rotatedCredentials(
        'powerdns',
        { type: 'powerdns', api_url: 'http://10.0.0.5:8081', api_key: '***', server_id: 'ns1' },
        'new-key',
      ),
    ).toEqual({ type: 'powerdns', api_url: 'http://10.0.0.5:8081', api_key: 'new-key', server_id: 'ns1' })
  })

  test('omits an unset PowerDNS server ID', () => {
    expect(
      rotatedCredentials(
        'powerdns',
        { type: 'powerdns', api_url: 'http://10.0.0.5:8081', api_key: '***', server_id: null },
        'new-key',
      ),
    ).toEqual({ type: 'powerdns', api_url: 'http://10.0.0.5:8081', api_key: 'new-key' })
  })

  test('tags single-secret providers with their type', () => {
    expect(rotatedCredentials('bunny', { type: 'bunny', api_key: '***' }, 'k')).toEqual({
      type: 'bunny',
      api_key: 'k',
    })
    expect(rotatedCredentials('digitalocean', { type: 'digitalocean', api_token: 'abc***' }, 't')).toEqual({
      type: 'digitalocean',
      api_token: 't',
    })
    expect(rotatedCredentials('desec', { type: 'desec', api_token: 'abc***' }, 't')).toEqual({
      type: 'desec',
      api_token: 't',
    })
    expect(
      rotatedCredentials('cloudflare', { type: 'cloudflare', api_token: 'abc***', account_id: null }, 't'),
    ).toEqual({ type: 'cloudflare', api_token: 't' })
  })

  test('keeps the stored Namecheap API user, client IP and sandbox flag', () => {
    expect(
      rotatedCredentials(
        'namecheap',
        { type: 'namecheap', api_user: 'dns-admin', api_key: '***', client_ip: '203.0.113.7', sandbox: true },
        'new-key',
      ),
    ).toEqual({ type: 'namecheap', api_user: 'dns-admin', api_key: 'new-key', client_ip: '203.0.113.7', sandbox: true })
    expect(
      rotatedCredentials('namecheap', { type: 'namecheap', api_user: 'dns-admin', api_key: '***', sandbox: false }, 'k'),
    ).toEqual({ type: 'namecheap', api_user: 'dns-admin', api_key: 'k', sandbox: false })
  })

  test('refuses to erase a Cloudflare account ID it cannot read back', () => {
    expect(() =>
      rotatedCredentials('cloudflare', { type: 'cloudflare', api_token: 'abc***', account_id: 'acc***' }, 't'),
    ).toThrow('account ID')
  })

  test('refuses providers whose credentials it cannot rebuild', () => {
    expect(() => rotatedCredentials('namecheap', { type: 'namecheap', api_key: '***' }, 'k')).toThrow('API user')
    for (const type of ['route53', 'gcp', 'azure']) {
      expect(() => rotatedCredentials(type, { type }, 'k')).toThrow('more than one secret')
    }
    expect(() => rotatedCredentials('manual', {}, 'k')).toThrow('no API key')
  })
})

describe('parseRecordScope', () => {
  test('splits domains on commas and whitespace', () => {
    expect(parseRecordScope('apps.example.com, internal.example.com  edge.example.com')).toEqual([
      'apps.example.com',
      'internal.example.com',
      'edge.example.com',
    ])
  })

  test('an empty value removes the limit', () => {
    expect(parseRecordScope('')).toEqual([])
    expect(parseRecordScope(' , ')).toEqual([])
  })
})
