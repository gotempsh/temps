// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Makes the test window look like a browser that can use passkeys, with `get`
 * standing in for the authenticator's answer to a challenge and `create` for
 * the credential it makes when one is registered. Returns the function that
 * puts the window back.
 */
export function installPasskeySupport(
  get: () => Promise<unknown>,
  create: () => Promise<unknown> = async () => null
) {
  const previous = {
    secure: Object.getOwnPropertyDescriptor(globalThis, 'isSecureContext'),
    credential: Object.getOwnPropertyDescriptor(
      globalThis,
      'PublicKeyCredential'
    ),
    credentials: Object.getOwnPropertyDescriptor(navigator, 'credentials'),
  }
  const define = (target: object, key: string, value: unknown) =>
    Object.defineProperty(target, key, {
      configurable: true,
      writable: true,
      value,
    })
  define(globalThis, 'isSecureContext', true)
  define(globalThis, 'PublicKeyCredential', function PublicKeyCredential() {})
  define(navigator, 'credentials', { create, get })
  return () => {
    const put = (
      target: object,
      key: string,
      descriptor: PropertyDescriptor | undefined
    ) => {
      if (descriptor) Object.defineProperty(target, key, descriptor)
      else Reflect.deleteProperty(target, key)
    }
    put(globalThis, 'isSecureContext', previous.secure)
    put(globalThis, 'PublicKeyCredential', previous.credential)
    put(navigator, 'credentials', previous.credentials)
  }
}
