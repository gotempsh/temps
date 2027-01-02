// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Browser half of a passkey ceremony.
 *
 * The server sends WebAuthn options in the specification's JSON form (binary
 * fields as base64url) and expects the credential back the same way. The
 * browser API works on `ArrayBuffer`s, so this module converts in both
 * directions. It does that by hand rather than with
 * `PublicKeyCredential.parseCreationOptionsFromJSON()` / `toJSON()`, which
 * are missing from browsers that otherwise support passkeys.
 */

type JsonObject = Record<string, unknown>

/** The credential JSON the passkey endpoints accept. */
export type PasskeyCredentialJson = JsonObject

export function base64UrlToBytes(value: string): Uint8Array<ArrayBuffer> {
  const base64 = value.replace(/-/g, '+').replace(/_/g, '/')
  const padded = base64.padEnd(Math.ceil(base64.length / 4) * 4, '=')
  const binary = atob(padded)
  const bytes = new Uint8Array(new ArrayBuffer(binary.length))
  for (let index = 0; index < binary.length; index += 1) {
    bytes[index] = binary.charCodeAt(index)
  }
  return bytes
}

export function bytesToBase64Url(value: ArrayBuffer | ArrayBufferView): string {
  const bytes = ArrayBuffer.isView(value)
    ? new Uint8Array(value.buffer, value.byteOffset, value.byteLength)
    : new Uint8Array(value)
  let binary = ''
  for (const byte of bytes) binary += String.fromCharCode(byte)
  return btoa(binary).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '')
}

/** Whether this browser can create and use passkeys on this page. */
export function isPasskeySupported(): boolean {
  return (
    typeof window !== 'undefined' &&
    window.isSecureContext === true &&
    typeof window.PublicKeyCredential === 'function' &&
    typeof navigator.credentials?.create === 'function' &&
    typeof navigator.credentials?.get === 'function'
  )
}

/**
 * Whether a passkey bound to `rpId` can be used from `hostname`: the page has
 * to be on that host or a subdomain of it. Lets the console explain a
 * mismatch (opened by IP, or on another domain) before the browser refuses.
 */
export function hostMatchesRelyingParty(
  hostname: string,
  rpId: string
): boolean {
  const host = hostname.toLowerCase().replace(/\.$/, '')
  const id = rpId.toLowerCase().replace(/\.$/, '')
  if (!host || !id) return false
  return host === id || host.endsWith(`.${id}`)
}

function asObject(value: unknown, what: string): JsonObject {
  if (!value || typeof value !== 'object' || Array.isArray(value)) {
    throw new PasskeyError('failed', `The server sent no ${what}.`)
  }
  return value as JsonObject
}

function requiredBytes(value: unknown, what: string): Uint8Array<ArrayBuffer> {
  if (typeof value !== 'string' || value.length === 0) {
    throw new PasskeyError('failed', `The server sent no ${what}.`)
  }
  return base64UrlToBytes(value)
}

function descriptors(value: unknown): PublicKeyCredentialDescriptor[] {
  if (!Array.isArray(value)) return []
  return value.map((entry) => {
    const descriptor = asObject(entry, 'credential descriptor')
    return {
      ...descriptor,
      type: 'public-key',
      id: requiredBytes(descriptor.id, 'credential ID'),
    } as PublicKeyCredentialDescriptor
  })
}

/** `{ publicKey }` creation options JSON → what `credentials.create()` takes. */
export function parseCreationOptions(
  options: unknown
): CredentialCreationOptions {
  const publicKey = asObject(
    asObject(options, 'passkey options').publicKey,
    'passkey options'
  )
  const user = asObject(publicKey.user, 'passkey user')
  const parsed = {
    ...publicKey,
    challenge: requiredBytes(publicKey.challenge, 'passkey challenge'),
    user: { ...user, id: requiredBytes(user.id, 'passkey user ID') },
    excludeCredentials: descriptors(publicKey.excludeCredentials),
  }
  return { publicKey: parsed as unknown as PublicKeyCredentialCreationOptions }
}

/** `{ publicKey }` request options JSON → what `credentials.get()` takes. */
export function parseRequestOptions(
  options: unknown
): CredentialRequestOptions {
  const publicKey = asObject(
    asObject(options, 'passkey options').publicKey,
    'passkey options'
  )
  const parsed = {
    ...publicKey,
    challenge: requiredBytes(publicKey.challenge, 'passkey challenge'),
    allowCredentials: descriptors(publicKey.allowCredentials),
  }
  return { publicKey: parsed as unknown as PublicKeyCredentialRequestOptions }
}

/** A freshly created credential → the JSON the registration endpoint takes. */
export function serializeRegistration(
  credential: PublicKeyCredential
): PasskeyCredentialJson {
  const response = credential.response as AuthenticatorAttestationResponse
  const transports =
    typeof response.getTransports === 'function'
      ? response.getTransports()
      : undefined
  const credProps = credential.getClientExtensionResults?.().credProps
  return {
    id: credential.id,
    rawId: bytesToBase64Url(credential.rawId),
    type: credential.type,
    response: {
      attestationObject: bytesToBase64Url(response.attestationObject),
      clientDataJSON: bytesToBase64Url(response.clientDataJSON),
      ...(transports ? { transports } : {}),
    },
    extensions: credProps ? { credProps } : {},
  }
}

/** A signed assertion → the JSON the verification endpoints take. */
export function serializeAssertion(
  credential: PublicKeyCredential
): PasskeyCredentialJson {
  const response = credential.response as AuthenticatorAssertionResponse
  return {
    id: credential.id,
    rawId: bytesToBase64Url(credential.rawId),
    type: credential.type,
    response: {
      authenticatorData: bytesToBase64Url(response.authenticatorData),
      clientDataJSON: bytesToBase64Url(response.clientDataJSON),
      signature: bytesToBase64Url(response.signature),
      userHandle: response.userHandle
        ? bytesToBase64Url(response.userHandle)
        : null,
    },
    extensions: {},
  }
}

export type PasskeyErrorKind =
  'unsupported' | 'cancelled' | 'already-registered' | 'wrong-site' | 'failed'

/** A passkey prompt that did not produce a credential, with a reason a person can act on. */
export class PasskeyError extends Error {
  readonly kind: PasskeyErrorKind

  constructor(kind: PasskeyErrorKind, message: string) {
    super(message)
    this.name = 'PasskeyError'
    this.kind = kind
  }
}

/** Map what `navigator.credentials` threw to something worth showing. */
export function toPasskeyError(error: unknown): PasskeyError {
  if (error instanceof PasskeyError) return error
  const name =
    error && typeof error === 'object' && 'name' in error
      ? String((error as { name: unknown }).name)
      : ''
  switch (name) {
    case 'NotAllowedError':
    case 'AbortError':
      // Browsers report a dismissed prompt, a timeout and "no matching
      // passkey on this device" identically, on purpose.
      return new PasskeyError(
        'cancelled',
        'The passkey prompt was dismissed or timed out, or this device has no matching passkey.'
      )
    case 'InvalidStateError':
      return new PasskeyError(
        'already-registered',
        'This passkey is already registered on your account.'
      )
    case 'SecurityError':
      return new PasskeyError(
        'wrong-site',
        'Passkeys are tied to the address this instance is configured with. Open the console on that address and try again.'
      )
    case 'NotSupportedError':
      return new PasskeyError(
        'unsupported',
        'This device or browser cannot create the kind of passkey this instance asks for.'
      )
    default:
      return new PasskeyError(
        'failed',
        error instanceof Error && error.message
          ? error.message
          : 'The passkey could not be used.'
      )
  }
}

function requireSupport(): void {
  if (!isPasskeySupported()) {
    throw new PasskeyError(
      'unsupported',
      'This browser does not support passkeys on this page. Passkeys need HTTPS (or localhost) and a current browser.'
    )
  }
}

/** Ask the browser to create a passkey for the given server options. */
export async function createPasskey(
  options: unknown
): Promise<PasskeyCredentialJson> {
  requireSupport()
  try {
    const credential = await navigator.credentials.create(
      parseCreationOptions(options)
    )
    if (!credential) {
      throw new PasskeyError('cancelled', 'No passkey was created.')
    }
    return serializeRegistration(credential as PublicKeyCredential)
  } catch (error) {
    throw toPasskeyError(error)
  }
}

/** Ask the browser to sign the given server challenge with a passkey. */
export async function getPasskeyAssertion(
  options: unknown
): Promise<PasskeyCredentialJson> {
  requireSupport()
  try {
    const credential = await navigator.credentials.get(
      parseRequestOptions(options)
    )
    if (!credential) {
      throw new PasskeyError('cancelled', 'No passkey was used.')
    }
    return serializeAssertion(credential as PublicKeyCredential)
  } catch (error) {
    throw toPasskeyError(error)
  }
}

/** A label to suggest for a new passkey, from what the browser says it runs on. */
export function suggestPasskeyName(userAgent: string): string {
  const device = /iPhone/.test(userAgent)
    ? 'iPhone'
    : /iPad/.test(userAgent)
      ? 'iPad'
      : /Android/.test(userAgent)
        ? 'Android device'
        : /Macintosh|Mac OS X/.test(userAgent)
          ? 'Mac'
          : /Windows/.test(userAgent)
            ? 'Windows PC'
            : /Linux/.test(userAgent)
              ? 'Linux PC'
              : ''
  return device ? `Passkey on ${device}` : 'Passkey'
}
