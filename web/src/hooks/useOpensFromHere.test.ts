// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, describe, expect, test } from 'bun:test'
import { installBrowserWindow } from '@/test/dom'
import { askBrowser, canAsk } from './useOpensFromHere'

installBrowserWindow()

const nativeFetch = globalThis.fetch
afterEach(() => {
  globalThis.fetch = nativeFetch
})
const answering = (answer: () => Promise<Response>) => {
  globalThis.fetch = answer as unknown as typeof fetch
}
const refuse = () => Promise.reject(new TypeError('Failed to fetch'))
const violation = (blockedURI: string) =>
  document.dispatchEvent(
    Object.assign(new Event('securitypolicyviolation'), { blockedURI })
  )

const APP = 'http://hello.apps.example.com:8080'

describe('askBrowser', () => {
  test('any answer means it opens', async () => {
    answering(async () => new Response('', { status: 500 }))
    expect(await askBrowser(APP)).toBe(true)
  })

  test('no answer is an error', async () => {
    answering(refuse)
    await expect(askBrowser(APP)).rejects.toThrow('Failed to fetch')
  })

  test("a request this page's policy blocked says nothing about the app", async () => {
    answering(() => {
      setTimeout(() => violation(`${APP}/`), 1)
      return refuse()
    })
    expect(await askBrowser(APP)).toBeNull()
  })

  test('another blocked request does not excuse this one', async () => {
    answering(() => {
      setTimeout(() => violation('https://cdn.example.net/x.js'), 1)
      return refuse()
    })
    await expect(askBrowser(APP)).rejects.toThrow('Failed to fetch')
  })
})

test('a page over HTTPS cannot ask a plain HTTP address', () => {
  expect(canAsk(APP, 'https:')).toBe(false)
  expect(canAsk(APP, 'http:')).toBe(true)
  expect(canAsk('https://hello.example.com', 'https:')).toBe(true)
})
