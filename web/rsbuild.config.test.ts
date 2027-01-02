// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, it } from 'bun:test'
import { readFileSync } from 'node:fs'

import config, {
  changelogPath,
  consoleSocketProxy,
  deriveConsoleTarget,
  devServerCors,
  fontLicence,
  htmlTemplatePath,
  isApiHttpRequest,
  isApiWebSocket,
  isLocalTarget,
  isMcpPath,
  isWebSocketUpgrade,
  loadReleaseNotes,
  rewriteDevServerOrigin,
} from './rsbuild.config'
import { BUNDLED_RELEASE_LIMIT } from './src/lib/whats-new/changelog'

describe('deriveConsoleTarget', () => {
  it('keeps a non-zero dev slot on its matching Console listener', () => {
    expect(deriveConsoleTarget('http://localhost:8220')).toBe(
      'http://localhost:8221'
    )
  })

  it('preserves the slot-zero default', () => {
    expect(deriveConsoleTarget('http://localhost:8080')).toBe(
      'http://localhost:8081'
    )
  })
})

describe('MCP proxy routing', () => {
  it('forwards the root MCP endpoint, which lives outside /api', () => {
    for (const path of ['/mcp', '/mcp/tools']) {
      expect(isMcpPath(path)).toBe(true)
    }
  })

  it('leaves console pages that only start with mcp to the console', () => {
    for (const path of ['/mcp-servers', '/mcp-servers/github', '/mcpx', '/']) {
      expect(isMcpPath(path)).toBe(false)
    }
  })
})

describe('API proxy routing', () => {
  const upgrade = { headers: { upgrade: 'websocket', connection: 'Upgrade' } }
  const plain = { headers: {} }

  it('sends every API WebSocket to the Console listener, not only chat', () => {
    for (const path of [
      '/api/projects/1/deployments/2/jobs/build/logs/tail',
      '/api/projects/1/environments/2/containers/abc/logs',
      '/api/projects/1/ai/conversations/xyz/stream',
    ]) {
      expect(isApiWebSocket(path, upgrade)).toBe(true)
      expect(isApiHttpRequest(path, upgrade)).toBe(false)
    }
  })

  it('keeps ordinary API requests on the API listener', () => {
    const path = '/api/projects/1/deployments/2/jobs/build/logs'
    expect(isApiHttpRequest(path, plain)).toBe(true)
    expect(isApiWebSocket(path, plain)).toBe(false)
  })

  it('matches the Upgrade header case-insensitively', () => {
    expect(isWebSocketUpgrade({ headers: { upgrade: 'WebSocket' } })).toBe(true)
    expect(isWebSocketUpgrade({ headers: { upgrade: ['websocket'] } })).toBe(
      true
    )
    expect(isWebSocketUpgrade({ headers: { upgrade: 'h2c' } })).toBe(false)
  })

  it('leaves non-API sockets such as dev-server HMR alone', () => {
    expect(isApiWebSocket('/rsbuild-hmr', upgrade)).toBe(false)
    expect(isApiHttpRequest('/apiary', plain)).toBe(false)
  })
})

describe('isLocalTarget', () => {
  it('keeps the browser Host only for a listener on this machine', () => {
    expect(isLocalTarget('http://localhost:8081')).toBe(true)
    expect(isLocalTarget('http://127.0.0.1:8081')).toBe(true)
    expect(isLocalTarget('http://[::1]:8081')).toBe(true)
  })

  it('treats anything else as a remote instance that routes by Host', () => {
    expect(isLocalTarget('https://console.example.test')).toBe(false)
    expect(isLocalTarget('https://localhost.example.test')).toBe(false)
    expect(isLocalTarget('https://127.example.test')).toBe(false)
  })
})

describe('rewriteDevServerOrigin', () => {
  const dev = 'http://127.0.0.1:5173'
  const target = 'http://127.0.0.1:8080'

  it('maps the dev server Origin and Referer onto the API target', () => {
    expect(rewriteDevServerOrigin(dev, dev, target)).toBe(target)
    expect(rewriteDevServerOrigin(`${dev}/email/domains/4`, dev, target)).toBe(
      `${target}/email/domains/4`
    )
  })

  it('leaves foreign and look-alike origins untouched', () => {
    expect(
      rewriteDevServerOrigin('https://attacker.example', dev, target)
    ).toBeUndefined()
    expect(
      rewriteDevServerOrigin(`${dev}.attacker.example`, dev, target)
    ).toBeUndefined()
    expect(rewriteDevServerOrigin(undefined, dev, target)).toBeUndefined()
  })
})

describe('HTML shell', () => {
  const template = readFileSync(htmlTemplatePath, 'utf8')

  it('declares the document language on <html>', () => {
    expect(template).toMatch(/<html[^>]*\slang="en"/)
  })

  it('declares both colour schemes so the browser never recolours a theme', () => {
    expect(template).toContain(
      '<meta name="color-scheme" content="light dark" />'
    )
  })

  it('opts out of Dark Reader-style extensions that invert the dark theme', () => {
    expect(template).toContain('<meta name="darkreader-lock" />')
  })

  it('keeps the mount point Rsbuild renders the app into', () => {
    expect(template).toContain('<div id="<%= mountId %>"></div>')
  })
})

describe('consoleSocketProxy', () => {
  const socketHeaders = (target: string, origin?: string) => {
    const set: Record<string, string> = {}
    consoleSocketProxy(target).on.proxyReqWs(
      { setHeader: (name, value) => (set[name] = value) },
      { headers: { origin, host: 'localhost:3000' } }
    )
    return set
  }

  it('sends a remote instance its own Host and, to match, its own Origin', () => {
    const target = 'https://console.example.test'
    expect(consoleSocketProxy(target).changeOrigin).toBe(true)
    expect(socketHeaders(target, 'http://localhost:3000')).toEqual({
      origin: 'https://console.example.test',
    })
  })

  it('leaves Host and Origin as the browser sent them for a local listener', () => {
    const target = 'http://localhost:8081'
    expect(consoleSocketProxy(target).changeOrigin).toBe(false)
    expect(socketHeaders(target, 'http://localhost:3000')).toEqual({})
  })

  it('never turns a foreign Origin into the target, so the guard still refuses it', () => {
    const target = 'https://console.example.test'
    expect(socketHeaders(target, 'https://other.example.test')).toEqual({})
    expect(socketHeaders(target, undefined)).toEqual({})
  })
})

describe('dev server cross-origin rules', () => {
  it('passes a preflight on to the API instead of answering it', () => {
    // A plugin page's origin is `null`: the dev server allows local origins
    // only, so an answer of its own refused the page's calls to its plugin.
    expect(devServerCors.preflightContinue).toBe(true)
    expect(devServerCors.origin.test('null')).toBe(false)
    expect(config.server?.cors).toBe(devServerCors)
  })

  it('still allows the console itself on a local address', () => {
    for (const origin of ['http://localhost:3000', 'http://127.0.0.1:3000']) {
      expect(devServerCors.origin.test(origin)).toBe(true)
    }
    expect(devServerCors.origin.test('https://example.test')).toBe(false)
  })
})

describe("release notes bundled for What's new", () => {
  const notes = loadReleaseNotes(changelogPath)

  it("reads the repository's changelog, newest release first", () => {
    // The first dated release heading of the file is the newest release.
    const newest = /^## \[v?([^\]]+)\] - \d{4}-\d{2}-\d{2}/m.exec(
      readFileSync(changelogPath, 'utf8')
    )?.[1]
    expect(newest).toBeDefined()
    expect(notes[0]?.version).toBe(newest)
    expect(notes.length).toBeGreaterThan(0)
    expect(notes.length).toBeLessThanOrEqual(BUNDLED_RELEASE_LIMIT)
    for (const release of notes) {
      expect(Object.values(release.changes).flat().length).toBeGreaterThan(0)
    }
  })

  it('hands the console the notes and, apart from them, the newest version', () => {
    const define = config.source?.define as Record<string, string>
    expect(JSON.parse(define['import.meta.env.TEMPS_RELEASE_NOTES'])).toEqual(
      notes
    )
    expect(
      JSON.parse(define['import.meta.env.TEMPS_RELEASE_NOTES_VERSION'])
    ).toBe(notes[0].version)
  })

  it('builds without notes when the changelog is not there', () => {
    const warn = console.warn
    const warnings: unknown[][] = []
    console.warn = (...args: unknown[]) => {
      warnings.push(args)
    }
    try {
      expect(loadReleaseNotes(`${changelogPath}.missing`)).toEqual([])
    } finally {
      console.warn = warn
    }
    expect(String(warnings[0]?.[0])).toContain('built without release notes')
  })

  it('stops the build on a changelog it cannot read', () => {
    // A directory is there and is not a file: not the "absent" case.
    expect(() => loadReleaseNotes(import.meta.dirname)).toThrow()
  })
})

describe('Font licence', () => {
  it('ships in the built console next to the fonts it covers', () => {
    expect(config.output?.copy).toContainEqual(fontLicence)
    // Rsbuild emits fonts under static/font; the licence goes with them.
    expect(fontLicence.to).toMatch(/^static\/font\//)
    expect(readFileSync(fontLicence.from, 'utf8')).toContain(
      'SIL Open Font License'
    )
  })
})
