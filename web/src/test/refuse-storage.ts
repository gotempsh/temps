// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Makes `localStorage` refuse every write (and, with `reads`, every read)
 * until the returned function is called, as a browser does when storage is
 * full or blocked. What is already stored stays readable.
 *
 * The test window's storage answers through a proxy, so spying on
 * `Storage.prototype` changes nothing; the global is replaced instead.
 */
export function refuseStorage({ reads = false } = {}): () => void {
  const real = globalThis.localStorage
  const descriptor = Object.getOwnPropertyDescriptor(globalThis, 'localStorage')
  const refuse = (): never => {
    throw new Error('storage refused')
  }
  Object.defineProperty(globalThis, 'localStorage', {
    configurable: true,
    writable: true,
    value: {
      getItem: reads ? refuse : (key: string) => real.getItem(key),
      setItem: refuse,
      removeItem: refuse,
      clear: () => real.clear(),
    },
  })
  return () => {
    if (descriptor)
      Object.defineProperty(globalThis, 'localStorage', descriptor)
    else globalThis.localStorage = real
  }
}
