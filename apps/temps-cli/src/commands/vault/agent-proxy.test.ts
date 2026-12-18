// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import net from 'node:net'
import { authorize, forwardedHead, startLocalProxy } from './agent-proxy'

const PASSWORD = 'run-password'
const basic = (password: string) =>
  `Proxy-Authorization: Basic ${Buffer.from(`temps:${password}`).toString('base64')}`

describe('the local proxy head check', () => {
  test('passes a CONNECT with this run password', () => {
    const decision = authorize(
      `CONNECT api.example.com:443 HTTP/1.1\r\nHost: api.example.com:443\r\n${basic(PASSWORD)}\r\n\r\n`,
      PASSWORD,
    )
    expect(decision.status).toBe(0)
  })

  test('refuses plain HTTP, a wrong or missing password and two credentials', () => {
    const connect = (headers: string) =>
      `CONNECT api.example.com:443 HTTP/1.1\r\nHost: api.example.com:443\r\n${headers}\r\n`
    expect(authorize(`GET http://example.com/ HTTP/1.1\r\n${basic(PASSWORD)}\r\n\r\n`, PASSWORD).status).toBe(405)
    expect(authorize(connect(''), PASSWORD).status).toBe(407)
    expect(authorize(connect(`${basic('wrong')}\r\n`), PASSWORD).status).toBe(407)
    expect(authorize(connect(`Proxy-Authorization: Bearer ${PASSWORD}\r\n`), PASSWORD).status).toBe(407)
    expect(
      authorize(connect(`${basic(PASSWORD)}\r\n${basic(PASSWORD)}\r\n`), PASSWORD).status,
    ).toBe(407)
  })

  test('sends Temps the session token in place of the password', () => {
    const head = forwardedHead(
      [
        'CONNECT api.example.com:443 HTTP/1.1',
        'Host: api.example.com:443',
        basic(PASSWORD),
        'Proxy-Connection: keep-alive',
        'User-Agent: agent',
      ],
      'tvs_session',
    )
    expect(head).toBe(
      'CONNECT api.example.com:443 HTTP/1.1\r\nHost: api.example.com:443\r\nUser-Agent: agent\r\n' +
        'Proxy-Authorization: Bearer tvs_session\r\n\r\n',
    )
  })
})

async function exchange(port: number, request: string): Promise<string> {
  return new Promise((resolve, reject) => {
    const socket = net.connect(port, '127.0.0.1', () => socket.write(request))
    let reply = ''
    socket.on('data', (chunk) => {
      reply += chunk.toString()
    })
    socket.on('close', () => resolve(reply))
    socket.on('error', reject)
  })
}

describe('the local proxy', () => {
  test('listens on loopback only and answers refusals before relaying', async () => {
    const proxy = await startLocalProxy(() => undefined, PASSWORD)
    try {
      expect(proxy.url).toBe(`http://temps:${PASSWORD}@127.0.0.1:${proxy.port}`)
      const refused = await exchange(proxy.port, 'CONNECT a:443 HTTP/1.1\r\n\r\n')
      expect(refused).toStartWith('HTTP/1.1 407 Proxy Authentication Required\r\n')
      const plain = await exchange(proxy.port, `GET http://a/ HTTP/1.1\r\n${basic(PASSWORD)}\r\n\r\n`)
      expect(plain).toStartWith('HTTP/1.1 405')
      // A valid request after the session ended is not relayed anywhere.
      const ended = await exchange(proxy.port, `CONNECT a:443 HTTP/1.1\r\n${basic(PASSWORD)}\r\n\r\n`)
      expect(ended).toStartWith('HTTP/1.1 503')
    } finally {
      await proxy.close()
    }
  })
})
