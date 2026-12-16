// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, it } from 'bun:test'
import {
  MAX_PUBLIC_PATHS_PER_RULE,
  MAX_PUBLIC_PATH_LEN,
  MAX_PUBLIC_RULES,
  describePublicRule,
  makePublicRuleFormSchema,
  parsePublicPaths,
  previewAccessFallback,
  publicPathProblem,
  publicPortProblem,
  publicRuleFormSchema,
  toPublicRuleBody,
} from './sandbox-public-access'

describe('publicPathProblem', () => {
  it('accepts an exact path and a trailing wildcard prefix', () => {
    for (const path of [
      '/api/hook',
      '/api/events/*',
      '/integrations/provider/callback',
      '/a',
    ]) {
      expect(publicPathProblem(path)).toBeNull()
    }
  })

  it('refuses a pattern that would open the whole port', () => {
    for (const path of ['/', '/*', '//', '/**']) {
      expect(publicPathProblem(path)).not.toBeNull()
    }
    expect(publicPathProblem('/*')).toContain('whole port')
  })

  it('refuses a misplaced wildcard, naming the rule', () => {
    expect(publicPathProblem('/api/*/hook')).toContain('last segment')
    expect(publicPathProblem('/api/hook*')).toContain('last segment')
  })

  it('refuses what normalisation would resolve away or cannot match', () => {
    expect(publicPathProblem('api/hook')).toContain('must start with "/"')
    expect(publicPathProblem('/api/../hook')).toContain('"." or ".." segment')
    expect(publicPathProblem('/api/./hook')).toContain('"." or ".." segment')
    expect(publicPathProblem('/api//hook')).toContain('empty segment')
    expect(publicPathProblem('/api/%2fhook')).toContain('decoded')
    expect(publicPathProblem('/api/hook?x=1')).toContain('no "?"')
    expect(publicPathProblem('/api/hook#f')).toContain('no "?"')
    expect(publicPathProblem('/api/ hook')).toContain('space')
    expect(publicPathProblem('/api\\hook')).toContain('backslash')
    expect(publicPathProblem('')).toContain('empty')
    expect(publicPathProblem(`/${'a'.repeat(MAX_PUBLIC_PATH_LEN)}`)).toContain(
      'longer than'
    )
  })

  it('measures the length in UTF-8 bytes, as the server does', () => {
    // 201 UTF-16 code units, but 401 bytes.
    expect(publicPathProblem(`/${'é'.repeat(200)}`)).toContain(
      `longer than ${MAX_PUBLIC_PATH_LEN} bytes`
    )
    // 128 bytes: well inside the limit.
    expect(publicPathProblem(`/${'é'.repeat(63)}`)).toBeNull()
  })

  it('refuses a control character anywhere in the path', () => {
    for (const path of ['/api/\u0001hook', '/api/hook\u007f', '/api/\u0085x']) {
      expect(publicPathProblem(path)).toContain('control character')
    }
  })

  it('refuses the namespace Temps answers itself, and only that', () => {
    for (const path of [
      '/__temps',
      '/__temps/preview/login',
      '/__temps/preview/logout',
      '/__temps/*',
    ]) {
      expect(publicPathProblem(path)).toContain('answered by Temps itself')
    }
    for (const path of [
      '/__tempsx/hook',
      '/api/__temps/hook',
      '/__temps-app/*',
    ]) {
      expect(publicPathProblem(path)).toBeNull()
    }
  })
})

describe('publicPortProblem', () => {
  it('takes any port when the sandbox declared none', () => {
    expect(publicPortProblem(4000, [], [])).toBeNull()
  })

  it('names the declared ports when the port is not one of them', () => {
    expect(publicPortProblem(4000, [3000, 8080], [])).toBe(
      'Port 4000 is not one this sandbox declared (3000, 8080)'
    )
    expect(publicPortProblem(3000, [3000, 8080], [])).toBeNull()
  })

  it('at the rule limit, still lets an existing port change its paths', () => {
    const full = Array.from({ length: MAX_PUBLIC_RULES }, (_, i) => 3000 + i)
    expect(publicPortProblem(3000, [], full)).toBeNull()
    expect(publicPortProblem(9999, [], full)).toContain(
      `At most ${MAX_PUBLIC_RULES} ports`
    )
  })
})

describe('previewAccessFallback', () => {
  it('names who can open the paths no rule covers', () => {
    expect(previewAccessFallback('public')).toBe('anyone with the link')
    expect(previewAccessFallback('password')).toBe('anyone with the password')
    expect(previewAccessFallback('temps_login')).toBe(
      'only you, signed in to Temps'
    )
  })
})

describe('parsePublicPaths', () => {
  it('splits on newlines and commas and trims', () => {
    expect(parsePublicPaths(' /api/hook \n/api/events/*, /other ')).toEqual({
      paths: ['/api/hook', '/api/events/*', '/other'],
      problem: null,
    })
  })

  it('treats empty text as the whole port', () => {
    expect(parsePublicPaths('   \n ')).toEqual({ paths: [], problem: null })
  })

  it('reports the first invalid path and the count bound', () => {
    expect(parsePublicPaths('/api/hook\n/api/*/x').problem).toContain(
      'last segment'
    )
    const many = Array.from(
      { length: MAX_PUBLIC_PATHS_PER_RULE + 1 },
      (_, i) => `/api/hook/${i}`
    ).join('\n')
    expect(parsePublicPaths(many).problem).toContain(
      `At most ${MAX_PUBLIC_PATHS_PER_RULE}`
    )
  })
})

describe('toPublicRuleBody', () => {
  it('omits paths entirely for a whole-port rule', () => {
    const body = toPublicRuleBody(8080, [])
    expect(body).toEqual({ port: 8080 })
    expect('paths' in body).toBe(false)
  })

  it('sends the paths when there are any', () => {
    expect(toPublicRuleBody(3000, ['/api/hook'])).toEqual({
      port: 3000,
      paths: ['/api/hook'],
    })
  })
})

describe('describePublicRule', () => {
  it('says every path for a whole-port rule', () => {
    expect(describePublicRule(null)).toBe('Every path')
    expect(describePublicRule(undefined)).toBe('Every path')
    expect(describePublicRule([])).toBe('Every path')
  })

  it('lists the paths otherwise', () => {
    expect(describePublicRule(['/api/hook', '/api/events/*'])).toBe(
      '/api/hook, /api/events/*'
    )
  })
})

describe('publicRuleFormSchema', () => {
  it('accepts a port with no paths', () => {
    expect(
      publicRuleFormSchema.safeParse({ port: '8080', paths: '' }).success
    ).toBe(true)
  })

  it('refuses a port outside 1 to 65535', () => {
    for (const port of ['0', '65536', '99999', 'abc', '']) {
      expect(publicRuleFormSchema.safeParse({ port, paths: '' }).success).toBe(
        false
      )
    }
  })

  it('puts a port problem on the port field', () => {
    const schema = makePublicRuleFormSchema({
      declaredPorts: [3000],
      rulePorts: [],
    })
    const result = schema.safeParse({ port: '4000', paths: '' })
    expect(result.success).toBe(false)
    if (!result.success) {
      expect(result.error.issues[0]?.path).toEqual(['port'])
      expect(result.error.issues[0]?.message).toContain('declared (3000)')
    }
    expect(schema.safeParse({ port: '3000', paths: '' }).success).toBe(true)
  })

  it('surfaces the path problem as the field message', () => {
    const result = publicRuleFormSchema.safeParse({
      port: '3000',
      paths: '/*',
    })
    expect(result.success).toBe(false)
    if (!result.success) {
      expect(result.error.issues[0]?.message).toContain('whole port')
    }
  })
})
