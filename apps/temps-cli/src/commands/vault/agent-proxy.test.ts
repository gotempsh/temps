// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterAll, describe, expect, test } from 'bun:test'
import { spawnSync } from 'node:child_process'
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import net from 'node:net'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { pathToFileURL } from 'node:url'
import tls from 'node:tls'
import { HANDSHAKE_HOLD_MS, Slots, authorize, forwardedHead, startLocalProxy } from './agent-proxy'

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

describe('the relay connect', () => {
  test.skipIf(certificate === undefined)(
    'tries again when Temps closes a connection before the handshake',
    async () => {
      const { cert, key } = certificate!
      // Temps has no place for the first two connections (a burst from one
      // address) and closes them at once; the third is served.
      let refused = 0
      const temps = tls.createServer({ cert, key, minVersion: 'TLSv1.3' }, (socket) => {
        socket.once('data', () => socket.end('HTTP/1.1 200 OK\r\n\r\n'))
        socket.on('error', () => socket.destroy())
      })
      temps.on('connection', (raw: net.Socket) => {
        if (refused < 2) {
          refused += 1
          raw.destroy()
        }
      })
      await new Promise<void>((resolve) => temps.listen(0, '127.0.0.1', resolve))
      const port = (temps.address() as net.AddressInfo).port
      const proxy = await startLocalProxy(
        () => ({ host: '127.0.0.1', port, serverName: SERVER_NAME, certificatePem: cert, token: 'tvs_test' }),
        PASSWORD,
      )
      try {
        const reply = await new Promise<string>((resolve, reject) => {
          const client = net.connect(proxy.port, '127.0.0.1', () => {
            client.write(`CONNECT api.example.com:443 HTTP/1.1\r\n${basic(PASSWORD)}\r\n\r\n`)
          })
          let text = ''
          client.on('data', (chunk: Buffer) => {
            text += chunk.toString('latin1')
          })
          client.on('close', () => resolve(text))
          client.on('error', reject)
        })
        expect(refused).toBe(2)
        expect(reply.startsWith('HTTP/1.1 200')).toBe(true)
      } finally {
        await proxy.close()
        temps.close()
      }
    },
    10_000,
  )
})

describe('the handshake queue', () => {
  test('gives up on a wait past its deadline and never starts it later', async () => {
    const slots = new Slots(1)
    const events: string[] = []
    slots.acquire(() => events.push('first'), 50, () => events.push('first expired'))
    slots.acquire(() => events.push('second'), 50, () => events.push('second expired'))
    slots.acquire(() => events.push('third'), 1_000, () => events.push('third expired'))
    await new Promise((resolve) => setTimeout(resolve, 100))
    // The third has not reached its deadline; a freed place goes to it.
    slots.release()
    expect(events).toEqual(['first', 'second expired', 'third'])
    // The place it gave back is free again, not owed to the expired wait.
    slots.release()
    slots.acquire(() => events.push('fourth'), 50, () => events.push('fourth expired'))
    expect(events).toEqual(['first', 'second expired', 'third', 'fourth'])
  })

  test.skipIf(certificate === undefined)(
    'does not hold back a request behind tunnels whose reply waits on DNS',
    async () => {
      const { cert, key } = certificate!
      // Temps answers a CONNECT to a host with no rule once DNS resolves;
      // here the first 8 take 3 s, any later one is answered at once.
      let accepted = 0
      let ninthAt: number | undefined
      const started = Date.now()
      const temps = tls.createServer({ cert, key, minVersion: 'TLSv1.3' }, (socket) => {
        socket.once('data', () => {
          accepted += 1
          if (accepted <= 8) {
            setTimeout(() => socket.end('HTTP/1.1 200 OK\r\n\r\n'), 3_000)
          } else {
            ninthAt ??= Date.now() - started
            socket.end('HTTP/1.1 200 OK\r\n\r\n')
          }
        })
        socket.on('error', () => socket.destroy())
      })
      await new Promise<void>((resolve) => temps.listen(0, '127.0.0.1', resolve))
      const port = (temps.address() as net.AddressInfo).port
      const proxy = await startLocalProxy(
        () => ({ host: '127.0.0.1', port, serverName: SERVER_NAME, certificatePem: cert, token: 'tvs_test' }),
        PASSWORD,
      )
      const tunnel = () =>
        new Promise<string>((resolve, reject) => {
          const client = net.connect(proxy.port, '127.0.0.1', () => {
            client.write(`CONNECT api.example.com:443 HTTP/1.1\r\n${basic(PASSWORD)}\r\n\r\n`)
          })
          let text = ''
          client.on('data', (chunk: Buffer) => {
            text += chunk.toString('latin1')
          })
          client.on('close', () => resolve(text.split('\r\n')[0] ?? ''))
          client.on('error', reject)
        })
      try {
        const slow = Array.from({ length: 8 }, tunnel)
        await new Promise((resolve) => setTimeout(resolve, 200))
        const ninth = await tunnel()
        expect(ninth).toBe('HTTP/1.1 200 OK')
        expect(ninthAt).toBeLessThan(HANDSHAKE_HOLD_MS + 1_000)
        await Promise.all(slow)
      } finally {
        await proxy.close()
        temps.close()
      }
    },
    10_000,
  )
})

describe('a burst of parallel requests', () => {
  test.skipIf(certificate === undefined)(
    'all get through a listener that keeps 8 unauthorized places per address',
    async () => {
      const { cert, key } = certificate!
      // Like Temps: at most 8 connections not yet authorized, any more is
      // closed at accept; a place is freed once the head is answered.
      let pending = 0
      let closedAtAccept = 0
      const counted = new WeakSet<net.Socket>()
      const free = (raw: net.Socket) => {
        if (counted.delete(raw)) pending -= 1
      }
      const temps = tls.createServer({ cert, key, minVersion: 'TLSv1.3' }, (socket) => {
        socket.once('data', () => {
          setTimeout(() => {
            free((socket as unknown as { _parent?: net.Socket })._parent ?? socket)
            socket.end('HTTP/1.1 200 OK\r\n\r\n')
          }, 150)
        })
        socket.on('error', () => socket.destroy())
      })
      temps.on('connection', (raw: net.Socket) => {
        if (pending >= 8) {
          closedAtAccept += 1
          raw.destroy()
          return
        }
        pending += 1
        counted.add(raw)
        raw.once('close', () => free(raw))
      })
      await new Promise<void>((resolve) => temps.listen(0, '127.0.0.1', resolve))
      const port = (temps.address() as net.AddressInfo).port
      const proxy = await startLocalProxy(
        () => ({ host: '127.0.0.1', port, serverName: SERVER_NAME, certificatePem: cert, token: 'tvs_test' }),
        PASSWORD,
      )
      const tunnel = () =>
        new Promise<string>((resolve, reject) => {
          const client = net.connect(proxy.port, '127.0.0.1', () => {
            client.write(`CONNECT api.example.com:443 HTTP/1.1\r\n${basic(PASSWORD)}\r\n\r\n`)
          })
          let text = ''
          client.on('data', (chunk: Buffer) => {
            text += chunk.toString('latin1')
          })
          client.on('close', () => resolve(text.split('\r\n')[0] ?? ''))
          client.on('error', reject)
        })
      try {
        const replies = await Promise.all(Array.from({ length: 40 }, tunnel))
        expect(replies.filter((line) => !line.startsWith('HTTP/1.1 200'))).toEqual([])
        expect(closedAtAccept).toBe(0)
      } finally {
        await proxy.close()
        temps.close()
      }
    },
    20_000,
  )
})

/** Node runs the published CLI; it loads this TypeScript module directly. */
const node = spawnSync('node', ['-e', 'process.exit(0)']).status === 0 ? 'node' : undefined

describe('the relay under Node', () => {
  test.skipIf(certificate === undefined || node === undefined)(
    'closes the agent side of a tunnel Temps ended, once the agent closes too',
    () => {
      const { cert, key } = certificate!
      writeFileSync(join(scratch, 'node.pem'), cert)
      writeFileSync(join(scratch, 'node.key'), key)
      const script = join(scratch, 'linger.mjs')
      writeFileSync(
        script,
        `
import net from 'node:net'
import tls from 'node:tls'
import { readFileSync } from 'node:fs'
const { startLocalProxy } = await import(${JSON.stringify(pathToFileURL(join(import.meta.dir, 'agent-proxy.ts')).href)})
const cert = readFileSync(${JSON.stringify(join(scratch, 'node.pem'))}, 'utf8')
const key = readFileSync(${JSON.stringify(join(scratch, 'node.key'))}, 'utf8')
// Temps answers the CONNECT and ends the tunnel cleanly.
const temps = tls.createServer({ cert, key, minVersion: 'TLSv1.3' }, (socket) => {
  socket.once('data', () => socket.end('HTTP/1.1 200 OK\\r\\n\\r\\n'))
  socket.on('error', () => socket.destroy())
})
await new Promise((resolve) => temps.listen(0, '127.0.0.1', resolve))
const port = temps.address().port
const proxy = await startLocalProxy(
  () => ({ host: '127.0.0.1', port, serverName: ${JSON.stringify(SERVER_NAME)}, certificatePem: cert, token: 'tvs_test' }),
  ${JSON.stringify(PASSWORD)},
)
const auth = 'Basic ' + Buffer.from('temps:${PASSWORD}').toString('base64')
// The agent sees the end, still sends something (as a TLS close_notify
// would), then closes its side.
const tunnel = () => new Promise((resolve, reject) => {
  const client = net.connect({ port: proxy.port, host: '127.0.0.1', allowHalfOpen: true }, () => {
    client.write('CONNECT api.example.com:443 HTTP/1.1\\r\\nProxy-Authorization: ' + auth + '\\r\\n\\r\\n')
  })
  client.on('data', () => {})
  client.on('end', () => client.end(Buffer.alloc(31, 0x15)))
  client.on('close', resolve)
  client.on('error', reject)
})
for (let i = 0; i < 10; i += 1) await tunnel()
await new Promise((resolve) => setTimeout(resolve, 1000))
console.log(JSON.stringify({ open: proxy.connections() }))
await proxy.close()
temps.close()
`,
      )
      const run = spawnSync(node!, [script], { encoding: 'utf8', timeout: 15_000 })
      expect(run.status, run.stderr).toBe(0)
      const result = JSON.parse(run.stdout.trim().split('\n').pop() ?? '{}') as { open: number }
      expect(result.open).toBe(0)
    },
    20_000,
  )
})
