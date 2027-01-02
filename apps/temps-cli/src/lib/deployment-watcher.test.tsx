// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { useEffect, useState } from 'react'
import { PassThrough } from 'node:stream'
import { Box, render, Text } from 'ink'
import Spinner from 'ink-spinner'
import { DeploymentWatcher, WATCH_RENDER_OPTIONS, showsLiveLogs, fetchControlPlaneReach, formatDuration, lastLogLines, logRowsByJob, mergeLogTail, readJobStates, wrappedRows, type JobState } from './deployment-watcher.js'

type Answer = () => Response | Promise<Response>

async function watch(response: Answer, jobs: Answer = () => Response.json({ jobs: [] }), timeoutSecs = 4, logs?: (path: string) => Response, terminal = false) {
  const paths: string[] = []
  const server = Bun.serve({
    port: 0,
    hostname: '127.0.0.1',
    fetch(request) {
      const url = new URL(request.url)
      const path = url.pathname
      paths.push(path + url.search)
      expect(request.headers.get('authorization')).toBe('Bearer test-token')
      if (path === '/api/projects/7/deployments/42') return response()
      if (path === '/api/projects/7/deployments/42/jobs') return jobs()
      if (logs && path.endsWith('/logs')) return logs(path)
      return new Response('Unexpected route', { status: 404 })
    },
  })
  const output = new PassThrough()
  output.resume()
  // A terminal, as far as the watcher can tell: it has a live view to fill.
  if (terminal) Object.assign(output, { isTTY: true, columns: 100, rows: 40 })
  let instance: ReturnType<typeof render> | undefined
  try {
    const result = await new Promise<{ success: boolean; error?: string; statusUnknown?: boolean }>((resolve) => {
      instance = render(<DeploymentWatcher projectId={7} deploymentId={42}
        timeoutSecs={timeoutSecs} apiUrl={`http://127.0.0.1:${server.port}/api`}
        apiKey="test-token" onComplete={resolve} />,
      { stdout: output as unknown as NodeJS.WriteStream, stderr: output as unknown as NodeJS.WriteStream, stdin: new PassThrough() as unknown as NodeJS.ReadStream, exitOnCtrlC: false, patchConsole: false })
    })
    return { result, paths }
  } finally {
    instance?.unmount()
    server.stop(true)
    output.destroy()
  }
}

describe('deployment watcher HTTP polling', () => {
  for (const status of [400, 401, 403, 404]) {
    test(`stops immediately on HTTP ${status}`, async () => {
      const { result, paths } = await watch(() => new Response('Cannot read deployment', { status }))
      expect(result.success).toBe(false)
      expect(result.statusUnknown).toBe(true)
      expect(result.error).toContain(`API Error ${status}: Cannot read deployment`)
      expect(paths).toEqual(['/api/projects/7/deployments/42'])
    })
  }

  test('reports a failed deployment through the project-scoped route', async () => {
    const { result, paths } = await watch(() => Response.json({ id: 42, status: 'failed', cancelled_reason: 'Bundle contains a forbidden dotfile' }))
    expect(result).toMatchObject({ success: false, error: 'Bundle contains a forbidden dotfile' })
    expect(result.statusUnknown).toBeUndefined()
    expect(paths).toEqual(['/api/projects/7/deployments/42', '/api/projects/7/deployments/42/jobs'])
  })

  test('job response errors cannot hide terminal deployment failure', async () => {
    const { result, paths } = await watch(
      () => Response.json({ id: 42, status: 'failed', cancelled_reason: 'Invalid bundle' }),
      () => new Response('invalid JSON'),
    )
    expect(result).toMatchObject({ success: false, error: 'Invalid bundle' })
    expect(paths).toHaveLength(2)
  })

  test('reports the failing job when the deployment has no reason', async () => {
    const { result } = await watch(
      () => Response.json({ id: 42, status: 'failed' }),
      () => Response.json({ jobs: [{ id: 1, job_id: 'validate', name: 'Validate', status: 'failure', error_message: 'Archive validation failed' }] }),
    )
    expect(result.error).toBe('Archive validation failed')
  })

  test('a connection that stops answering does not outlast the timeout', async () => {
    const silent = () => new Promise<Response>(() => {})
    const stalledBody = () => new Response(new ReadableStream({ start: (body) => body.enqueue(new TextEncoder().encode('{')) }))
    for (const status of [silent, stalledBody, () => new Response('restarting', { status: 503 })]) {
      const { result } = await watch(status, undefined, 1)
      // Nothing was ever read, so it may have succeeded.
      expect(result).toMatchObject({ success: false, statusUnknown: true })
      expect(result.error).toContain('did not say how it is going before the timeout: ')
    }
    const running = await watch(() => Response.json({ id: 42, status: 'running' }), undefined, 1)
    expect(running.result).toEqual({ success: false, error: 'Timeout waiting for deployment to complete' })
    const { result } = await watch(() => Response.json({ id: 42, status: 'completed' }), silent, 1)
    expect(result.success).toBe(true)
  }, 15_000)

  test('a refusal whose explanation never arrives is still a refusal', async () => {
    const { result } = await watch(
      () => new Response(new ReadableStream({ start: (body) => body.enqueue(new TextEncoder().encode('{')) }), { status: 403 }),
      undefined,
      1,
    )
    expect(result).toMatchObject({ success: false, statusUnknown: true })
    expect(result.error).toContain('API Error 403')
  })

  test('retries transient server errors and completes successfully', async () => {
    let attempts = 0
    const { result } = await watch(() => ++attempts === 1
      ? new Response('Temporarily unavailable', { status: 503 })
      : Response.json({ id: 42, status: 'completed' }))
    expect(result.success).toBe(true)
    expect(attempts).toBe(2)
  })

  for (const status of [408, 425, 429]) {
    test(`retries HTTP ${status} and completes successfully`, async () => {
      let attempts = 0
      const { result } = await watch(() => ++attempts === 1
        ? new Response('Please retry', { status })
        : Response.json({ id: 42, status: 'completed' }))
      expect(result.success).toBe(true)
      expect(attempts).toBe(2)
    })
  }
})

/** A structured log line as the server writes it. */
const logLine = (line: number, message: string, level = 'info') =>
  JSON.stringify({ level, message, timestamp: '2026-06-01T12:00:00Z', line })

describe('deployment watcher job logs', () => {
  const jobsOf = (...statuses: string[]) =>
    statuses.map((status, index) => ({ id: 900 + index, job_id: `job_${index}`, name: `Job ${index}`, status, log_id: `log-${index}` }))

  /** `readJobStates` against canned answers, with the paths it asked for. */
  function reader(jobs: () => object[], logs: (path: string) => Response | Promise<Response>) {
    const paths: string[] = []
    const read = async (path = '') => {
      paths.push(path)
      return path === '/jobs' ? Response.json({ jobs: jobs() }) : logs(path)
    }
    return { read, paths }
  }

  test('asks for the end of the log of each job that began, by its job_id', async () => {
    const { read, paths } = reader(
      () => jobsOf('success', 'running', 'pending', 'waiting'),
      () => new Response(`${logLine(1, 'one')}\n${logLine(2, 'two')}\n`),
    )
    const states = await readJobStates(read, new Map(), { wanted: true })

    // Never the numeric id (900, 901): the log is kept under the job_id.
    expect(paths).toEqual(['/jobs', '/jobs/job_0/logs?tail=10', '/jobs/job_1/logs?tail=10'])
    expect(states.get('job_1')?.logs.map((entry) => entry.message)).toEqual(['one', 'two'])
    expect(states.get('job_2')?.logs).toEqual([])
    expect([...states.keys()]).toEqual(['job_0', 'job_1', 'job_2', 'job_3'])
  })

  test('shows the new end of a running log at every poll, without repeating a line', async () => {
    const written = [logLine(1, 'one')]
    const { read } = reader(() => jobsOf('running'), () => new Response(written.slice(-10).join('\n')))
    const logs = { wanted: true }
    let states = await readJobStates(read, new Map(), logs)
    for (let line = 2; line <= 25; line++) written.push(logLine(line, `line ${line}`))
    states = await readJobStates(read, states, logs)

    expect(states.get('job_0')?.logs.map((entry) => entry.line)).toEqual([16, 17, 18, 19, 20, 21, 22, 23, 24, 25])
  })

  test('reads the log of a job once more after it ended, then leaves it', async () => {
    let status = 'running'
    const { read, paths } = reader(() => jobsOf(status), () => new Response(logLine(1, 'done')))
    const logs = { wanted: true }
    let states = await readJobStates(read, new Map(), logs)
    status = 'success'
    states = await readJobStates(read, states, logs)
    states = await readJobStates(read, states, logs)
    states = await readJobStates(read, states, logs)

    expect(paths.filter((path) => path.includes('/logs'))).toHaveLength(2)
    expect(states.get('job_0')?.logs.map((entry) => entry.message)).toEqual(['done'])
    expect(states.get('job_0')?.job.status).toBe('success')
  })

  test('a job that ended without a log is asked once, not at every poll', async () => {
    const { read, paths } = reader(() => jobsOf('success'), () => new Response('Job Logs Not Found', { status: 404 }))
    const logs = { wanted: true }
    let states = await readJobStates(read, new Map(), logs)
    states = await readJobStates(read, states, logs)
    states = await readJobStates(read, states, logs)

    expect(paths.filter((path) => path.includes('/logs'))).toEqual(['/jobs/job_0/logs?tail=10'])
    expect(states.get('job_0')?.logs).toEqual([])
  })

  test('a failed read keeps the lines already shown and is tried again', async () => {
    const answers: Array<() => Response> = [
      () => new Response(logLine(1, 'one')),
      () => new Response('database is down', { status: 500 }),
      () => {
        throw new Error('connection reset')
      },
      () => new Response(`${logLine(1, 'one')}\n${logLine(2, 'two')}`),
    ]
    const { read, paths } = reader(() => jobsOf('running'), () => answers.shift()!())
    const logs = { wanted: true }
    let states = await readJobStates(read, new Map(), logs)
    states = await readJobStates(read, states, logs)
    expect(states.get('job_0')?.logs.map((entry) => entry.message)).toEqual(['one'])
    states = await readJobStates(read, states, logs)
    expect(states.get('job_0')?.logs.map((entry) => entry.message)).toEqual(['one'])
    states = await readJobStates(read, states, logs)

    expect(states.get('job_0')?.logs.map((entry) => entry.message)).toEqual(['one', 'two'])
    expect(paths.filter((path) => path.includes('/logs'))).toHaveLength(4)
  })

  test('a server that sends the whole log instead of its end is not asked again', async () => {
    const whole = Array.from({ length: 5000 }, (_, index) => logLine(index + 1, `line ${index + 1}`)).join('\n')
    const { read, paths } = reader(() => jobsOf('running', 'running'), () => new Response(whole))
    const logs = { wanted: true }
    let states = await readJobStates(read, new Map(), logs)
    states = await readJobStates(read, states, logs)
    states = await readJobStates(read, states, logs)

    expect(logs.wanted).toBe(false)
    expect(paths.filter((path) => path.includes('/logs'))).toEqual(['/jobs/job_0/logs?tail=10'])
    expect(states.get('job_0')?.logs).toEqual([])
  })

  test('reads no log at all when none is wanted', async () => {
    const { read, paths } = reader(() => jobsOf('success', 'running'), () => new Response(logLine(1, 'one')))
    const states = await readJobStates(read, new Map(), { wanted: false })
    expect(paths).toEqual(['/jobs'])
    expect(states.get('job_1')?.job.status).toBe('running')
  })

  test('skips what is not a log entry instead of failing the poll', async () => {
    const { read } = reader(
      () => jobsOf('running'),
      () => new Response(['not json', 'null', '{"line":3}', JSON.stringify({ message: 'no level', line: 4 }), logLine(5, 'fine', 'error')].join('\n')),
    )
    const states = await readJobStates(read, new Map(), { wanted: true })
    expect(states.get('job_0')?.logs).toMatchObject([
      { message: 'no level', level: 'info' },
      { message: 'fine', level: 'error' },
    ])
  })

  test('a watched deployment reads logs while it runs and none once it ended', async () => {
    let polls = 0
    const { result, paths } = await watch(
      () => Response.json({ id: 42, status: ++polls < 2 ? 'running' : 'completed' }),
      () => Response.json({ jobs: [{ id: 901, job_id: 'build_image', name: 'Build', status: 'running', log_id: 'x' }, { id: 902, job_id: 'deploy_container', name: 'Deploy', status: 'pending', log_id: 'y' }] }),
      8,
      () => new Response(logLine(1, 'Building')),
      true,
    )
    expect(result.success).toBe(true)
    expect(paths.filter((path) => !path.endsWith('/control-plane-reach'))).toEqual([
      '/api/projects/7/deployments/42',
      '/api/projects/7/deployments/42/jobs',
      '/api/projects/7/deployments/42/jobs/build_image/logs?tail=10',
      '/api/projects/7/deployments/42',
      '/api/projects/7/deployments/42/jobs',
    ])
  }, 15_000)

  test('without a terminal there is no live view, so no log is read for it', async () => {
    // A pipe, a file or a CI run: the lines of a running log would be shown
    // to nobody.
    let polls = 0
    const { result, paths } = await watch(
      () => Response.json({ id: 42, status: ++polls < 3 ? 'running' : 'completed' }),
      () => Response.json({ jobs: [{ id: 901, job_id: 'build_image', name: 'Build', status: 'running', log_id: 'x' }] }),
      8,
      () => new Response(logLine(1, 'Building')),
    )
    expect(result.success).toBe(true)
    expect(paths.filter((path) => path.includes('/logs'))).toEqual([])
    expect(paths.filter((path) => path.endsWith('/jobs'))).toHaveLength(3)

    expect(showsLiveLogs({ isTTY: true })).toBe(true)
    expect([{ isTTY: false }, {}, undefined].map(showsLiveLogs)).toEqual([false, false, false])
  }, 15_000)
})

describe('how many log entries the watcher asks for', () => {
  const shownAs = (lines: JobState['logs']) => lines.map((line) => `${line.line}: ${line.message}`)
  /** An entry holding `lines` lines of build output, as one chunk. */
  const chunk = (line: number, lines: number): JobState['logs'][number] => ({
    level: 'info',
    message: Array.from({ length: lines }, (_, index) => `out ${line}.${index + 1}`).join('\n') + '\n',
    timestamp: '2026-06-01T12:00:00Z',
    line,
  })

  test('as few as filled the lines shown the last time, and one more', () => {
    // Ten entries of sixty lines each: the last one alone fills the ten lines.
    const { lines, ask } = mergeLogTail([], Array.from({ length: 10 }, (_, index) => chunk(index + 1, 60)), 10)
    expect(ask).toBe(2)
    expect(shownAs(lines)).toEqual(Array.from({ length: 10 }, (_, index) => `10: out 10.${index + 51}`))
    // One line per entry: all ten are needed.
    expect(mergeLogTail([], Array.from({ length: 10 }, (_, index) => chunk(index + 1, 1)), 10).ask).toBe(10)
  })

  test('the lines shown stay when the entries read hold fewer lines, and more are asked for', () => {
    const shown = mergeLogTail([], [chunk(40, 60)], 10).lines
    const { lines, ask } = mergeLogTail(shown, [chunk(41, 1), chunk(42, 1)], 2)
    expect(shownAs(lines)).toEqual([
      ...Array.from({ length: 8 }, (_, index) => `40: out 40.${index + 53}`),
      '41: out 41.1',
      '42: out 42.1',
    ])
    expect(ask).toBe(4)
    expect(mergeLogTail(lines, [chunk(42, 1)], 8).ask).toBe(10)
  })

  test('lines are not shown above entries that do not follow them', () => {
    // Entry 40 filled the lines, so two entries were asked for; five short
    // ones were written before the next read, which brought the last two.
    const shown = mergeLogTail([], [chunk(40, 60)], 10).lines
    const { lines, ask } = mergeLogTail(shown, [chunk(44, 1), chunk(45, 1)], 2)
    // Not the end of entry 40 right above entry 44, as if 41 to 43 were not there.
    expect(shownAs(lines)).toEqual(['44: out 44.1', '45: out 45.1'])
    expect(ask).toBe(4)
    // The next read reaches further back and the lines fill up again.
    const next = mergeLogTail(lines, [chunk(42, 1), chunk(43, 1), chunk(44, 1), chunk(45, 1)], 4)
    expect(shownAs(next.lines)).toEqual(['42: out 42.1', '43: out 43.1', '44: out 44.1', '45: out 45.1'])
  })

  test('an entry read again is not shown twice', () => {
    const shown = mergeLogTail([], [chunk(40, 4)], 10).lines
    const { lines } = mergeLogTail(shown, [chunk(40, 4), chunk(41, 2)], 10)
    expect(shownAs(lines)).toEqual(['40: out 40.1', '40: out 40.2', '40: out 40.3', '40: out 40.4', '41: out 41.1', '41: out 41.2'])
  })

  test('an empty answer keeps what is shown', () => {
    const shown = mergeLogTail([], [chunk(1, 3)], 10).lines
    expect(mergeLogTail(shown, [], 4)).toEqual({ lines: shown, ask: 4 })
  })

  test('entries without a line number replace what is shown and ask for the most again', () => {
    const shown = mergeLogTail([], [chunk(1, 3)], 10).lines
    const plain = { level: 'info', message: 'plain', timestamp: '' } as JobState['logs'][number]
    expect(mergeLogTail(shown, [plain], 2)).toEqual({ lines: [plain], ask: 10 })
  })

  test('the next read of a log made of large entries asks for two of them, not ten', async () => {
    const written = Array.from({ length: 12 }, (_, index) => JSON.stringify(chunk(index + 1, 75)))
    const paths: string[] = []
    const read = async (path = '') => {
      paths.push(path)
      if (path === '/jobs') return Response.json({ jobs: [{ id: 900, job_id: 'build_image', name: 'Build', status: 'running', log_id: 'x' }] })
      const tail = Number(new URL(`http://x${path}`).searchParams.get('tail'))
      return new Response(written.slice(-tail).join('\n'))
    }
    const logs = { wanted: true }
    let states = await readJobStates(read, new Map(), logs)
    written.push(JSON.stringify(chunk(13, 75)))
    states = await readJobStates(read, states, logs)

    expect(paths.filter((path) => path.includes('/logs'))).toEqual(['/jobs/build_image/logs?tail=10', '/jobs/build_image/logs?tail=2'])
    expect(shownAs(states.get('build_image')!.logs)).toEqual(Array.from({ length: 10 }, (_, index) => `13: out 13.${index + 66}`))
    expect(logs.wanted).toBe(true)
  })
})

describe('the read of a log after its job ended', () => {
  test('asks for all the lines shown, however few entries the read before needed', async () => {
    const chunked = (line: number, lines: number) =>
      JSON.stringify({ level: 'info', message: Array.from({ length: lines }, (_, index) => `out ${line}.${index + 1}`).join('\n'), timestamp: '', line })
    const written = [chunked(1, 60)]
    let status = 'running'
    const paths: string[] = []
    const read = async (path = '') => {
      paths.push(path)
      if (path === '/jobs') return Response.json({ jobs: [{ id: 900, job_id: 'build_image', name: 'Build', status, log_id: 'x' }] })
      const tail = Number(new URL(`http://x${path}`).searchParams.get('tail'))
      return new Response(written.slice(-tail).join('\n'))
    }
    const logs = { wanted: true }
    let states = await readJobStates(read, new Map(), logs)
    states = await readJobStates(read, states, logs)
    // The job ends after writing five short entries the watcher never read.
    for (let line = 2; line <= 6; line++) written.push(chunked(line, 1))
    status = 'success'
    states = await readJobStates(read, states, logs)

    expect(paths.filter((path) => path.includes('/logs'))).toEqual([
      '/jobs/build_image/logs?tail=10',
      '/jobs/build_image/logs?tail=2',
      '/jobs/build_image/logs?tail=10',
    ])
    expect(states.get('build_image')!.logs.map((line) => line.message)).toEqual([
      'out 1.56', 'out 1.57', 'out 1.58', 'out 1.59', 'out 1.60', 'out 2.1', 'out 3.1', 'out 4.1', 'out 5.1', 'out 6.1',
    ])
    expect(states.get('build_image')!.logsRead).toBe(true)
  })
})

describe('how many log lines each job shows', () => {
  const lines = (count: number): JobState['logs'] =>
    Array.from({ length: count }, (_, index) => ({ level: 'info', message: `line ${index + 1}`, timestamp: '', line: index + 1 }))
  const state = (id: number, status: string, logLines: number, error?: string): JobState =>
    ({ job: { id, job_id: `job_${id}`, name: `Job ${id}`, status, error_message: error }, logs: lines(logLines) }) as JobState
  const total = (rows: Map<string, number>) => [...rows.values()].reduce((sum, count) => sum + count, 0)

  test('a tall terminal shows ten lines of the running job and five of the others', () => {
    const rows = logRowsByJob([state(1, 'success', 30), state(2, 'running', 30), state(3, 'pending', 0)], 60)
    expect(Object.fromEntries(rows)).toEqual({ job_1: 5, job_2: 10, job_3: 0 })
  })

  test('the view never grows past the terminal: the running job is served first', () => {
    // 24 rows: 8 for the frame, 4 for the jobs, 12 left for their logs.
    const jobs = [state(1, 'success', 30), state(2, 'success', 30), state(3, 'running', 30), state(4, 'pending', 0)]
    const rows = logRowsByJob(jobs, 24)
    expect(Object.fromEntries(rows)).toEqual({ job_1: 0, job_2: 2, job_3: 10, job_4: 0 })
    for (const height of [10, 16, 24, 30, 40]) {
      expect(total(logRowsByJob(jobs, height)) + jobs.length + 8).toBeLessThanOrEqual(Math.max(height, jobs.length + 8))
    }
  })

  test('a terminal too short for the jobs themselves shows no log at all', () => {
    const rows = logRowsByJob([state(1, 'running', 30), state(2, 'running', 30)], 9)
    expect(total(rows)).toBe(0)
  })

  test('the row of a failed job that says why is counted', () => {
    const rows = logRowsByJob([state(1, 'failure', 30, 'exit code 1'), state(2, 'running', 30)], 24)
    // 24 - 8 - 2 jobs - 1 error = 13: ten for the running job, three left.
    expect(Object.fromEntries(rows)).toEqual({ job_1: 3, job_2: 10 })
  })

  test('a reason of several lines, or too long for one row, takes its rows from the logs', () => {
    const reason = Array.from({ length: 10 }, (_, index) => `step ${index + 1} failed`).join('\n')
    // 24 - 8 - 2 jobs - 10 rows of reason = 4 for the running job, none for the failed one.
    expect(Object.fromEntries(logRowsByJob([state(1, 'failure', 30, reason), state(2, 'running', 30)], 24))).toEqual({ job_1: 0, job_2: 4 })
    // 207 characters on rows of 76: three rows.
    const long = 'x'.repeat(200)
    expect(Object.fromEntries(logRowsByJob([state(1, 'failure', 30, long), state(2, 'running', 30)], 24, 80))).toEqual({ job_1: 1, job_2: 10 })
    // And on a wide terminal, one.
    expect(Object.fromEntries(logRowsByJob([state(1, 'failure', 30, long), state(2, 'running', 30)], 24, 240))).toEqual({ job_1: 3, job_2: 10 })
    // A reason taller than the terminal leaves the logs no row at all.
    const tall = Array.from({ length: 40 }, () => 'failed').join('\n')
    expect(total(logRowsByJob([state(1, 'failure', 30, tall), state(2, 'running', 30)], 24))).toBe(0)
  })

  test('a reason made of long words takes the rows it is drawn in, not its length over the width', () => {
    // Ten digests of 43 characters on rows of 76: one fits a row, two do
    // not, so each takes a row of its own (ten rows, where the length of
    // the line over the width says six).
    const digests = Array.from({ length: 10 }, (_, index) => `sha256:${String(index).repeat(36)}`).join(' ')
    // 24 - 8 - 2 jobs - 10 rows of reason = 4 for the running job.
    expect(Object.fromEntries(logRowsByJob([state(1, 'failure', 30, digests), state(2, 'running', 30)], 24, 80))).toEqual({ job_1: 0, job_2: 4 })
  })

  test('a terminal that does not say its height is taken for 24 rows', () => {
    const jobs = [state(1, 'running', 30), state(2, 'running', 30)]
    expect(logRowsByJob(jobs, undefined)).toEqual(logRowsByJob(jobs, 24))
    expect(logRowsByJob(jobs, 0)).toEqual(logRowsByJob(jobs, 24))
  })
})

describe('the rows a line of text is drawn in', () => {
  /** What Ink draws for `text` in a box `width` columns wide: its rows. */
  function drawn(text: string, width: number): string[] {
    const frames: string[] = []
    const output = Object.assign(new PassThrough(), { columns: 200, rows: 100 })
    output.on('data', (chunk) => frames.push(String(chunk)))
    const instance = render(<Box width={width}><Text>{text}</Text></Box>, {
      stdout: output as unknown as NodeJS.WriteStream,
      stdin: new PassThrough() as unknown as NodeJS.ReadStream,
      exitOnCtrlC: false,
      patchConsole: false,
      // Every frame is written whole, with nothing to erase the one before.
      debug: true,
    })
    instance.unmount()
    output.destroy()
    // The frame, and not the bare line end Ink adds on unmount when it runs in CI.
    const frame = frames.find((written) => written.trim() !== '') ?? ''
    return frame.replace(/\n$/, '').split('\n')
  }

  test('a line that fits takes one row, and an empty one too', () => {
    expect(wrappedRows('', 76)).toBe(1)
    expect(wrappedRows('Error: exit code 1', 76)).toBe(1)
    expect(wrappedRows('x'.repeat(76), 76)).toBe(1)
    expect(wrappedRows('x'.repeat(77), 76)).toBe(2)
  })

  test('a row ends before a word that does not fit in what is left of it', () => {
    const line = `Error: ${Array.from({ length: 10 }, (_, index) => `sha256:${String(index).repeat(36)}`).join(' ')}`
    expect(Math.ceil(line.length / 76)).toBe(6)
    expect(drawn(line, 76)).toHaveLength(10)
    expect(wrappedRows(line, 76)).toBe(10)
  })

  test('the rows counted are the rows drawn, for words of every length', () => {
    // A seeded generator: the same lines on every run.
    let seed = 20260601
    const random = (below: number) => {
      seed = (seed * 1103515245 + 12345) % 2147483648
      return seed % below
    }
    for (let sample = 0; sample < 60; sample++) {
      const width = 8 + random(90)
      const words = Array.from({ length: 1 + random(40) }, () => {
        const kind = random(10)
        // Mostly short words, some longer than a row, and a few empty ones
        // (two spaces in a row).
        const length = kind === 0 ? 0 : kind < 8 ? 1 + random(12) : 1 + random(width * 3)
        return 'x'.repeat(length)
      })
      if (words[0] === '') words[0] = 'x'
      const line = words.join(' ').replace(/ +$/, '')
      expect({ line, width, rows: wrappedRows(line, width) }).toEqual({ line, width, rows: drawn(line, width).length })
    }
  }, 60_000)
})

describe('how often the live view is drawn', () => {
  /** Two spinners that step at different moments, as two that did not appear together do. */
  function OutOfStep() {
    const [second, setSecond] = useState(false)
    useEffect(() => {
      const timer = setTimeout(() => setSecond(true), 40)
      return () => clearTimeout(timer)
    }, [])
    return <Text><Spinner type="dots" /> {second ? <Spinner type="dots" /> : null}</Text>
  }

  test('no more often than a spinner moves, however many spinners there are', async () => {
    // Each spinner steps every 80 ms on its own clock, and every step of
    // every one asks for a new frame: two of them, twice as many frames.
    const output = new PassThrough()
    output.resume()
    const frames: number[] = []
    const started = performance.now()
    const instance = render(<OutOfStep />, {
      ...WATCH_RENDER_OPTIONS,
      stdout: output as unknown as NodeJS.WriteStream,
      stdin: new PassThrough() as unknown as NodeJS.ReadStream,
      exitOnCtrlC: false,
      patchConsole: false,
      onRender: () => frames.push(performance.now()),
    })
    await new Promise((resolve) => setTimeout(resolve, 1200))
    const elapsed = performance.now() - started
    instance.unmount()
    output.destroy()

    expect(frames.length).toBeGreaterThan(2)
    // One frame per 80 ms step at the most (and the one drawn on unmount).
    expect(frames.length).toBeLessThanOrEqual(Math.ceil(elapsed / 80) + 2)
  })
})

describe('lastLogLines', () => {
  const at = (message: string, level = 'info'): JobState['logs'][number] => ({ level, message, timestamp: '2026-06-01T12:00:00Z', line: 1 })

  test('shows the last lines, not the last entries: one entry can hold many lines', () => {
    const chunk = Array.from({ length: 60 }, (_, index) => `compiling ${index + 1}`).join('\n')
    const lines = lastLogLines([at('Building'), at(`${chunk}\n`), at('[DONE] build\n', 'success')], 5)
    expect(lines.map((line) => line.message)).toEqual(['compiling 57', 'compiling 58', 'compiling 59', 'compiling 60', '[DONE] build'])
    expect(lines.map((line) => line.level)).toEqual(['info', 'info', 'info', 'info', 'success'])
  })

  test('keeps short logs whole and drops blank lines', () => {
    expect(lastLogLines([at('one'), at('\n\n'), at('two\n')], 10).map((line) => line.message)).toEqual(['one', 'two'])
    expect(lastLogLines([], 10)).toEqual([])
  })
})

/** What the watcher wrote once the deployment `body` describes was over. */
async function summary(
  body: object | (() => Response),
  plugin: boolean,
  { staticFiles = false, reach }: { staticFiles?: boolean; reach?: object } = {},
): Promise<string> {
  const server = Bun.serve({
    port: 0,
    hostname: '127.0.0.1',
    fetch(request) {
      const pathname = new URL(request.url).pathname
      if (pathname.endsWith('/system/control-plane-reach')) {
        return reach ? Response.json(reach) : new Response('not found', { status: 404 })
      }
      return pathname.endsWith('/jobs')
        ? Response.json({ jobs: [] })
        : typeof body === 'function' ? body() : Response.json(body)
    },
  })
  const output = new PassThrough()
  let written = ''
  output.on('data', (chunk) => { written += String(chunk) })
  let instance: ReturnType<typeof render> | undefined
  try {
    await new Promise((resolve) => {
      instance = render(<DeploymentWatcher projectId={7} deploymentId={42} projectName="reports"
        plugin={plugin} staticFiles={staticFiles} timeoutSecs={4} apiUrl={`http://127.0.0.1:${server.port}/api`}
        apiKey="test-token" onComplete={resolve} />,
      { stdout: output as unknown as NodeJS.WriteStream, stderr: output as unknown as NodeJS.WriteStream, stdin: new PassThrough() as unknown as NodeJS.ReadStream, exitOnCtrlC: false, patchConsole: false })
    })
    // The summary is drawn with the render that follows the result. Unmount
    // before reading it, as `watchDeployment` does before it returns: with CI
    // set, Ink writes only the last frame, and only then.
    await new Promise((resolve) => setTimeout(resolve, 100))
    instance?.unmount()
    await new Promise((resolve) => setImmediate(resolve))
    return written
  } finally {
    instance?.unmount()
    server.stop(true)
    output.destroy()
  }
}

describe('what a deployment whose status is refused says', () => {
  const refused = (status: number, detail: string) => () =>
    Response.json({ title: 'API Key Scope Denied', detail }, { status })

  test('it was started, its status is unknown and why, never that it failed', async () => {
    const written = await summary(refused(403, `This API key is confined to project 7 environment 9 ${'.'.repeat(500)}`), false)
    expect(written).toContain('Deployment #42 was started, but its status could not be read')
    expect(written).toContain('API Error 403: This API key is confined to project 7 environment 9')
    expect(written).toContain('deployments:read')
    expect(written).toContain('older Temps server')
    expect(written).toContain('use a key for the whole project, or pass --no-wait')
    expect(written).toContain('It may still succeed or fail. Check it before you deploy again.')
    expect(written.replace(/\s/g, '')).not.toContain('.'.repeat(400))
    // The last frame, which stays on the screen, is not still connecting.
    expect(written.slice(written.lastIndexOf('🚀'))).not.toContain('Connecting')
    expect(written).not.toContain('Deployment failed')
  })

  test('advice about the API key is only for a refusal of the key', async () => {
    const written = await summary(refused(404, 'deployment 42 for project 7 not found'), false)
    expect(written).toContain('was started, but its status could not be read')
    expect(written).not.toContain('deployments:read')
  })

  test('a deployment that did fail still says so', async () => {
    const written = await summary({ id: 42, status: 'failed', cancelled_reason: 'Invalid bundle' }, false)
    expect(written).toContain('Deployment failed')
    expect(written).not.toContain('was started')
  })
})

describe('what a finished deployment says about its address', () => {
  const live = {
    id: 42,
    status: 'completed',
    url: 'http://reports-1.example.test',
    reachability_warning: {
      environment_id: 9,
      environment: 'reports-production',
      headline: 'Make reports-production reachable',
      reason: 'reports-production.example.test only resolves on this computer.',
      fixes: [{ kind: 'add_domain', label: 'Add a domain to this environment' }],
    },
  }

  test('a service says where it answers', async () => {
    const written = await summary(live, false)
    expect(written).toContain('URL: ')
    expect(written).toContain('http://reports-1.example.test')
    expect(written).toContain('only resolves on this computer')
  })

  test('a plugin is reached through Temps, so its own address is not offered', async () => {
    const written = await summary(live, true)
    expect(written).toContain('Deployment completed successfully')
    expect(written).not.toContain('URL: ')
    expect(written).not.toContain('reports-1.example.test')
    expect(written).not.toContain('only resolves on this computer')
  })
})

describe('what a finished deployment says about reaching Temps', () => {
  const done = { id: 42, status: 'completed' }
  const reach = {
    api_url: 'http://localho.st/api',
    state: 'not_reachable',
    cause: 'address',
    reason: 'No external URL is set for this Temps instance.',
    fix: 'Set the external URL under Settings.',
    setup_path: '/settings',
  }

  test('an app that runs in a container is told it cannot reach Temps', async () => {
    const written = await summary(done, false, { reach })
    expect(written).toContain('No external URL is set')
    expect(written).toContain('Set the external URL under Settings')
  })

  test('published files run no container, so nothing is said', async () => {
    const written = await summary(done, false, { reach, staticFiles: true })
    expect(written).toContain('Deployment completed successfully')
    expect(written).not.toContain('No external URL is set')
  })
})

describe('formatDuration', () => {
  test('reads the ISO 8601 timestamps the API sends', () => {
    expect(formatDuration('2026-11-25T10:00:00Z', '2026-11-25T10:01:05.250Z')).toBe('1m 5s')
    expect(formatDuration('2026-11-25T10:00:00Z', null, Date.parse('2026-11-25T10:00:42Z'))).toBe('42s')
  })

  test('still reads epoch seconds and milliseconds from older servers', () => {
    expect(formatDuration(1_764_064_800, 1_764_064_865)).toBe('1m 5s')
    expect(formatDuration(1_764_064_800_000, 1_764_064_830_000)).toBe('30s')
  })

  test('an unreadable timestamp gives no duration instead of NaN', () => {
    expect(formatDuration('not a date', '2026-11-25T10:01:05Z')).toBe('')
    expect(formatDuration('2026-11-25T10:00:00Z', 'soon')).toBe('')
  })
})

describe('fetchControlPlaneReach', () => {
  const reach = {
    api_url: 'http://localho.st/api',
    state: 'not_reachable' as const,
    reason: 'No external URL is set for this Temps instance.',
    fix: 'Set the external URL under Settings.',
    setup_path: '/settings',
  }

  test('asks the server with the deploy key and returns its answer', async () => {
    const seen: { url: string; authorization: string | null }[] = []
    const fetcher = (async (url: string, init?: RequestInit) => {
      seen.push({ url, authorization: new Headers(init?.headers).get('authorization') })
      return Response.json(reach)
    }) as unknown as typeof fetch
    expect(await fetchControlPlaneReach('http://temps.test/api', 'test-token', fetcher)).toEqual(reach)
    expect(seen).toEqual([
      { url: 'http://temps.test/api/system/control-plane-reach', authorization: 'Bearer test-token' },
    ])
  })

  test('says nothing when the server has no answer, so a deploy never fails on it', async () => {
    for (const status of [401, 403, 404, 500]) {
      const fetcher = (async () => new Response('no', { status })) as unknown as typeof fetch
      expect(await fetchControlPlaneReach('http://temps.test/api', 'test-token', fetcher)).toBeNull()
    }
    const broken = (async () => {
      throw new Error('connection refused')
    }) as unknown as typeof fetch
    expect(await fetchControlPlaneReach('http://temps.test/api', 'test-token', broken)).toBeNull()
  })
})
