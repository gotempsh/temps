// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { registerEmailsCommands } from './index.js'
import { runWithApi } from '../../lib/mock-api.js'
import { mkdtemp, rm, truncate, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { stripVTControlCharacters } from 'node:util'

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
      { 'POST /emails': { id: 'e1', status: 'sent' } },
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
      { 'POST /emails': { id: 'e1', status: 'sent' } },
    )
    expect(run.error).toBeUndefined()
    expect(run.bodies[0]?.body).toMatchObject({
      in_reply_to: '<b@example.net>',
      references: ['<a@example.net>', '<b@example.net>'],
    })
  })

  test('says it was sent only when it was', async () => {
    const send = (status: string) => runWithApi(registerEmailsCommands, SEND, { 'POST /emails': { id: 'e1', status } })

    const sent = await send('sent')
    expect(sent.exitCode).toBe(0)
    expect(sent.stdout).toContain('Email sent successfully')

    // Recorded, but the provider refused it or there is none.
    const captured = await send('captured')
    expect(captured.exitCode).toBe(1)
    expect(captured.stdout).not.toContain('sent successfully')
    expect(captured.stderr).toContain('was not delivered')
    expect(captured.stderr).toContain('temps emails show --id e1')

    // Not a failure to retry blindly: it may have arrived.
    const unknown = await send('delivery_unknown')
    expect(unknown.exitCode).toBe(3)
    expect(unknown.stdout).not.toContain('sent successfully')
    expect(unknown.stderr).toContain('may not have been delivered')
  })

  test('attaches every file with its name and type', async () => {
    const dir = await mkdtemp(join(tmpdir(), 'temps-cli-attach-'))
    try {
      await writeFile(join(dir, 'report.pdf'), '%PDF')
      await writeFile(join(dir, 'data.unknown'), new Uint8Array([0, 255]))
      const run = await runWithApi(
        registerEmailsCommands,
        [...SEND, '--attach', join(dir, 'report.pdf'), '--attach', join(dir, 'data.unknown')],
        { 'POST /emails': { id: 'e1', status: 'sent' } },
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

  test('a file that fits only without the rest of the email is not sent', async () => {
    const dir = await mkdtemp(join(tmpdir(), 'temps-cli-attach-'))
    try {
      const path = join(dir, 'a.bin')
      await writeFile(path, '')
      // Exactly 10 MB as base64.
      await truncate(path, 7.5 * 1024 * 1024)
      const run = await runWithApi(registerEmailsCommands, [...SEND, '--attach', path], {})
      expect(run.error?.message).toMatch(/The email is too large/)
      expect(run.requests).toEqual([])
    } finally {
      await rm(dir, { recursive: true })
    }
  })

  test.skipIf(process.platform === 'win32')('a pipe is read only as far as it could fit', async () => {
    // Never ends: reading all of it would hang.
    const run = await runWithApi(registerEmailsCommands, [...SEND, '--attach', '/dev/zero'], {})
    expect(run.error?.message).toMatch(/zero does not fit/)
    expect(run.requests).toEqual([])
  })
})

describe('emails show', () => {
  const email = {
    id: 'e1',
    from_address: 'app@example.com',
    to_addresses: ['a@example.com'],
    subject: 'Hi',
    status: 'sent',
    created_at: '2026-01-02T03:04:05Z',
    track_opens: false,
    track_clicks: false,
    open_count: 0,
    click_count: 0,
  }

  test('lists the ids it answers and its files, without control characters', async () => {
    const run = await runWithApi(registerEmailsCommands, ['emails', 'show', '--id', 'e1'], {
      'GET /emails/e1': {
        ...email,
        in_reply_to: '<b@example.net>',
        references: ['<a@example.net>', '<b@example.net>'],
        attachments: [
          { filename: 'report\x1b[2J.pdf', content_type: 'application/pdf', size_bytes: 12345 },
          { filename: 'logo.png', content_type: 'image/png', content_id: 'logo', size_bytes: 5 },
        ],
      },
    })
    expect(run.error).toBeUndefined()
    const lines = run.stdout.split('\n').map((line) => stripVTControlCharacters(line).trim())
    expect(lines.find((line) => line.startsWith('In Reply To'))).toEndWith('<b@example.net>')
    expect(lines.find((line) => line.startsWith('References'))).toEndWith('<a@example.net> <b@example.net>')
    const files = lines.filter((line) => line.startsWith('Attachment'))
    expect(files).toHaveLength(2)
    expect(files[0]).toEndWith('report[2J.pdf (application/pdf, 12,345 bytes)')
    expect(files[1]).toEndWith('logo.png (image/png, 5 bytes)')
    expect(run.stdout).not.toContain('\x1b[2J')
  })

  test('leaves those lines out of an email that has neither', async () => {
    const run = await runWithApi(registerEmailsCommands, ['emails', 'show', '--id', 'e1'], {
      'GET /emails/e1': { ...email, in_reply_to: null, references: null, attachments: [] },
    })
    expect(run.error).toBeUndefined()
    expect(run.stdout).toContain('Subject')
    expect(run.stdout).not.toMatch(/In Reply To|References|Attachment/)
  })
})
