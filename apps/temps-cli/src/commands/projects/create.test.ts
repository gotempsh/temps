// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { test, expect, describe } from 'bun:test'
import { parseManualPort, parseRepoPath } from './create.js'

describe('parseRepoPath', () => {
  test('splits a simple owner/name pair', () => {
    expect(parseRepoPath('myorg/myrepo')).toEqual({ owner: 'myorg', name: 'myrepo' })
  })

  test('splits on the LAST slash so nested GitLab groups keep their full owner path', () => {
    // acme/infra/platform/my-repo -> owner "acme/infra/platform", not just "infra".
    expect(parseRepoPath('acme/infra/platform/my-repo')).toEqual({
      owner: 'acme/infra/platform',
      name: 'my-repo',
    })
  })

  test('rejects a string with no slash', () => {
    expect(parseRepoPath('myrepo')).toBeNull()
  })

  test('rejects a leading slash (empty owner)', () => {
    expect(parseRepoPath('/myrepo')).toBeNull()
  })

  test('rejects a trailing slash (empty name)', () => {
    expect(parseRepoPath('myorg/')).toBeNull()
  })
})

describe('parseManualPort', () => {
  test('takes a port, or none for an app without a web page', () => {
    expect(parseManualPort('8080')).toEqual({ port: 8080 })
    expect(parseManualPort('none')).toEqual({})
  })

  test('refuses anything else', () => {
    for (const value of ['0', '65536', '80abc', '', 'None ']) {
      expect(parseManualPort(value)).toBeNull()
    }
  })
})
