// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, describe, expect, test } from 'bun:test'
import { createServer } from 'node:http'
import type { AddressInfo } from 'node:net'
import { WebSocketServer, type WebSocket as ServerSocket } from 'ws'

import { encodeFrame, encodeOutputFrame, FRAME_EXIT, FRAME_STDERR, FRAME_STDIN_EOF, FRAME_STDOUT } from './pipe.js'
import { DetachDetector, outputLimits, runAgentSession, type SessionOptions, type SessionResult } from './session.js'
import { READY_MARKER } from './workspace.js'

/**
 * A stand-in for the terminal endpoint that plays a script once the env frame
 * arrives, or at once for a session that announced none.
 */
function fakeTerminal(script: (ws: ServerSocket) => void): Promise<{ url: string; close: () => void }> {
  return new Promise((resolve) => {
    const wss = new WebSocketServer({ port: 0, host: '127.0.0.1' }, () => {
      const { port } = wss.address() as AddressInfo
      resolve({ url: `http://127.0.0.1:${port}`, close: () => wss.close() })
    })
    wss.on('connection', (ws, req) => {
      if (req.url?.includes('session_env=true')) ws.once('message', () => script(ws))
      else script(ws)
    })
  })
}

const servers: Array<() => void> = []
afterEach(() => {
  for (const close of servers.splice(0)) close()
})

/** Run a piped session, capturing what it writes to stdout, stderr and the log. */
async function session(
  script: (ws: ServerSocket) => void,
  extra: Partial<SessionOptions> & { stdoutWrite?: (chunk: string) => boolean } = {},
) {
  const server = await fakeTerminal(script)
  servers.push(server.close)
  const out: string[] = []
  const err: string[] = []
  const logs: string[] = []
  const realOut = process.stdout.write.bind(process.stdout)
  const realErr = process.stderr.write.bind(process.stderr)
  // As real streams do: the callback runs once the reader has taken the data.
  process.stdout.write = ((chunk: string | Uint8Array, taken?: () => void) => {
    const text = Buffer.from(chunk).toString()
    out.push(text)
    const ok = extra.stdoutWrite ? extra.stdoutWrite(text) : true
    if (ok) taken?.()
    else if (taken) process.stdout.once('drain', taken)
    return ok
  }) as typeof process.stdout.write
  process.stderr.write = ((chunk: string | Uint8Array, taken?: () => void) => {
    err.push(Buffer.from(chunk).toString())
    taken?.()
    return true
  }) as typeof process.stderr.write
  let result: SessionResult
  try {
    result = await runAgentSession({
      baseUrl: server.url,
      apiKey: 'tk_test',
      sandboxId: 'sbx_test',
      tab: 'run-test',
      cmd: 'agent',
      env: {},
      stopRemote: async () => undefined,
      log: (m) => logs.push(m),
      readyMarker: READY_MARKER,
      ...extra,
    })
  } finally {
    process.stdout.write = realOut
    process.stderr.write = realErr
  }
  return { result, stdout: out.join(''), stderr: err.join(''), logs }
}

describe.skipIf(process.stdin.isTTY === true)('piped session', () => {
  test('stdout and stderr frames go to their own streams, and the exit status is returned', async () => {
    const r = await session((ws) => {
      ws.send(Buffer.from(`noise before the helper${READY_MARKER}`))
      ws.send(
        Buffer.concat([
          encodeOutputFrame(FRAME_STDOUT, 0, Buffer.from('{"type":"result"}\n')),
          encodeOutputFrame(FRAME_STDERR, 1, Buffer.from('warning: something\n')),
          encodeOutputFrame(FRAME_EXIT, 2, Buffer.from('7')),
        ]),
      )
      ws.send(JSON.stringify({ type: 'exit', code: 7 }))
      ws.close()
    })
    expect(r.stdout).toBe('{"type":"result"}\n')
    expect(r.stderr).toBe('warning: something\n')
    expect(r.result).toEqual({ code: 7, programExited: true, detached: false, lost: false, launched: true })
  })

  test('a connection that drops before the agent exits is a failure, not a detach', async () => {
    const r = await session((ws) => {
      ws.send(Buffer.from(READY_MARKER))
      ws.send(encodeOutputFrame(FRAME_STDOUT, 0, Buffer.from('partial')))
      ws.close()
    })
    expect(r.stdout).toBe('partial')
    expect(r.result.lost).toBe(true)
    expect(r.result.programExited).toBe(false)
    expect(r.result.code).toBe(1)
    expect(r.logs.join('\n')).toContain('lost the connection to sandbox sbx_test')
  })

  test('a program that fails before the helper starts shows why', async () => {
    const r = await session((ws) => {
      ws.send(Buffer.from('sh: cd: /home/temps/workspace/x: No such file or directory\n'))
      ws.send(JSON.stringify({ type: 'exit', code: 127 }))
      ws.close()
    })
    expect(r.stderr).toContain('No such file or directory')
    expect(r.stdout).toBe('')
    expect(r.result.code).toBe(127)
  })

  test('a signal before the startup deadline keeps its own exit status', async () => {
    const r = await session(
      (ws) => {
        ws.send(Buffer.from('starting slowly\n'))
        setTimeout(() => process.emit('SIGTERM', 'SIGTERM'), 30)
      },
      {
        readyTimeoutMs: 150,
        stopGraceMs: 400,
        stopRemote: async (signal = 'TERM') => signal === 'KILL',
      },
    )
    expect(r.result.code).toBe(143)
    expect(r.logs.join('\n')).not.toContain('did not start')
  })

  test('a start marker that arrives after the startup deadline does not start stdin', async () => {
    const before = process.stdin.listenerCount('data')
    let during = -1
    await session(
      (ws) => {
        setTimeout(() => {
          ws.send(Buffer.from(READY_MARKER))
          setTimeout(() => {
            during = process.stdin.listenerCount('data')
          }, 50)
        }, 150)
      },
      {
        readyTimeoutMs: 60,
        stopGraceMs: 400,
        stopRemote: async (signal = 'TERM') => signal === 'KILL',
      },
    )
    expect(during).toBe(before)
  })

  test('a session whose remote command never gets ready fails after the startup deadline', async () => {
    const signals: string[] = []
    const r = await session((ws) => ws.send(Buffer.from('starting slowly\n')), {
      readyTimeoutMs: 200,
      stopGraceMs: 300,
      // It never exits on TERM, so it is killed.
      stopRemote: async (signal = 'TERM') => {
        signals.push(signal)
        return signal === 'KILL'
      },
    })
    expect(r.result.code).toBe(1)
    expect(r.result.lost).toBe(false)
    expect(signals[0]).toBe('TERM')
    expect(signals.at(-1)).toBe('KILL')
    expect(r.logs.join('\n')).toContain('killed it')
    expect(r.stderr).toContain('starting slowly')
    expect(r.logs.join('\n')).toContain('did not start in sandbox sbx_test within 0s')
  })

  test('an agent that ignores the stop after a gap in its output is killed', async () => {
    const signals: string[] = []
    const r = await session(
      (ws) => {
        ws.send(Buffer.from(READY_MARKER))
        ws.send(encodeOutputFrame(FRAME_STDOUT, 1, Buffer.from('skipped one')))
      },
      {
        stopGraceMs: 300,
        stopRemote: async (signal = 'TERM') => {
          signals.push(signal)
          return signal === 'KILL'
        },
      },
    )
    expect(r.result.code).toBe(1)
    expect(signals.at(-1)).toBe('KILL')
  })

  test('a gap in the output stops the agent and fails instead of printing corrupt output', async () => {
    let stopped = false
    const r = await session(
      (ws) => {
        ws.send(Buffer.from(READY_MARKER))
        ws.send(encodeOutputFrame(FRAME_STDOUT, 0, Buffer.from('{"n":0}\n')))
        ws.send(encodeOutputFrame(FRAME_STDOUT, 2, Buffer.from('{"n":2}\n')))
        // The agent then exits cleanly, as far as the server knows.
        setTimeout(() => {
          ws.send(JSON.stringify({ type: 'exit', code: 0 }))
          ws.close()
        }, 50)
      },
      {
        stopGraceMs: 2000,
        stopRemote: async () => {
          stopped = true
        },
      },
    )
    expect(r.stdout).toBe('{"n":0}\n')
    // The clean exit does not hide that output was lost.
    expect(r.result.code).toBe(1)
    expect(r.result.lost).toBe(false)
    expect(stopped).toBe(true)
    expect(r.logs.join('\n')).toContain('output was lost')
  })

  test('an exit without the helper\'s exit frame means the end of the output was lost', async () => {
    const r = await session((ws) => {
      ws.send(Buffer.from(READY_MARKER))
      ws.send(encodeOutputFrame(FRAME_STDOUT, 0, Buffer.from('partial')))
      ws.send(JSON.stringify({ type: 'exit', code: 0 }))
      ws.close()
    })
    expect(r.result.code).toBe(1)
    expect(r.logs.join('\n')).toContain('end of the agent')
  })

  test('a piped session refuses to join a tab that is already running', async () => {
    let stops = 0
    const r = await session(
      (ws) => {
        ws.send(JSON.stringify({ type: 'ready', existed: true }))
        // The other session's replay, already on its way.
        ws.send(Buffer.from(READY_MARKER))
        ws.send(encodeOutputFrame(FRAME_STDOUT, 0, Buffer.from('not yours\n')))
        ws.send(encodeOutputFrame(FRAME_STDOUT, 7, Buffer.from('out of order\n')))
      },
      {
        stopRemote: async () => {
          stops++
        },
      },
    )
    expect(r.result.code).toBe(1)
    expect(r.result.lost).toBe(false)
    expect(r.logs.join('\n')).toContain('already running')
    expect(r.stdout).toBe('')
    expect(stops).toBe(0)
    // Someone else's run: this one never launched anything.
    expect(r.result.launched).toBe(false)
  })

  test('a tab the server refuses to open is not reported as launched', async () => {
    let launches = 0
    const r = await session(
      (ws) => {
        ws.send(JSON.stringify({ type: 'error', message: 'too many terminals' }))
        ws.close()
      },
      { onLaunched: () => launches++ },
    )
    expect(r.result.code).toBe(1)
    expect(r.result.launched).toBe(false)
    expect(launches).toBe(0)
  })

  test('the ready marker reports the launch once, before any output', async () => {
    const seen: string[] = []
    const r = await session(
      (ws) => {
        ws.send(JSON.stringify({ type: 'ready', existed: false }))
        ws.send(Buffer.from(READY_MARKER))
        ws.send(encodeOutputFrame(FRAME_EXIT, 0, Buffer.from('0')))
        ws.send(JSON.stringify({ type: 'exit', code: 0 }))
        ws.close()
      },
      {
        onLaunched: () => seen.push('launched'),
        stdoutWrite: () => {
          seen.push('output')
          return true
        },
      },
    )
    expect(r.result.launched).toBe(true)
    expect(seen.filter((s) => s === 'launched')).toEqual(['launched'])
    expect(seen[0]).toBe('launched')
  })
})

describe('detach sequence', () => {
  test('Ctrl-P and Ctrl-Q typed as separate keystrokes detach', () => {
    const d = new DetachDetector()
    expect(d.push(Buffer.from('ls\x10'))).toEqual({ forward: Buffer.from('ls'), detach: false })
    expect(d.push(Buffer.from([0x11]))).toEqual({ forward: Buffer.alloc(0), detach: true })
  })

  test('a Ctrl-P not followed by Ctrl-Q reaches the agent with the next key', () => {
    const d = new DetachDetector()
    expect(d.push(Buffer.from([0x10])).forward.length).toBe(0)
    expect(d.push(Buffer.from('x'))).toEqual({ forward: Buffer.from([0x10, 0x78]), detach: false })
  })

  test('both keys in one chunk still detach, and input before them is sent', () => {
    expect(new DetachDetector().push(Buffer.from('ab\x10\x11cd'))).toEqual({ forward: Buffer.from('ab'), detach: true })
  })
})

describe.skipIf(process.stdin.isTTY === true)('piped session flow control', () => {
  test('an interactive session counts the launch at the start marker and cuts it from the output', async () => {
    let launches = 0
    const m = Buffer.from(READY_MARKER)
    const r = await session(
      (ws) => {
        // In two pieces, as the PTY may send it.
        ws.send(Buffer.concat([Buffer.from('motd;'), m.subarray(0, 4)]))
        ws.send(Buffer.concat([m.subarray(4), Buffer.from('agent output;')]))
        ws.send(JSON.stringify({ type: 'exit', code: 0 }))
        ws.close()
      },
      { readyMarker: undefined, startMarker: READY_MARKER, onLaunched: () => launches++ },
    )
    expect(r.stdout).toBe('motd;agent output;')
    expect(r.result.launched).toBe(true)
    expect(launches).toBe(1)
  })

  test('rejoining an interactive tab counts as launched without its start marker', async () => {
    let launches = 0
    const r = await session(
      (ws) => {
        ws.send(JSON.stringify({ type: 'ready', existed: true }))
        // The replay: the agent's later output, the marker long gone.
        ws.send(Buffer.from('…replayed screen;'))
        ws.send(JSON.stringify({ type: 'exit', code: 0 }))
        ws.close()
      },
      { readyMarker: undefined, startMarker: READY_MARKER, onLaunched: () => launches++ },
    )
    expect(r.result.launched).toBe(true)
    expect(launches).toBe(1)
    expect(r.stdout).toBe('…replayed screen;')
  })

  test('an interactive command that fails before its start marker is not a launch, and its message is shown', async () => {
    const r = await session(
      (ws) => {
        ws.send(JSON.stringify({ type: 'ready', existed: false }))
        ws.send(Buffer.from('temps run: codex is not installed in the sandbox\r\n'))
        ws.send(JSON.stringify({ type: 'exit', code: 127 }))
        ws.close()
      },
      { readyMarker: undefined, startMarker: READY_MARKER },
    )
    expect(r.stdout).toContain('codex is not installed')
    expect(r.result.launched).toBe(false)
    expect(r.result.code).toBe(127)
  })

  test('an interactive session also pauses the socket for a slow terminal', async () => {
    let firstWrite = true
    let released = false
    const r = await session(
      (ws) => {
        ws.send(Buffer.from('first;'))
        setTimeout(() => {
          ws.send(Buffer.from('second;'))
          ws.send(JSON.stringify({ type: 'exit', code: 0 }))
          ws.close()
        }, 100)
      },
      {
        readyMarker: undefined,
        outputHighWater: 0,
        stdoutWrite: (text) => {
          if (text === 'second;') expect(released).toBe(true)
          if (!firstWrite) return true
          firstWrite = false
          setTimeout(() => {
            released = true
            process.stdout.emit('drain')
          }, 400)
          return false
        },
      },
    )
    expect(r.stdout).toBe('first;second;')
    expect(r.result.code).toBe(0)
  })

  test('a slow reader pauses the socket until stdout drains', async () => {
    let firstWrite = true
    let released = false
    const run = session(
      (ws) => {
        ws.send(Buffer.from(READY_MARKER))
        ws.send(encodeOutputFrame(FRAME_STDOUT, 0, Buffer.from('first;')))
        // Sent while the reader is still behind: must wait for the drain.
        setTimeout(() => {
          ws.send(encodeOutputFrame(FRAME_STDOUT, 1, Buffer.from('second;')))
          ws.send(encodeOutputFrame(FRAME_EXIT, 2, Buffer.from('0')))
          ws.send(JSON.stringify({ type: 'exit', code: 0 }))
          ws.close()
        }, 100)
      },
      {
        outputHighWater: 0,
        stdoutWrite: (text) => {
          if (text === 'second;') expect(released).toBe(true)
          if (!firstWrite) return true
          firstWrite = false
          setTimeout(() => {
            released = true
            process.stdout.emit('drain')
          }, 400)
          return false
        },
      },
    )
    const r = await run
    expect(r.stdout).toBe('first;second;')
    expect(r.result.code).toBe(0)
  })

  test('a stop signal while connecting abandons the connection before anything starts', async () => {
    // A server that accepts the TCP connection but never answers the upgrade.
    const upgrades: string[] = []
    const held = createServer()
    held.on('upgrade', (req) => upgrades.push(req.url ?? ''))
    await new Promise<void>((r) => held.listen(0, '127.0.0.1', r))
    servers.push(() => held.close())
    const url = `http://127.0.0.1:${(held.address() as AddressInfo).port}`
    let stopped = 0
    setTimeout(() => process.emit('SIGTERM'), 100)
    const logs: string[] = []
    const result = await runAgentSession({
      baseUrl: url,
      apiKey: 'tk_test',
      sandboxId: 'sbx_test',
      tab: 'run-test',
      cmd: 'agent',
      env: {},
      log: (m) => logs.push(m),
      readyMarker: READY_MARKER,
      stopRemote: async () => {
        stopped++
      },
    })
    expect(result.code).toBe(143)
    expect(result.lost).toBe(false)
    expect(stopped).toBe(0)
    expect(upgrades.length).toBe(1)
    held.closeAllConnections()
  })

  test('a stop signal while the tab is starting keeps asking until the agent can be stopped', async () => {
    let stops = 0
    const r = await session(
      () => {
        // The tab is open but the agent has not written its pid yet.
        setTimeout(() => process.emit('SIGTERM'), 50)
      },
      {
        stopGraceMs: 600,
        stopRemote: async () => {
          stops++
        },
      },
    )
    expect(r.result.code).toBe(143)
    expect(stops).toBeGreaterThan(1)
  })

  test('a connection that closes mid-stop still kills an agent that ignores the request', async () => {
    const signals: string[] = []
    const started = Date.now()
    const r = await session(
      (ws) => {
        ws.send(Buffer.from(READY_MARKER))
        setTimeout(() => process.emit('SIGTERM'), 50)
        // The tab outlives this: the agent is still running in the sandbox.
        setTimeout(() => ws.terminate(), 100)
      },
      {
        stopGraceMs: 400,
        stopRemote: async (signal = 'TERM') => {
          signals.push(signal)
          return signal === 'KILL'
        },
      },
    )
    expect(r.result.code).toBe(143)
    expect(signals.at(-1)).toBe('KILL')
    expect(r.logs.join('\n')).toContain('killed it')
    expect(Date.now() - started).toBeGreaterThanOrEqual(400)
  })

  test('a connection that closes mid-stop ends once the sandbox says the agent is gone', async () => {
    const signals: string[] = []
    let exited = false
    const r = await session(
      (ws) => {
        ws.send(Buffer.from(READY_MARKER))
        setTimeout(() => process.emit('SIGTERM'), 50)
        setTimeout(() => ws.terminate(), 100)
        setTimeout(() => (exited = true), 200)
      },
      {
        stopGraceMs: 5000,
        stopRemote: async (signal = 'TERM') => {
          signals.push(signal)
          return exited
        },
      },
    )
    expect(r.result.code).toBe(143)
    expect(signals).not.toContain('KILL')
    expect(r.logs.join('\n')).not.toContain('killed it')
  })

  test('an agent that ignores the stop request is killed before we leave', async () => {
    const signals: string[] = []
    const r = await session(
      (ws) => {
        ws.send(Buffer.from(READY_MARKER))
        setTimeout(() => process.emit('SIGTERM'), 50)
      },
      {
        stopGraceMs: 300,
        stopRemote: async (signal = 'TERM') => {
          signals.push(signal)
          return signal === 'KILL'
        },
      },
    )
    expect(r.result.code).toBe(143)
    expect(signals).toContain('TERM')
    expect(signals.at(-1)).toBe('KILL')
    expect(r.logs.join('\n')).toContain('killed it')
  })

  test('the same signal delivered twice at once still gets the grace period', async () => {
    const signals: string[] = []
    const r = await session(
      (ws) => {
        ws.send(Buffer.from(READY_MARKER))
        setTimeout(() => {
          process.emit('SIGTERM')
          process.emit('SIGTERM')
        }, 50)
        // The agent exits on its own after the stop request.
        setTimeout(() => {
          ws.send(encodeOutputFrame(FRAME_EXIT, 0, Buffer.from('143')))
          ws.send(JSON.stringify({ type: 'exit', code: 143 }))
          ws.close()
        }, 200)
      },
      {
        stopGraceMs: 2000,
        stopRemote: async (signal = 'TERM') => {
          signals.push(signal)
        },
      },
    )
    expect(r.result.code).toBe(143)
    expect(signals).not.toContain('KILL')
  })

  test('a gap in the output while already stopping schedules nothing more', async () => {
    let stops = 0
    const r = await session(
      (ws) => {
        ws.send(Buffer.from(READY_MARKER))
        setTimeout(() => {
          process.emit('SIGTERM')
          // A malformed frame arrives during the grace period.
          setTimeout(() => ws.send(encodeOutputFrame(FRAME_STDOUT, 5, Buffer.from('gap'))), 30)
        }, 50)
      },
      {
        stopGraceMs: 400,
        stopRemote: async (signal = 'TERM') => {
          stops++
          return signal === 'KILL'
        },
      },
    )
    expect(r.result.code).toBe(143)
    const after = stops
    await new Promise((res) => setTimeout(res, 600))
    // No timer left behind asking the sandbox to stop the agent again.
    expect(stops).toBe(after)
  })

  test('Ctrl-C reaches the agent as SIGINT', async () => {
    const signals: string[] = []
    await session(
      (ws) => {
        ws.send(Buffer.from(READY_MARKER))
        setTimeout(() => process.emit('SIGINT', 'SIGINT'), 50)
        setTimeout(() => {
          ws.send(encodeOutputFrame(FRAME_EXIT, 0, Buffer.from('130')))
          ws.send(JSON.stringify({ type: 'exit', code: 130 }))
          ws.close()
        }, 150)
      },
      {
        stopGraceMs: 2000,
        stopRemote: async (signal = 'TERM') => {
          signals.push(signal)
        },
      },
    )
    expect(signals[0]).toBe('INT')
    expect(signals).not.toContain('TERM')
  })

  test('a clean exit without the start signal is a failure, not empty success', async () => {
    const r = await session((ws) => {
      // The marker was lost; the agent's frames look like startup noise.
      ws.send(encodeOutputFrame(FRAME_STDOUT, 0, Buffer.from('{"result":"all of it"}\n')))
      ws.send(JSON.stringify({ type: 'exit', code: 0 }))
      ws.close()
    })
    expect(r.result.code).toBe(1)
    expect(r.logs.join('\n')).toContain('never arrived')
  })

  test('a kill that cannot be confirmed is reported', async () => {
    const r = await session(
      (ws) => {
        ws.send(Buffer.from(READY_MARKER))
        setTimeout(() => process.emit('SIGTERM'), 50)
      },
      { stopGraceMs: 300, stopRemote: async () => false },
    )
    expect(r.result.code).toBe(143)
    expect(r.logs.join('\n')).toContain('could not confirm that the agent in sandbox sbx_test stopped')
  })

  for (const [name, answer] of [
    ['answers no', async () => false],
    ['fails', async () => Promise.reject(new Error('unreachable'))],
    ['never returns', () => new Promise<boolean>(() => undefined)],
  ] as Array<[string, () => Promise<boolean>]>) {
    test(`a second signal reports an agent it could not confirm stopped (the kill ${name})`, async () => {
      const r = await session(
        (ws) => {
          ws.send(Buffer.from(READY_MARKER))
          setTimeout(() => process.emit('SIGINT', 'SIGINT'), 50)
          setTimeout(() => process.emit('SIGINT', 'SIGINT'), 1200)
        },
        { stopGraceMs: 2000, stopRemote: answer },
      )
      expect(r.result.code).toBe(130)
      expect(r.logs.filter((l) => l.includes('could not confirm that the agent'))).toHaveLength(1)
    })
  }

  test('a second signal kills the agent without waiting out the grace period', async () => {
    const started = Date.now()
    const r = await session(
      (ws) => {
        ws.send(Buffer.from(READY_MARKER))
        setTimeout(() => process.emit('SIGTERM', 'SIGTERM'), 50)
        setTimeout(() => process.emit('SIGTERM', 'SIGTERM'), 1200)
      },
      { stopGraceMs: 20_000, stopRemote: async (signal = 'TERM') => signal === 'KILL' },
    )
    expect(r.result.code).toBe(143)
    expect(Date.now() - started).toBeLessThan(4000)
    expect(r.logs.join('\n')).toContain('killed the agent')
    expect(r.logs.join('\n')).not.toContain('could not confirm')
  })

  test('a reader that takes nothing does not hold the end of the session, one that progresses is waited for', async () => {
    const saved = outputLimits.settleMs
    outputLimits.settleMs = 300
    const run = async (drainAfter: number[]) => {
      let pending: ((ms: number) => Promise<boolean>) | undefined
      const r = await session(
        (ws) => {
          ws.send(Buffer.from(READY_MARKER))
          ws.send(encodeOutputFrame(FRAME_STDOUT, 0, Buffer.from('all of it')))
          ws.send(encodeOutputFrame(FRAME_EXIT, 1, Buffer.from('4')))
          ws.send(JSON.stringify({ type: 'exit', code: 4 }))
          ws.close()
        },
        {
          stdoutWrite: () => {
            for (const ms of drainAfter) setTimeout(() => process.stdout.emit('drain'), ms)
            return false
          },
          onOutputPending: (drained) => {
            pending = drained
          },
        },
      )
      expect(r.result.code).toBe(4)
      return pending
    }
    try {
      const stuck = await run([])
      expect(await stuck?.(20)).toBe(false)
      process.stdout.emit('drain')
      expect(await stuck?.(20)).toBe(true)
      expect(await run([100])).toBeUndefined()
    } finally {
      outputLimits.settleMs = saved
    }
  })

  test('a reader that stops while the socket is paused does not keep the exit from arriving', async () => {
    const saved = { ...outputLimits }
    outputLimits.settleMs = 100
    outputLimits.abandonMs = 200
    let pendingAsked = false
    let writes = 0
    try {
      const r = await session(
        (ws) => {
          ws.send(Buffer.from(READY_MARKER))
          ws.send(encodeOutputFrame(FRAME_STDOUT, 0, Buffer.from('first;')))
          setTimeout(() => {
            ws.send(encodeOutputFrame(FRAME_STDOUT, 1, Buffer.from('second;')))
            ws.send(encodeOutputFrame(FRAME_EXIT, 2, Buffer.from('0')))
            ws.send(JSON.stringify({ type: 'exit', code: 0 }))
            ws.close()
          }, 50)
        },
        {
          outputHighWater: 1,
          // Never drains.
          stdoutWrite: () => {
            writes++
            return false
          },
          onOutputPending: () => {
            pendingAsked = true
          },
        },
      )
      expect(r.result.programExited).toBe(true)
      expect(r.result.lost).toBe(false)
      // The agent succeeded, but its output was cut.
      expect(r.result.code).toBe(1)
      expect(writes).toBe(1)
      expect(pendingAsked).toBe(true)
      expect(r.logs.join('\n')).toContain('dropping the rest of it')
    } finally {
      Object.assign(outputLimits, saved)
      process.stdout.emit('drain')
    }
  })

  test('a stop signal leaves after the grace period even if the stop request never returns', async () => {
    const started = Date.now()
    const r = await session(
      (ws) => {
        ws.send(Buffer.from(READY_MARKER))
        setTimeout(() => process.emit('SIGTERM'), 50)
        // The agent never exits and the socket stays open.
      },
      { stopRemote: () => new Promise<void>(() => undefined), stopGraceMs: 300 },
    )
    expect(r.result.code).toBe(143)
    expect(r.result.lost).toBe(false)
    expect(Date.now() - started).toBeLessThan(3000)
  })
})

test('session variables are announced and sent only when there are some', async () => {
  // A terminal that notes how it was opened and every text frame it received.
  const opened: Array<{ url: string; text: string[] }> = []
  const wss = new WebSocketServer({ port: 0, host: '127.0.0.1' })
  await new Promise<void>((r) => wss.once('listening', () => r()))
  servers.push(() => wss.close())
  wss.on('connection', (ws, req) => {
    const seen = { url: req.url ?? '', text: [] as string[] }
    opened.push(seen)
    ws.on('message', (m: Buffer, isBinary: boolean) => {
      if (!isBinary) seen.text.push(m.toString())
    })
    // Long enough for a frame sent on open to arrive before the agent "exits".
    setTimeout(() => {
      ws.send(JSON.stringify({ type: 'ready', existed: false }))
      ws.send(Buffer.from(READY_MARKER))
      ws.send(encodeOutputFrame(FRAME_EXIT, 0, Buffer.from('0')))
      ws.send(JSON.stringify({ type: 'exit', code: 0 }))
      ws.close()
    }, 100)
  })
  const run = (env: Record<string, string>) =>
    runAgentSession({
      baseUrl: `http://127.0.0.1:${(wss.address() as AddressInfo).port}`,
      apiKey: 'tk_test',
      sandboxId: 'sbx_test',
      tab: 'run-test',
      cmd: 'agent',
      env,
      stopRemote: async () => undefined,
      log: () => undefined,
      readyMarker: READY_MARKER,
    })

  // Nothing to protect: an ordinary terminal, which every worker node serves.
  expect((await run({})).code).toBe(0)
  expect(opened[0]?.url).not.toContain('session_env')
  expect(opened[0]?.text.filter((t) => t.includes('"env"'))).toEqual([])

  expect((await run({ TOKEN: 'value' })).code).toBe(0)
  expect(opened[1]?.url).toContain('session_env=true')
  expect(opened[1]?.text[0]).toBe(JSON.stringify({ type: 'env', vars: { TOKEN: 'value' } }))
})

test('a piped run whose own stdin is a terminal ends the agent\'s input at once', async () => {
  // `temps run codex exec "…" | tee log` from a shell: stdout is redirected,
  // stdin is still the terminal, and nobody is going to type Ctrl-D.
  const binary: Buffer[] = []
  const wss = new WebSocketServer({ port: 0, host: '127.0.0.1' })
  await new Promise<void>((r) => wss.once('listening', () => r()))
  servers.push(() => wss.close())
  wss.on('connection', (ws) => {
    ws.on('message', (m: Buffer, isBinary: boolean) => {
      if (isBinary) binary.push(Buffer.from(m))
    })
    ws.send(JSON.stringify({ type: 'ready', existed: false }))
    ws.send(Buffer.from(READY_MARKER))
    // The agent reads its input to the end before it does anything.
    setTimeout(() => {
      ws.send(encodeOutputFrame(FRAME_EXIT, 0, Buffer.from('0')))
      ws.send(JSON.stringify({ type: 'exit', code: 0 }))
      ws.close()
    }, 300)
  })
  const was = Object.getOwnPropertyDescriptor(process.stdin, 'isTTY')
  Object.defineProperty(process.stdin, 'isTTY', { value: true, configurable: true })
  const realOn = process.stdin.on.bind(process.stdin)
  const listened: string[] = []
  process.stdin.on = ((event: string, fn: (...args: unknown[]) => void) => {
    listened.push(event)
    return realOn(event, fn)
  }) as typeof process.stdin.on
  try {
    const result = await runAgentSession({
      baseUrl: `http://127.0.0.1:${(wss.address() as AddressInfo).port}`,
      apiKey: 'tk_test',
      sandboxId: 'sbx_test',
      tab: 'run-test',
      cmd: 'agent',
      env: {},
      stopRemote: async () => undefined,
      log: () => undefined,
      readyMarker: READY_MARKER,
    })
    expect(result.code).toBe(0)
  } finally {
    process.stdin.on = realOn as typeof process.stdin.on
    if (was) Object.defineProperty(process.stdin, 'isTTY', was)
    else delete (process.stdin as { isTTY?: boolean }).isTTY
  }
  // The end of input, and nothing read from the terminal on the way.
  expect(binary.map((b) => b.toString('latin1'))).toEqual([encodeFrame(FRAME_STDIN_EOF).toString('latin1')])
  expect(listened.filter((e) => e === 'data' || e === 'end')).toEqual([])
})

test('an interrupt sent to an interactive run stops the agent instead of leaving it behind', async () => {
  // `kill -INT` or a launcher: with the terminal raw, Ctrl-C is a byte for
  // the agent and never this signal.
  let agent: ServerSocket | undefined
  const wss = new WebSocketServer({ port: 0, host: '127.0.0.1' })
  await new Promise<void>((r) => wss.once('listening', () => r()))
  servers.push(() => wss.close())
  wss.on('connection', (ws) => {
    agent = ws
    ws.send(JSON.stringify({ type: 'ready', existed: false }))
    ws.send(Buffer.from(READY_MARKER))
    // An agent nobody stopped goes on and ends by itself much later.
    setTimeout(() => {
      if (ws.readyState !== ws.OPEN) return
      ws.send(JSON.stringify({ type: 'exit', code: 0 }))
      ws.close()
    }, 1500)
  })
  const fakeTty = (stream: NodeJS.ReadStream | NodeJS.WriteStream) => {
    const was = Object.getOwnPropertyDescriptor(stream, 'isTTY')
    Object.defineProperty(stream, 'isTTY', { value: true, configurable: true })
    return () => {
      if (was) Object.defineProperty(stream, 'isTTY', was)
      else delete (stream as { isTTY?: boolean }).isTTY
    }
  }
  const restore = [fakeTty(process.stdin), fakeTty(process.stdout)]
  const stdin = process.stdin as unknown as { setRawMode?: (on: boolean) => unknown }
  const realRaw = stdin.setRawMode
  stdin.setRawMode = () => process.stdin
  const signals: string[] = []
  setTimeout(() => process.emit('SIGINT', 'SIGINT'), 150)
  try {
    const result = await runAgentSession({
      baseUrl: `http://127.0.0.1:${(wss.address() as AddressInfo).port}`,
      apiKey: 'tk_test',
      sandboxId: 'sbx_test',
      tab: 'run-test',
      cmd: 'agent',
      env: {},
      log: () => undefined,
      startMarker: READY_MARKER,
      stopGraceMs: 2000,
      stopRemote: async (signal = 'TERM') => {
        signals.push(signal)
        // The agent takes the signal and exits with its status.
        agent?.send(JSON.stringify({ type: 'exit', code: 130 }))
        agent?.close()
        return true
      },
    })
    expect(signals[0]).toBe('INT')
    expect(result.code).toBe(130)
    expect(result.lost).toBe(false)
  } finally {
    for (const undo of restore) undo()
    if (realRaw) stdin.setRawMode = realRaw
    else delete stdin.setRawMode
  }
})
