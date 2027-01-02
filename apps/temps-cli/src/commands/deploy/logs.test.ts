// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { test, expect, describe } from 'bun:test'
import type { DeploymentJobResponse } from '../../api/types.gen.js'
import { LATE_LOG_WINDOW_MS } from '../../lib/deployment-logs.js'
import { runWithApi } from '../../lib/mock-api.js'
import { registerDeployCommands } from './index.js'
import {
  FollowRefused,
  followBackoffMs,
  followDeploymentLogs,
  formatLogMessage,
  parseLogEntries,
  type FollowDeps,
} from './logs.js'

describe('parseLogEntries', () => {
  test('passes an array through untouched', () => {
    const entries = [{ message: 'hi' }]
    expect(parseLogEntries(entries)).toBe(entries)
  })

  test('returns nothing for non-string, non-array data', () => {
    expect(parseLogEntries(undefined)).toEqual([])
    expect(parseLogEntries(42)).toEqual([])
  })

  test('parses each JSONL line into a structured entry', () => {
    const raw = [
      JSON.stringify({ timestamp: '2026-01-01T00:00:00Z', level: 'info', message: 'starting', line: 3 }),
      JSON.stringify({ message: 'no line number given' }),
    ].join('\n')

    expect(parseLogEntries(raw)).toEqual([
      { timestamp: '2026-01-01T00:00:00Z', level: 'info', message: 'starting', line: 3 },
      { timestamp: undefined, level: undefined, message: 'no line number given', line: 2 },
    ])
  })

  test('falls back to a plain-text message when a line is not valid JSON', () => {
    // Build logs are not always JSON — a raw stdout line must still show up,
    // not silently vanish from the log stream.
    const raw = 'Building image...\nStep 1/5 : FROM node:20'

    expect(parseLogEntries(raw)).toEqual([
      { message: 'Building image...', line: 1 },
      { message: 'Step 1/5 : FROM node:20', line: 2 },
    ])
  })

  test('drops blank lines instead of emitting empty entries', () => {
    const raw = 'first\n\n\nsecond\n'
    expect(parseLogEntries(raw)).toEqual([
      { message: 'first', line: 1 },
      { message: 'second', line: 2 },
    ])
  })
})

describe('formatLogMessage', () => {
  test('renders a message with no level as plain text', () => {
    expect(formatLogMessage({ message: 'plain message' })).toBe('plain message')
  })

  test('includes the message for every known level', () => {
    for (const level of ['info', 'success', 'warning', 'error']) {
      expect(formatLogMessage({ message: 'hello', level })).toContain('hello')
    }
  })

  test('falls back to a muted color for an unrecognized level rather than throwing', () => {
    expect(formatLogMessage({ message: 'weird', level: 'trace' })).toContain('weird')
  })

  test('prefixes a formatted timestamp when present', () => {
    const out = formatLogMessage({ message: 'msg', timestamp: '2026-01-01T00:00:00Z' })
    expect(out).toContain('msg')
    expect(out.length).toBeGreaterThan('msg'.length)
  })
})

/** A structured log line as the server writes it. */
const entry = (line: number, message: string) =>
  JSON.stringify({ level: 'info', message, timestamp: `2026-06-01T12:00:00.${String(line).padStart(6, '0')}Z`, line })

const job = (id: number, jobId: string, status: string, finishedAt: string | null = null): DeploymentJobResponse =>
  ({ id, job_id: jobId, name: jobId.toUpperCase(), status, log_id: `log-${jobId}`, finished_at: finishedAt }) as DeploymentJobResponse

/**
 * A deployment as the API would answer about it, a clock that only the
 * follower's own waits advance, and everything the follower asked and said.
 */
class World {
  now = Date.parse('2026-06-01T12:00:00Z')
  deployment: { status: string; finished_at?: string | null } = { status: 'running' }
  jobs: DeploymentJobResponse[] = []
  /** Raw log lines by `job_id`; a job that is not here has no log (404). */
  logs = new Map<string, string[]>()
  requests: string[] = []
  printed: string[] = []
  sleeps: number[] = []
  retries: string[] = []
  leftOut: string[] = []
  incomplete: string[][] = []
  recovered = 0
  /** Run after each wait, with the number of waits so far: what happens meanwhile. */
  meanwhile: (waits: number) => void = () => {}
  /** Answers instead of the normal one, for a request whose name it is given. */
  instead: (request: string) => { status?: number; reason?: string } | undefined = () => undefined

  at(msAgo: number): string {
    return new Date(this.now - msAgo).toISOString()
  }

  private answer<T>(request: string, data: () => T | undefined) {
    this.requests.push(request)
    const failure = this.instead(request)
    if (failure) return Promise.resolve({ ...failure, serverNowMs: this.now })
    const value = data()
    return Promise.resolve(value === undefined ? { status: 404, serverNowMs: this.now } : { data: value, status: 200, serverNowMs: this.now })
  }

  deps(): FollowDeps {
    return {
      deployment: () => this.answer('deployment', () => this.deployment),
      jobs: () => this.answer('jobs', () => this.jobs),
      jobLog: (jobId, tail) =>
        this.answer(`log ${jobId} ${tail ?? 'all'}`, () => {
          const lines = this.logs.get(jobId)
          if (!lines) return undefined
          return (tail === undefined ? lines : lines.slice(-tail)).map((line) => `${line}\n`).join('')
        }),
      print: (of, line) => this.printed.push(`${of.name}: ${line.message}`),
      onRetry: (reason, waitMs) => this.retries.push(`${reason} (${waitMs})`),
      onRecovered: () => {
        this.recovered++
      },
      onLeftOut: (of, reason) => this.leftOut.push(`${of.name}: ${reason}`),
      onIncomplete: (jobNames) => this.incomplete.push(jobNames),
      sleep: async (ms) => {
        this.sleeps.push(ms)
        if (this.sleeps.length > 500) throw new Error('the follow never ended')
        this.now += ms
        this.meanwhile(this.sleeps.length)
      },
    }
  }

  logRequests(jobId: string): string[] {
    return this.requests.filter((request) => request.startsWith(`log ${jobId} `))
  }
}

describe('following the logs of a deployment that ended long ago', () => {
  function ended(): World {
    const world = new World()
    world.deployment = { status: 'completed', finished_at: world.at(3_600_000) }
    world.jobs = [
      job(1, 'prepare', 'success', world.at(3_660_000)),
      job(2, 'build', 'success', world.at(3_630_000)),
      job(3, 'deploy', 'success', world.at(3_600_000)),
      job(4, 'crons', 'skipped'),
      job(5, 'alerts', 'pending'),
    ]
    world.logs.set('build', [entry(1, 'Building'), entry(2, 'Built')])
    world.logs.set('deploy', [entry(1, 'Deployed')])
    return world
  }

  test('prints every log once and returns without waiting', async () => {
    const world = ended()
    await followDeploymentLogs(world.deps())

    expect(world.printed).toEqual(['BUILD: Building', 'BUILD: Built', 'DEPLOY: Deployed'])
    expect(world.sleeps).toEqual([])
    // One read per job that began, by its job_id; none for the job that never did.
    expect(world.requests).toEqual(['deployment', 'jobs', 'log prepare all', 'log build all', 'log deploy all', 'log crons all'])
  })

  test('a job that ended without a log is not an error', async () => {
    const world = ended()
    await followDeploymentLogs(world.deps())
    expect(world.retries).toEqual([])
    expect(world.logRequests('prepare')).toEqual(['log prepare all'])
  })
})

describe('following the logs of a deployment that is going', () => {
  function going(): World {
    const world = new World()
    world.jobs = [job(1, 'build', 'running'), job(2, 'deploy', 'pending')]
    world.logs.set('build', [entry(1, 'step 1')])
    return world
  }

  /** Ends the build, then the deploy job and the deployment, after the given waits. */
  function finishing(world: World, buildEndsAt: number, allEndsAt: number): void {
    const build = world.logs.get('build')!
    world.meanwhile = (waits) => {
      if (waits < buildEndsAt) build.push(entry(build.length + 1, `step ${build.length + 1}`))
      if (waits === buildEndsAt) {
        world.jobs = [job(1, 'build', 'success', world.at(0)), job(2, 'deploy', 'running')]
        world.logs.set('deploy', [entry(1, 'Starting container')])
      }
      if (waits === allEndsAt) {
        world.jobs = [world.jobs[0]!, job(2, 'deploy', 'success', world.at(0))]
        world.deployment = { status: 'completed', finished_at: world.at(0) }
      }
    }
  }

  test('prints each line once as it is written and ends after the deployment does', async () => {
    const world = going()
    finishing(world, 5, 8)
    await followDeploymentLogs(world.deps())

    expect(world.printed).toEqual([
      'BUILD: step 1',
      'BUILD: step 2',
      'BUILD: step 3',
      'BUILD: step 4',
      'BUILD: step 5',
      'DEPLOY: Starting container',
    ])
    // It ended by itself, once the late-log window of the last job had passed.
    const waited = world.sleeps.reduce((sum, ms) => sum + ms, 0)
    expect(waited).toBeGreaterThanOrEqual(8000 + LATE_LOG_WINDOW_MS)
    expect(waited).toBeLessThan(8000 + LATE_LOG_WINDOW_MS + 3000)
  })

  test('reads the whole log once, then only windows at its end', async () => {
    const world = going()
    world.logs.set('build', Array.from({ length: 5000 }, (_, index) => entry(index + 1, `old ${index + 1}`)))
    finishing(world, 5, 8)
    await followDeploymentLogs(world.deps())

    const reads = world.logRequests('build')
    expect(reads[0]).toBe('log build all')
    expect(reads.slice(1, -1).length).toBeGreaterThan(5)
    expect(reads.slice(1, -1).every((request) => Number(request.split(' ')[2]) <= 8)).toBe(true)
    expect(world.printed.filter((line) => line.startsWith('BUILD'))).toHaveLength(5004)
  })

  test('the read that closes the log of a job that ended takes all of it', async () => {
    // With logs kept as chunks in object storage, the server cuts a window
    // out of a copy made when the job ended: what the container wrote
    // after that is only in a read of the whole log.
    const world = going()
    finishing(world, 2, 3)
    const deploy = () => world.logs.get('deploy')!
    const ends = world.meanwhile
    world.meanwhile = (waits) => {
      ends(waits)
      if (waits === 3 + 5) deploy().push(entry(2, 'Listening on port 3000'), entry(3, 'Log streaming complete'))
    }
    const deps = world.deps()
    const readLog = deps.jobLog
    // A window of the deploy log never holds more than its first line.
    deps.jobLog = async (jobId, tail) => {
      const read = await readLog(jobId, tail)
      return jobId === 'deploy' && tail !== undefined && read.data !== undefined ? { ...read, data: `${deploy()[0]}\n` } : read
    }
    await followDeploymentLogs(deps)

    expect(world.printed.filter((line) => line.startsWith('DEPLOY'))).toEqual([
      'DEPLOY: Starting container',
      'DEPLOY: Listening on port 3000',
      'DEPLOY: Log streaming complete',
    ])
    expect(world.logRequests('deploy').at(-1)).toBe('log deploy all')
    expect(world.logRequests('build').at(-1)).toBe('log build all')
    expect(world.incomplete).toEqual([])
  })

  test('does not ask for the log of a job that has not begun', async () => {
    const world = going()
    finishing(world, 5, 8)
    await followDeploymentLogs(world.deps())
    const firstDeployRead = world.requests.indexOf('log deploy all')
    // Five polls passed before the deploy job began.
    expect(world.requests.slice(0, firstDeployRead).filter((request) => request === 'jobs')).toHaveLength(6)
  })

  test('stops asking how the deployment is going once it ended', async () => {
    const world = going()
    finishing(world, 2, 3)
    await followDeploymentLogs(world.deps())
    // Polls 1 to 4 ask; the fourth reads the terminal state.
    expect(world.requests.filter((request) => request === 'deployment')).toHaveLength(4)
    expect(world.requests.filter((request) => request === 'jobs').length).toBeGreaterThan(20)
  })

  test('a line written after its job ended is still printed', async () => {
    // The server copies a container's start-up output into the deploy job's
    // log for 15 seconds, which can be after that job ended.
    const world = going()
    finishing(world, 2, 3)
    const ends = world.meanwhile
    world.meanwhile = (waits) => {
      ends(waits)
      if (waits === 3 + 13) world.logs.get('deploy')!.push(entry(2, 'Log streaming complete'))
    }
    await followDeploymentLogs(world.deps())
    expect(world.printed.at(-1)).toBe('DEPLOY: Log streaming complete')
    expect(world.printed.filter((line) => line.includes('Log streaming complete'))).toHaveLength(1)
  })

  test('a log the server replaced with only its late lines is followed into the new one', async () => {
    // With logs archived to object storage when a job ends, the server
    // removes its local copy, and the start-up output written after that
    // starts a new one: its reads then answer with the late lines alone,
    // numbered from 1 again. What was read while the job ran is not
    // printed twice, and the late lines are printed once each.
    const world = going()
    finishing(world, 2, 3)
    const ends = world.meanwhile
    world.meanwhile = (waits) => {
      ends(waits)
      if (waits === 3 + 4) world.logs.set('deploy', [entry(1, 'Listening on port 3000')])
      if (waits === 3 + 13) world.logs.get('deploy')!.push(entry(2, 'Log streaming complete'))
    }
    await followDeploymentLogs(world.deps())

    expect(world.printed.filter((line) => line.startsWith('DEPLOY'))).toEqual([
      'DEPLOY: Starting container',
      'DEPLOY: Listening on port 3000',
      'DEPLOY: Log streaming complete',
    ])
    expect(world.incomplete).toEqual([])
    expect(world.retries).toEqual([])
  })

  test('asks less and less often for the log of a job that ended and says nothing', async () => {
    const world = going()
    finishing(world, 2, 3)
    await followDeploymentLogs(world.deps())
    // 20 polls pass between the end of the build and the end of its window.
    const afterTheEnd = world.logRequests('build').length - 3
    expect(afterTheEnd).toBeGreaterThanOrEqual(2)
    expect(afterTheEnd).toBeLessThanOrEqual(7)
  })

  test('a line written while a poll is in flight is neither lost nor printed twice', async () => {
    const world = going()
    finishing(world, 6, 8)
    const build = world.logs.get('build')!
    const deps = world.deps()
    const readLog = deps.jobLog
    let written = 0
    deps.jobLog = (jobId, tail) => {
      // Every read of the build log races with a writer.
      if (jobId === 'build' && world.jobs[0]!.status === 'running') {
        build.push(entry(build.length + 1, `racing ${++written}`))
      }
      return readLog(jobId, tail)
    }
    await followDeploymentLogs(deps)

    const printed = world.printed.filter((line) => line.startsWith('BUILD')).map((line) => line.slice('BUILD: '.length))
    expect(printed).toEqual(build.map((line) => JSON.parse(line).message))
    expect(written).toBeGreaterThan(5)
  })
})

describe('following through failures', () => {
  function going(): World {
    const world = new World()
    world.deployment = { status: 'completed', finished_at: world.at(3_600_000) }
    world.jobs = [job(1, 'build', 'running')]
    world.logs.set('build', [entry(1, 'step 1')])
    return world
  }

  test('waits longer after each failed poll, says so, and carries on where it was', async () => {
    const world = going()
    const build = world.logs.get('build')!
    let down = false
    world.instead = () => (down ? { reason: 'Unable to reach the server: ECONNREFUSED' } : undefined)
    world.meanwhile = (waits) => {
      if (waits === 2) down = true
      if (waits === 9) {
        down = false
        build.push(entry(2, 'step 2'), entry(3, 'step 3'))
      }
      if (waits === 11) world.jobs = [job(1, 'build', 'success', world.at(60_000))]
    }
    await followDeploymentLogs(world.deps())

    expect(world.sleeps.slice(0, 11)).toEqual([1000, 1000, 1000, 2000, 4000, 8000, 10_000, 10_000, 10_000, 1000, 1000])
    expect(world.retries).toHaveLength(7)
    expect(world.retries[0]).toBe('Could not read the deployment jobs: Unable to reach the server: ECONNREFUSED (1000)')
    expect(world.retries.at(-1)).toContain('(10000)')
    expect(world.recovered).toBe(1)
    expect(world.printed).toEqual(['BUILD: step 1', 'BUILD: step 2', 'BUILD: step 3'])
  })

  test('a server that answers 500 is retried the same way', async () => {
    const world = going()
    let polls = 0
    world.instead = (request) => (request === 'jobs' && ++polls <= 3 ? { status: 500, reason: 'HTTP 500: database is down' } : undefined)
    world.meanwhile = (waits) => {
      if (waits === 4) world.jobs = [job(1, 'build', 'success', world.at(60_000))]
    }
    await followDeploymentLogs(world.deps())
    expect(world.retries).toEqual([
      'Could not read the deployment jobs: HTTP 500: database is down (1000)',
      'Could not read the deployment jobs: HTTP 500: database is down (2000)',
      'Could not read the deployment jobs: HTTP 500: database is down (4000)',
    ])
    expect(world.recovered).toBe(1)
    expect(world.printed).toEqual(['BUILD: step 1'])
  })

  test('a failed read of a log is tried again without losing or repeating a line', async () => {
    const world = going()
    const build = world.logs.get('build')!
    let failing = false
    world.instead = (request) => (failing && request.startsWith('log build') ? { reason: 'socket hang up' } : undefined)
    world.meanwhile = (waits) => {
      if (waits === 1) {
        build.push(entry(2, 'step 2'))
        failing = true
      }
      if (waits === 3) failing = false
      if (waits === 4) world.jobs = [job(1, 'build', 'success', world.at(60_000))]
    }
    await followDeploymentLogs(world.deps())
    expect(world.retries).toEqual(['Could not read the logs of BUILD: socket hang up (1000)', 'Could not read the logs of BUILD: socket hang up (2000)'])
    expect(world.printed).toEqual(['BUILD: step 1', 'BUILD: step 2'])
  })

  test('a log the server keeps refusing is left out, and the follow still ends', async () => {
    const world = new World()
    world.deployment = { status: 'failed', finished_at: world.at(3_600_000) }
    world.jobs = [job(1, 'build', 'failure', world.at(3_600_000)), job(2, 'deploy', 'cancelled')]
    world.logs.set('deploy', [entry(1, 'Cancelled')])
    world.instead = (request) => (request.startsWith('log build') ? { status: 500, reason: 'HTTP 500: unreadable' } : undefined)
    await followDeploymentLogs(world.deps())

    expect(world.logRequests('build')).toHaveLength(5)
    // Four waits, then it is given up on without another one, and the end
    // says that what was printed is not all there was.
    expect(world.retries).toHaveLength(4)
    expect(world.leftOut).toEqual(['BUILD: Could not read the logs of BUILD: HTTP 500: unreadable'])
    expect(world.incomplete).toEqual([['BUILD']])
    expect(world.printed).toEqual(['DEPLOY: Cancelled'])
  })

  test('a follow that read every log to its end does not say it is incomplete', async () => {
    const world = going()
    world.meanwhile = (waits) => {
      if (waits === 2) world.jobs = [job(1, 'build', 'success', world.at(60_000))]
    }
    await followDeploymentLogs(world.deps())
    expect(world.incomplete).toEqual([])
    expect(world.leftOut).toEqual([])
  })

  test('a log that cannot be read does not hold back the logs of the other jobs', async () => {
    const world = new World()
    world.deployment = { status: 'failed', finished_at: world.at(3_600_000) }
    world.jobs = [job(1, 'build', 'failure', world.at(3_600_000)), job(2, 'deploy', 'success', world.at(3_600_000))]
    world.logs.set('build', [entry(1, 'Building')])
    world.logs.set('deploy', [entry(1, 'Deployed')])
    world.instead = (request) => (request.startsWith('log build') ? { status: 500, reason: 'HTTP 500: unreadable' } : undefined)
    await followDeploymentLogs(world.deps())

    // The deploy log is read in the poll in which the build log failed,
    // before any wait, and only once.
    expect(world.requests.slice(0, 4)).toEqual(['deployment', 'jobs', 'log build all', 'log deploy all'])
    expect(world.sleeps.length).toBeGreaterThan(0)
    expect(world.logRequests('deploy')).toEqual(['log deploy all'])
    expect(world.printed).toEqual(['DEPLOY: Deployed'])
    expect(world.retries[0]).toBe('Could not read the logs of BUILD: HTTP 500: unreadable (1000)')
  })

  test('a log whose read never gets an answer is left out too, and the follow still ends', async () => {
    // The request of this one log times out at every try, while the server
    // answers everything else.
    const world = new World()
    world.deployment = { status: 'completed', finished_at: world.at(3_600_000) }
    world.jobs = [job(1, 'build', 'success', world.at(3_600_000)), job(2, 'deploy', 'success', world.at(3_600_000))]
    world.logs.set('build', [entry(1, 'Building')])
    world.logs.set('deploy', [entry(1, 'Deployed')])
    world.instead = (request) => (request.startsWith('log build') ? { reason: 'The operation timed out' } : undefined)
    await followDeploymentLogs(world.deps())

    expect(world.logRequests('build')).toHaveLength(5)
    expect(world.leftOut).toEqual(['BUILD: Could not read the logs of BUILD: The operation timed out'])
    expect(world.incomplete).toEqual([['BUILD']])
    expect(world.printed).toEqual(['DEPLOY: Deployed'])
  })

  test('a log whose end the server cannot cut out is read whole instead', async () => {
    const world = going()
    const build = world.logs.get('build')!
    // Every read of a window fails; a read of the whole log works.
    world.instead = (request) => (/^log build \d+$/.test(request) ? { status: 500, reason: 'HTTP 500: too many chunks' } : undefined)
    world.meanwhile = (waits) => {
      if (waits <= 6) build.push(entry(build.length + 1, `step ${build.length + 1}`))
      if (waits === 7) world.jobs = [job(1, 'build', 'success', world.at(60_000))]
    }
    await followDeploymentLogs(world.deps())

    expect(world.printed).toEqual(build.map((line) => `BUILD: ${JSON.parse(line).message}`))
    expect(world.printed).toHaveLength(7)
    // Two windows failed, and no window was asked for after them.
    expect(world.retries).toEqual([
      'Could not read the logs of BUILD: HTTP 500: too many chunks (1000)',
      'Could not read the logs of BUILD: HTTP 500: too many chunks (2000)',
    ])
    const reads = world.logRequests('build')
    expect(reads.filter((request) => request !== 'log build all')).toHaveLength(2)
    expect(reads.slice(3).every((request) => request === 'log build all')).toBe(true)
  })

  test('a refusal ends the follow instead of retrying for ever', async () => {
    for (const status of [401, 403, 404]) {
      const world = going()
      world.instead = (request) => (request === 'deployment' ? { status, reason: `HTTP ${status}: no` } : undefined)
      await expect(followDeploymentLogs(world.deps())).rejects.toBeInstanceOf(FollowRefused)
      expect(world.sleeps).toEqual([])
    }
  })

  test('the wait doubles from one second up to ten', () => {
    expect([1, 2, 3, 4, 5, 6, 20].map(followBackoffMs)).toEqual([1000, 2000, 4000, 8000, 10_000, 10_000, 10_000])
  })
})

describe('deployments logs', () => {
  const text = (body: string) => new Response(body, { headers: { 'content-type': 'text/plain; charset=utf-8' } })
  const longAgo = '2026-01-01T00:00:00Z'
  const routes = {
    'GET /projects/by-slug/web': { id: 7, slug: 'web', name: 'web' },
    'GET /projects/7/deployments/42': { id: 42, status: 'completed', finished_at: longAgo },
    'GET /projects/7/deployments/42/jobs': {
      jobs: [
        { id: 31, job_id: 'build_image', name: 'Build', status: 'success', log_id: 'a', finished_at: longAgo },
        { id: 32, job_id: 'deploy_container', name: 'Deploy', status: 'success', log_id: 'b', finished_at: longAgo },
      ],
      total: 2,
    },
    'GET /projects/7/deployments/42/jobs/build_image/logs': () => text(`${entry(1, 'Building')}\n${entry(2, 'Built')}\n`),
    'GET /projects/7/deployments/42/jobs/deploy_container/logs': () => new Response('gone', { status: 404 }),
  }

  test('reads the log of each job by its job_id', async () => {
    const run = await runWithApi(registerDeployCommands, ['deployments', 'logs', '-p', 'web', '-d', '42'], routes)
    expect(run.exitCode).toBe(0)
    // The whole log: the server's own cut of it (`tail`) can lack what was
    // written after the job ended.
    expect(run.requests).toEqual([
      'GET /projects/by-slug/web',
      'GET /projects/7/deployments/42/jobs',
      'GET /projects/7/deployments/42/jobs/build_image/logs',
      'GET /projects/7/deployments/42/jobs/deploy_container/logs',
    ])
    expect(run.stdout).toContain('=== Build ===')
    expect(run.stdout).toContain('Building')
    expect(run.stdout).toContain('No logs available for this job')
  })

  test('--lines cuts each log to its last lines', async () => {
    const run = await runWithApi(registerDeployCommands, ['deployments', 'logs', '-p', 'web', '-d', '42', '--lines', '1'], routes)
    expect(run.stdout).toContain('Built')
    expect(run.stdout).not.toContain('Building')
  })

  test('--follow on a deployment that ended prints its logs and ends', async () => {
    const run = await runWithApi(registerDeployCommands, ['deployments', 'logs', '-p', 'web', '-d', '42', '--follow'], routes)
    expect(run.error).toBeUndefined()
    expect(run.exitCode).toBe(0)
    expect(run.requests).toEqual([
      'GET /projects/by-slug/web',
      'GET /projects/7/deployments/42/jobs',
      'GET /projects/7/deployments/42',
      'GET /projects/7/deployments/42/jobs',
      'GET /projects/7/deployments/42/jobs/build_image/logs',
      'GET /projects/7/deployments/42/jobs/deploy_container/logs',
    ])
    expect(run.stdout).toContain('[Build]')
    expect(run.stdout).toContain('Building')
    expect(run.stdout).toContain('Built')
  })

  test('--follow says why it stops when the server refuses the read', async () => {
    const run = await runWithApi(registerDeployCommands, ['deployments', 'logs', '-p', 'web', '-d', '42', '--follow'], {
      ...routes,
      'GET /projects/7/deployments/42': () => Response.json({ title: 'Forbidden', detail: 'The key cannot read deployments' }, { status: 403 }),
    })
    expect(run.exitCode).toBe(1)
    expect(run.stderr).toContain('Could not read the deployment: HTTP 403: The key cannot read deployments')
  })
})
