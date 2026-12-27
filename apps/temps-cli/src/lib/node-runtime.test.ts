// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * The published CLI runs on Node, but it is developed and tested on Bun, where
 * a call that only Bun has works. These tests are what notices one.
 */

import { afterAll, beforeAll, describe, expect, test } from 'bun:test'
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join, relative } from 'node:path'
import ts from 'typescript'
import { buildPublishedCli, node, startCli } from './published-cli.js'

const root = join(import.meta.dir, '..', '..')
/** `temps plugin` refuses to run on Node, or starts itself again on Bun. */
const NEEDS_BUN = 'src/commands/plugin/'

test('the published code uses nothing that only Bun has', () => {
  const { config } = ts.readConfigFile(join(root, 'tsconfig.json'), ts.sys.readFile)
  const { options } = ts.convertCompilerOptionsFromJson(
    // Without the types of Bun, whatever only Bun has is an error.
    { ...config.compilerOptions, types: ['node'] },
    root,
  )
  // Everything the bundle is made of, and no test, is imported from here.
  const program = ts.createProgram([join(root, 'src/index.ts')], options)
  const files = program.getSourceFiles().map((file) => relative(root, file.fileName))
  expect(files.length).toBeGreaterThan(500)
  expect(files.filter((file) => file.startsWith('node_modules/bun-types/'))).toEqual([])

  const errors = ts
    .getPreEmitDiagnostics(program)
    .map(({ file, start, messageText }) => {
      const line = file && start !== undefined ? file.getLineAndCharacterOfPosition(start).line + 1 : 0
      return `${file ? relative(root, file.fileName) : ''}:${line} ${ts.flattenDiagnosticMessageText(messageText, ' ')}`
    })
  // The check is only worth something while it recognizes the calls that are allowed.
  expect(errors.some((error) => error.startsWith(NEEDS_BUN) && error.includes("'Bun'"))).toBe(true)
  expect(errors.filter((error) => !error.startsWith(NEEDS_BUN))).toEqual([])
}, 60_000)

describe.skipIf(!node)('the published CLI on Node', () => {
  const dir = mkdtempSync(join(tmpdir(), 'temps-node-'))
  const out = (name: string) => join(dir, 'new', name)
  function file(name: string, content: string): string {
    writeFileSync(join(dir, name), content)
    return join(dir, name)
  }
  let cli: string[]
  beforeAll(async () => {
    cli = await buildPublishedCli(dir)
  })
  afterAll(() => rmSync(dir, { recursive: true, force: true }))

  /** Run one command against its own server; what it printed and what it sent. */
  async function run(argv: string[], reply: (path: string) => unknown, stdin?: string) {
    const sent: { request: string; body: string }[] = []
    const server = Bun.serve({
      port: 0,
      async fetch(request) {
        const { pathname } = new URL(request.url)
        const body = await request.text()
        if (pathname.endsWith('/feature-maturity')) return Response.json({})
        sent.push({ request: `${request.method} ${pathname}`, body })
        const answer = reply(pathname)
        return typeof answer === 'string' ? new Response(answer) : Response.json(answer)
      },
    })
    try {
      const child = startCli(cli, argv, { dir, url: `http://127.0.0.1:${server.port}`, stdin })
      const [stdout, stderr, code] = await Promise.all([
        new Response(child.stdout as ReadableStream).text(),
        new Response(child.stderr).text(),
        child.exited,
      ])
      return { code, stdout, stderr, sent }
    } finally {
      await server.stop(true)
    }
  }

  const text = 'grüße\n'
  const document = '{"name":"grüße"}'
  const rules = '[{"conditions":[],"value":true}]'
  /** The project, the flag and the environment, whichever is asked for. */
  const flag = (path: string) =>
    path.endsWith('/environments') ? [{ id: 2, name: 'production', slug: 'production' }] : { id: 7, slug: 'p', key: 'k' }
  const rule = { id: 1, name: 'grüße', expression: 'true', action: { type: 'block' }, position: 1 }

  /** What to run, what the server answers, and what has to reach it. */
  const sends: { argv: () => string[]; stdin?: string; reply?: (path: string) => unknown; request: string; body: string }[] = [
    {
      argv: () => ['blob', 'put', file('put.txt', text), '-p', '7'],
      request: 'POST /api/blob',
      body: text,
    },
    {
      argv: () => ['logs', 'ingest', '--input', file('lines.ndjson', document)],
      request: 'POST /api/logs/ingest',
      body: document,
    },
    {
      argv: () => ['logs', 'ingest', '--input', '-'],
      stdin: document,
      request: 'POST /api/logs/ingest',
      body: document,
    },
    {
      argv: () => ['ai', 'gateway', 'upload-file', '--file', file('batch.jsonl', text), '--purpose', 'batch'],
      request: 'POST /api/ai/v1/files',
      body: `filename="batch.jsonl"\r\nContent-Type: application/octet-stream\r\n\r\n${text}`,
    },
    {
      argv: () => ['ai', 'chat', 'upload-user-conversation-attachment', 'c1', '--file', file('note.txt', text)],
      request: 'POST /api/ai/conversations/c1/attachments',
      body: `filename="note.txt"\r\nContent-Type: text/plain;charset=utf-8\r\n\r\n${text}`,
    },
    {
      argv: () => ['ai', 'chat', 'upload-user-conversation-attachment', 'c1', '--file', '-'],
      stdin: text,
      request: 'POST /api/ai/conversations/c1/attachments',
      body: text,
    },
    {
      argv: () => ['ai', 'chat', 'upload', 'c1', file('chat.txt', text)],
      reply: () => ({ upload_id: 'u1', chunk_bytes: 1024, received_bytes: Buffer.byteLength(text) }),
      request: 'POST /api/ai/conversations/c1/attachment-uploads',
      body: '"mime_type":"text/plain;charset=utf-8"',
    },
    {
      argv: () => ['ai', 'chat', 'upload', 'c1', file('chat.zip', text)],
      reply: () => ({ upload_id: 'u1', chunk_bytes: 1024, received_bytes: Buffer.byteLength(text) }),
      request: 'POST /api/ai/conversations/c1/attachment-uploads',
      body: '"mime_type":"application/zip"',
    },
    {
      argv: () => ['ai', 'chat', 'upload', 'c1', file('chunk.txt', text)],
      reply: () => ({ upload_id: 'u1', chunk_bytes: 1024, received_bytes: Buffer.byteLength(text) }),
      request: 'PUT /api/ai/conversations/c1/attachment-uploads/u1/chunk',
      body: text,
    },
    {
      argv: () => ['flags', 'rules', 'set', 'k', `@${file('targeting.json', rules)}`, '-p', '7', '-e', 'production'],
      reply: flag,
      request: 'PUT /api/projects/7/flags/k/environments/2/rules',
      body: rules,
    },
    {
      argv: () => ['errors', 'ownership', 'set', '--project-id', '7', '--file', file('rules', 'src/** 3\n')],
      reply: () => ({ data: [] }),
      request: 'PUT /api/projects/7/error-ownership-rules',
      body: '{"pattern":"src/**","owner_user_id":3}',
    },
    {
      argv: () => ['errors', 'ownership', 'set', '--project-id', '7', '--file', '-'],
      stdin: 'src/** 3\n',
      reply: () => ({ data: [] }),
      request: 'PUT /api/projects/7/error-ownership-rules',
      body: '{"pattern":"src/**","owner_user_id":3}',
    },
    {
      argv: () => ['edge-rules', 'create', '--project-id', '7', '--file', file('rule.json', JSON.stringify(rule))],
      reply: () => rule,
      request: 'POST /api/projects/7/edge-rules',
      body: '"name":"grüße"',
    },
    {
      argv: () => [
        ...['monitors', 'add-target', '--project-id', '7', '--kind', 'http', '--target', 'https://example.com', '-n', 'm'],
        ...['--header-file', file('headers', 'X-One: 1\n'), '--body-file', file('body', text)],
      ],
      request: 'POST /api/projects/7/monitors/targets',
      body: '"request":{"headers":[{"name":"X-One","value":"1"}],"body":"grüße\\n"}',
    },
    {
      argv: () => ['analytics', 'enrich', 'v', '--file', file('visitor.json', document)],
      reply: () => ({ success: true, message: '', visitor_id: 'v' }),
      request: 'PUT /api/analytics/visitors/v/enrich',
      body: document,
    },
    {
      argv: () => ['settings', 'oidc', 'update-provider', '4', '--client-secret-file', file('secret', 'grüße\n')],
      request: 'PATCH /api/admin/oidc/providers/4',
      body: '{"client_secret":"grüße"}',
    },
    {
      argv: () => ['settings', 'oidc', 'update-provider', '4', '--from-file', file('provider.json', document)],
      request: 'PATCH /api/admin/oidc/providers/4',
      body: document,
    },
  ]

  test('sends the files and the input it is given', async () => {
    await Promise.all(
      sends.map(async ({ argv, stdin, reply = () => ({}), request, body }) => {
        const args = argv()
        const { code, stderr, sent } = await run(args, reply, stdin)
        const match = sent.find((one) => one.request === request)
        expect({ args, code, stderr: code ? stderr : '', sent: match?.body ?? sent }).toEqual({
          args,
          code: 0,
          stderr: '',
          sent: expect.stringContaining(body),
        })
      }),
    )
  }, 60_000)

  const saves: { argv: () => string[]; reply: unknown; saved: string }[] = [
    {
      argv: () => ['status-pages', 'subscribers', 'export', '--id', '3', '-o', out('subscribers.csv')],
      reply: text,
      saved: text,
    },
    {
      argv: () => ['edge-rules', 'export', '--project-id', '7', '--output', out('rules.json')],
      reply: { rules: [rule] },
      saved: '"name": "grüße"',
    },
    {
      argv: () => [
        ...['errors', 'attachments', 'download', '--project-id', '7', '--attachment-id', '3'],
        ...['--force', '-o', out('attachment')],
      ],
      reply: text,
      saved: text,
    },
  ]

  test('saves what it is told to save, in a directory that is not there yet', async () => {
    await Promise.all(
      saves.map(async ({ argv, reply, saved }) => {
        const args = argv()
        const { code, stderr } = await run(args, () => reply)
        const path = args[args.length - 1]!
        const content = existsSync(path) ? readFileSync(path, 'utf8') : undefined
        expect({ args, code, stderr: code ? stderr : '', content }).toEqual({
          args,
          code: 0,
          stderr: '',
          content: expect.stringContaining(saved),
        })
      }),
    )
  }, 60_000)

  test('names the file that is not there', async () => {
    const missing = join(dir, 'missing')
    await Promise.all(
      [
        ['blob', 'put', missing, '-p', '7'],
        ['logs', 'ingest', '--input', missing],
        ['ai', 'chat', 'upload', 'c1', missing],
        ['ai', 'chat', 'upload-user-conversation-attachment', 'c1', '--file', missing],
        ['errors', 'ownership', 'set', '--project-id', '7', '--file', missing],
        ['edge-rules', 'apply', '--project-id', '7', '--file', missing],
        ['flags', 'rules', 'set', 'k', `@${missing}`, '-p', '7', '-e', 'production'],
        ['settings', 'oidc', 'update-provider', '4', '--client-secret-file', missing],
        ['settings', 'oidc', 'update-provider', '4', '--from-file', missing],
      ].map(async (args) => {
        const { code, stderr, sent } = await run(args, flag)
        expect({ args, code, stderr, changes: sent.filter(({ request }) => !request.startsWith('GET')) }).toEqual({
          args,
          code: 1,
          stderr: expect.stringContaining(missing),
          changes: [],
        })
      }),
    )
  }, 60_000)

  test('reads the YAML of a template', async () => {
    const template = file('template.yaml', 'name: [grüße]\nunknown_key: 1\n')
    const { code, stdout } = await run(['templates', 'validate', template], () => ({}))
    expect(code).toBe(1)
    expect(stdout).not.toContain('Bun')
    expect(stdout).not.toContain('Invalid YAML')
  }, 60_000)

  test('waits for a test message to arrive', async () => {
    const probe = { id: 'p1', recipient: 'r@example.com', detail: '', latency_ms: null }
    const { code, stdout, sent } = await run(['email-inbound', 'domains', 'test', '--id', '4'], (path) => ({
      ...probe,
      state: path.endsWith('/p1') ? 'received' : 'waiting',
    }))
    expect({ code, requests: sent.length }).toEqual({ code: 0, requests: 2 })
    expect(stdout).toContain('reached Temps')
  }, 60_000)

  test('says that a plugin command needs Bun', async () => {
    const { code, stderr } = await run(['plugin', 'init', 'example', '--name', 'example'], () => ({}))
    expect(code).toBe(1)
    expect(stderr).toContain('Plugin commands require Bun')
  }, 60_000)
})
