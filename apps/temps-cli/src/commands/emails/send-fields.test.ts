// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { registerEmailsCommands } from './index.js'
import { runWithApi } from '../../lib/mock-api.js'
import { mkdtemp, rm, truncate, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

const SEND = ['emails', 'send', '--to', 'a@example.com', '--subject', 'Hi', '--body', 'Hello', '--from', 'app@example.com', '--yes']

describe('emails send', () => {
  test('sends cc, bcc, reply-to, html and headers', async () => {
    const run = await runWithApi(
      registerEmailsCommands,
      [
        'emails', 'send', '--to', 'a@example.com', '--subject', 'Hi', '--body', 'Hello', '--from', 'app@example.com',
        '--cc', 'b@example.com', '--cc', 'c@example.com', '--bcc', 'd@example.com', '--reply-to', 'help@example.com',
        '--html', '<p>Hello</p>', '--headers', '{"X-Temps-Campaign":"spring"}', '--yes',
      ],
      { 'POST /emails': { id: 'e1' } },
    )
    expect(run.error).toBeUndefined()
    expect(run.bodies[0]?.body).toEqual({
      to: ['a@example.com'],
      subject: 'Hi',
      text: 'Hello',
      from: 'app@example.com',
      cc: ['b@example.com', 'c@example.com'],
      bcc: ['d@example.com'],
      reply_to: 'help@example.com',
      html: '<p>Hello</p>',
      headers: { 'X-Temps-Campaign': 'spring' },
    })
  })

  test('headers that are not JSON fail before any request', async () => {
    const run = await runWithApi(registerEmailsCommands, ['emails', 'send', '--to', 'a@example.com', '--subject', 'Hi', '--body', 'x', '--headers', 'X: y', '--yes'], {})
    expect(run.error?.message).toMatch(/--headers/)
    expect(run.requests).toEqual([])
  })

  test('sends the message ids of the conversation', async () => {
    const run = await runWithApi(
      registerEmailsCommands,
      [...SEND, '--in-reply-to', '<b@example.net>', '--references', '<a@example.net>', '--references', '<b@example.net>'],
      { 'POST /emails': { id: 'e1' } },
    )
    expect(run.error).toBeUndefined()
    expect(run.bodies[0]?.body).toMatchObject({
      in_reply_to: '<b@example.net>',
      references: ['<a@example.net>', '<b@example.net>'],
    })
  })

  test('attaches every file with its name and type', async () => {
    const dir = await mkdtemp(join(tmpdir(), 'temps-cli-attach-'))
    try {
      await writeFile(join(dir, 'report.pdf'), '%PDF')
      await writeFile(join(dir, 'data.unknown'), new Uint8Array([0, 255]))
      const run = await runWithApi(
        registerEmailsCommands,
        [...SEND, '--attach', join(dir, 'report.pdf'), '--attach', join(dir, 'data.unknown')],
        { 'POST /emails': { id: 'e1' } },
      )
      expect(run.error).toBeUndefined()
      expect((run.bodies[0]?.body as { attachments: unknown }).attachments).toEqual([
        { filename: 'report.pdf', content_type: 'application/pdf', content: 'JVBERg==' },
        { filename: 'data.unknown', content_type: 'application/octet-stream', content: 'AP8=' },
      ])
    } finally {
      await rm(dir, { recursive: true })
    }
  })

  test('a file that does not exist fails before any request', async () => {
    const run = await runWithApi(registerEmailsCommands, [...SEND, '--attach', '/no/such/file.pdf'], {})
    expect(run.error?.message).toMatch(/--attach: no such file/)
    expect(run.requests).toEqual([])
  })

  test('files that are too large together fail before any is sent', async () => {
    const dir = await mkdtemp(join(tmpdir(), 'temps-cli-attach-'))
    try {
      const paths = [join(dir, 'a.bin'), join(dir, 'b.bin')]
      for (const path of paths) {
        await writeFile(path, '')
        // Sparse: takes no space, and reading it would be the mistake.
        await truncate(path, 5 * 1024 * 1024)
      }
      const run = await runWithApi(registerEmailsCommands, [...SEND, '--attach', paths[0]!, '--attach', paths[1]!], {})
      expect(run.error?.message).toMatch(/b\.bin does not fit/)
      expect(run.requests).toEqual([])
    } finally {
      await rm(dir, { recursive: true })
    }
  })
})
