// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { loadWithRetry, PageLoadError } from './load-with-retry'

const chunkError = (type: string) =>
  Object.assign(new Error(`Loading chunk 27 failed. (${type})`), {
    name: 'ChunkLoadError',
    type,
  })

test('a download that fails once is asked for again', async () => {
  let attempts = 0
  const result = await loadWithRetry(async () => {
    attempts++
    if (attempts === 1) throw chunkError('error')
    return 'page'
  }, [0, 0])
  expect(result).toBe('page')
  expect(attempts).toBe(2)
})

test('a stylesheet that fails is asked for again like a script', async () => {
  let attempts = 0
  const error = await loadWithRetry(async () => {
    attempts++
    throw Object.assign(new Error('Loading CSS chunk 9 failed.'), {
      code: 'CSS_CHUNK_LOAD_FAILED',
      type: 'error',
    })
  }, [0, 0]).catch((e: unknown) => e)
  expect(attempts).toBe(3)
  expect(error).toBeInstanceOf(PageLoadError)
})

test.each([new ReferenceError('settings is not defined'), 'text', undefined])(
  'what is not a failed download is passed on as it is: %p',
  async (cause) => {
    let attempts = 0
    const error = await loadWithRetry(async () => {
      attempts++
      throw cause
    }, [0, 0]).catch((e: unknown) => e)
    expect(attempts).toBe(1)
    expect(error).toBe(cause)
  }
)

test('gives up after the last delay and keeps the cause', async () => {
  let attempts = 0
  const cause = chunkError('error')
  const error = await loadWithRetry(async () => {
    attempts++
    throw cause
  }, [0, 0]).catch((e: unknown) => e)
  expect(attempts).toBe(3)
  expect(error).toBeInstanceOf(PageLoadError)
  expect((error as PageLoadError).cause).toBe(cause)
  expect((error as PageLoadError).message).toContain('Loading chunk 27 failed')
})

test.each(['missing', 'timeout'])(
  'a %s file is not asked for again: the answer would be the same',
  async (type) => {
    let attempts = 0
    const error = await loadWithRetry(async () => {
      attempts++
      throw chunkError(type)
    }, [0, 0]).catch((e: unknown) => e)
    expect(attempts).toBe(1)
    expect(error).toBeInstanceOf(PageLoadError)
  }
)
