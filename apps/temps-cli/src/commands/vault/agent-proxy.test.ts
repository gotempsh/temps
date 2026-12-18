// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterAll, describe, expect, test } from 'bun:test'
import { spawnSync } from 'node:child_process'
import { mkdtempSync, readFileSync, rmSync } from 'node:fs'
import net from 'node:net'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import tls from 'node:tls'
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

const SERVER_NAME = 'vault-agent-proxy.temps.invalid'
const scratch = mkdtempSync(join(tmpdir(), 'agent-proxy-test-'))
afterAll(() => rmSync(scratch, { recursive: true, force: true }))

/** A self-signed listener certificate, made per run: nothing is committed. */
function makeCertificate(): { cert: string; key: string } | undefined {
  const certPath = join(scratch, 'listener.pem')
  const keyPath = join(scratch, 'listener.key')
  const result = spawnSync('openssl', [
    'req', '-x509', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:prime256v1', '-nodes',
    '-keyout', keyPath, '-out', certPath, '-days', '1', '-subj', '/CN=Temps vault agent proxy',
    '-addext', `subjectAltName=DNS:${SERVER_NAME}`,
  ])
  if (result.status !== 0) return undefined
  return { cert: readFileSync(certPath, 'utf8'), key: readFileSync(keyPath, 'utf8') }
}
const certificate = makeCertificate()

describe('the relay', () => {
  test.skipIf(certificate === undefined)(
    'delivers the whole response when Temps closes the tunnel to a slow reader',
    async () => {
      const { cert, key } = certificate!
      const size = 16 * 1024 * 1024
      // Temps answers the CONNECT, sends a large body and closes at once.
      const temps = tls.createServer({ cert, key, minVersion: 'TLSv1.3' }, (socket) => {
        socket.once('data', () => {
          socket.write('HTTP/1.1 200 OK\r\n\r\n')
          socket.end(Buffer.alloc(size, 0x61))
        })
        socket.on('error', () => socket.destroy())
      })
      await new Promise<void>((resolve) => temps.listen(0, '127.0.0.1', resolve))
      const port = (temps.address() as net.AddressInfo).port
      const proxy = await startLocalProxy(
        () => ({ host: '127.0.0.1', port, serverName: SERVER_NAME, certificatePem: cert, token: 'tvs_test' }),
        PASSWORD,
      )
      // The loss depends on timing, so a few transfers make it show reliably.
      const transfer = () =>
        new Promise<number>((resolve, reject) => {
          const client = net.connect(proxy.port, '127.0.0.1', () => {
            client.write(`CONNECT api.example.com:443 HTTP/1.1\r\n${basic(PASSWORD)}\r\n\r\n`)
          })
          let bytes = 0
          let head = true
          client.on('data', (chunk: Buffer) => {
            let body = chunk
            if (head) {
              const text = chunk.toString('latin1')
              const end = text.indexOf('\r\n\r\n')
              if (end === -1) return
              head = false
              body = chunk.subarray(end + 4)
            }
            bytes += body.length
            // Read slower than Temps sends, so the end arrives with data queued.
            client.pause()
            setTimeout(() => client.resume(), 5)
          })
          client.on('close', () => resolve(bytes))
          client.on('error', reject)
        })
      try {
        for (let attempt = 0; attempt < 6; attempt += 1) {
          expect(await transfer()).toBe(size)
        }
      } finally {
        await proxy.close()
        temps.close()
      }
    },
    20_000,
  )
})
