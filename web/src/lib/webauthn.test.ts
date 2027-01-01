// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import {
  PasskeyError,
  base64UrlToBytes,
  bytesToBase64Url,
  hostMatchesRelyingParty,
  parseCreationOptions,
  parseRequestOptions,
  serializeAssertion,
  serializeRegistration,
  suggestPasskeyName,
  toPasskeyError,
} from './webauthn'

function bytes(...values: number[]): ArrayBuffer {
  return new Uint8Array(values).buffer
}

describe('base64url', () => {
  test('round-trips bytes without padding or URL-unsafe characters', () => {
    const encoded = bytesToBase64Url(bytes(0xfb, 0xff, 0xfe, 0x01))
    expect(encoded).toBe('-__-AQ')
    expect(Array.from(base64UrlToBytes(encoded))).toEqual([
      0xfb, 0xff, 0xfe, 0x01,
    ])
  })

  test('accepts padded and unpadded input', () => {
    expect(Array.from(base64UrlToBytes('AQ'))).toEqual([1])
    expect(Array.from(base64UrlToBytes('AQ=='))).toEqual([1])
  })

  test('encodes a view over part of a larger buffer', () => {
    const whole = new Uint8Array([9, 9, 1, 2, 3, 9])
    expect(bytesToBase64Url(whole.subarray(2, 5))).toBe('AQID')
  })
})

describe('relying party host check', () => {
  test('matches the host itself and its subdomains only', () => {
    expect(
      hostMatchesRelyingParty('console.example.test', 'console.example.test')
    ).toBe(true)
    expect(
      hostMatchesRelyingParty('eu.console.example.test', 'console.example.test')
    ).toBe(true)
    expect(
      hostMatchesRelyingParty('Console.Example.test.', 'console.example.test')
    ).toBe(true)
    expect(
      hostMatchesRelyingParty('notconsole.example.test', 'console.example.test')
    ).toBe(false)
    expect(
      hostMatchesRelyingParty('example.test', 'console.example.test')
    ).toBe(false)
    expect(
      hostMatchesRelyingParty('203.0.113.10', 'console.example.test')
    ).toBe(false)
  })
})

describe('options from the server', () => {
  test('creation options get binary challenge, user ID and excluded IDs', () => {
    const parsed = parseCreationOptions({
      publicKey: {
        rp: { id: 'console.example.test', name: 'Temps' },
        user: { id: 'AQID', name: 'user@example.test', displayName: 'User' },
        challenge: 'BAUG',
        pubKeyCredParams: [{ type: 'public-key', alg: -7 }],
        excludeCredentials: [{ type: 'public-key', id: 'BwgJ' }],
        authenticatorSelection: { userVerification: 'required' },
      },
    }).publicKey as PublicKeyCredentialCreationOptions

    expect(Array.from(new Uint8Array(parsed.challenge as ArrayBuffer))).toEqual(
      [4, 5, 6]
    )
    expect(Array.from(new Uint8Array(parsed.user.id as ArrayBuffer))).toEqual([
      1, 2, 3,
    ])
    expect(parsed.user.name).toBe('user@example.test')
    expect(
      Array.from(
        new Uint8Array(parsed.excludeCredentials?.[0]?.id as ArrayBuffer)
      )
    ).toEqual([7, 8, 9])
    expect(parsed.rp.id).toBe('console.example.test')
    expect(parsed.authenticatorSelection?.userVerification).toBe('required')
  })

  test('request options get a binary challenge and allowed IDs', () => {
    const parsed = parseRequestOptions({
      publicKey: {
        challenge: 'BAUG',
        rpId: 'console.example.test',
        allowCredentials: [{ type: 'public-key', id: 'BwgJ' }],
        userVerification: 'required',
      },
    }).publicKey as PublicKeyCredentialRequestOptions

    expect(Array.from(new Uint8Array(parsed.challenge as ArrayBuffer))).toEqual(
      [4, 5, 6]
    )
    expect(parsed.rpId).toBe('console.example.test')
    expect(parsed.allowCredentials).toHaveLength(1)
    expect(
      Array.from(
        new Uint8Array(parsed.allowCredentials?.[0]?.id as ArrayBuffer)
      )
    ).toEqual([7, 8, 9])
  })

  test('a response without a challenge is refused, not passed to the browser', () => {
    expect(() => parseRequestOptions({ publicKey: {} })).toThrow(PasskeyError)
    expect(() => parseCreationOptions({})).toThrow(PasskeyError)
    expect(() => parseCreationOptions(null)).toThrow(PasskeyError)
  })
})

describe('credentials for the server', () => {
  test('a registration carries the attestation as base64url', () => {
    const json = serializeRegistration({
      id: 'AQID',
      rawId: bytes(1, 2, 3),
      type: 'public-key',
      response: {
        attestationObject: bytes(10, 11),
        clientDataJSON: bytes(12, 13),
        getTransports: () => ['internal', 'hybrid'],
      },
      getClientExtensionResults: () => ({ credProps: { rk: true } }),
    } as unknown as PublicKeyCredential)

    expect(json).toEqual({
      id: 'AQID',
      rawId: 'AQID',
      type: 'public-key',
      response: {
        attestationObject: 'Cgs',
        clientDataJSON: 'DA0',
        transports: ['internal', 'hybrid'],
      },
      extensions: { credProps: { rk: true } },
    })
  })

  test('a registration from a browser without getTransports still serializes', () => {
    const json = serializeRegistration({
      id: 'AQID',
      rawId: bytes(1, 2, 3),
      type: 'public-key',
      response: {
        attestationObject: bytes(10),
        clientDataJSON: bytes(12),
      },
      getClientExtensionResults: () => ({}),
    } as unknown as PublicKeyCredential)

    expect(json.response).toEqual({
      attestationObject: 'Cg',
      clientDataJSON: 'DA',
    })
    expect(json.extensions).toEqual({})
  })

  test('an assertion carries the signature and an optional user handle', () => {
    const json = serializeAssertion({
      id: 'AQID',
      rawId: bytes(1, 2, 3),
      type: 'public-key',
      response: {
        authenticatorData: bytes(20),
        clientDataJSON: bytes(21),
        signature: bytes(22, 23),
        userHandle: null,
      },
    } as unknown as PublicKeyCredential)

    expect(json).toEqual({
      id: 'AQID',
      rawId: 'AQID',
      type: 'public-key',
      response: {
        authenticatorData: 'FA',
        clientDataJSON: 'FQ',
        signature: 'Fhc',
        userHandle: null,
      },
      extensions: {},
    })
  })
})

describe('prompt failures', () => {
  function named(name: string): Error {
    const error = new Error('browser detail')
    error.name = name
    return error
  }

  test('a dismissed prompt is reported as cancelled', () => {
    expect(toPasskeyError(named('NotAllowedError')).kind).toBe('cancelled')
    expect(toPasskeyError(named('AbortError')).kind).toBe('cancelled')
  })

  test('a repeated registration is reported as already registered', () => {
    expect(toPasskeyError(named('InvalidStateError')).kind).toBe(
      'already-registered'
    )
  })

  test('a page on the wrong address points at the configured one', () => {
    const error = toPasskeyError(named('SecurityError'))
    expect(error.kind).toBe('wrong-site')
    expect(error.message).toContain('address')
  })

  test('anything else keeps the browser message', () => {
    const error = toPasskeyError(new Error('authenticator unplugged'))
    expect(error.kind).toBe('failed')
    expect(error.message).toBe('authenticator unplugged')
    expect(toPasskeyError('boom').message).toBe(
      'The passkey could not be used.'
    )
  })

  test('an existing passkey error passes through unchanged', () => {
    const original = new PasskeyError('unsupported', 'no passkeys here')
    expect(toPasskeyError(original)).toBe(original)
  })
})

describe('suggested names', () => {
  test('name the device when the browser reveals it', () => {
    expect(
      suggestPasskeyName('Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)')
    ).toBe('Passkey on Mac')
    expect(suggestPasskeyName('Mozilla/5.0 (iPhone; CPU iPhone OS 18_0)')).toBe(
      'Passkey on iPhone'
    )
    expect(suggestPasskeyName('Mozilla/5.0 (Windows NT 10.0; Win64)')).toBe(
      'Passkey on Windows PC'
    )
    expect(suggestPasskeyName('something else')).toBe('Passkey')
  })
})
