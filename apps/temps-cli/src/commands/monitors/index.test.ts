// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { test, expect, describe } from 'bun:test'
import {
  acceptedStatuses,
  acceptedStatusesText,
  failureThreshold,
  failureThresholdText,
  historyTimeRange,
  isValidCheckInterval,
  isValidMonitorType,
  normalizeCheckPath,
  statusReason,
  statusText,
  uptimeColor,
} from './index.js'
import { colors } from '../../ui/output.js'

describe('isValidMonitorType', () => {
  test('accepts the known monitor types', () => {
    expect(isValidMonitorType('http')).toBe(true)
    expect(isValidMonitorType('tcp')).toBe(true)
    expect(isValidMonitorType('ping')).toBe(true)
  })

  test('rejects an unsupported type rather than sending it to the API', () => {
    expect(isValidMonitorType('https')).toBe(false)
  })
})

describe('isValidCheckInterval', () => {
  test('accepts the fixed set of interval seconds', () => {
    expect(isValidCheckInterval(60)).toBe(true)
    expect(isValidCheckInterval(1800)).toBe(true)
  })

  test('rejects an arbitrary interval not offered by the backend', () => {
    expect(isValidCheckInterval(120)).toBe(false)
  })
})

describe('normalizeCheckPath', () => {
  test('trims whitespace around a valid path', () => {
    expect(normalizeCheckPath('  /healthz  ')).toBe('/healthz')
  })

  test('passes undefined through untouched', () => {
    expect(normalizeCheckPath(undefined)).toBeUndefined()
  })

  test('rejects a path missing the leading slash', () => {
    // An agent forgetting the leading "/" would otherwise reach the API as
    // an invalid check path with no clear error until the request fails.
    expect(() => normalizeCheckPath('api/healthz')).toThrow(
      /--check-path must start with "\/"/,
    )
  })
})

describe('uptimeColor', () => {
  test('uses success at and above 99%', () => {
    expect(uptimeColor(99)).toBe(colors.success)
    expect(uptimeColor(100)).toBe(colors.success)
  })

  test('uses warning between 95% and 99%', () => {
    expect(uptimeColor(95)).toBe(colors.warning)
    expect(uptimeColor(98.9)).toBe(colors.warning)
  })

  test('uses error below 95%', () => {
    expect(uptimeColor(94.9)).toBe(colors.error)
    expect(uptimeColor(0)).toBe(colors.error)
  })
})

describe('historyTimeRange', () => {
  test('subtracts the requested number of days from a fixed reference date', () => {
    const now = new Date('2026-08-08T12:00:00.000Z')
    const { startTime, endTime } = historyTimeRange(7, now)
    expect(endTime).toBe('2026-08-08T12:00:00.000Z')
    expect(startTime).toBe('2026-08-01T12:00:00.000Z')
  })

  test('handles a range spanning a month boundary', () => {
    const now = new Date('2026-03-02T00:00:00.000Z')
    const { startTime } = historyTimeRange(5, now)
    expect(startTime).toBe('2026-02-25T00:00:00.000Z')
  })
})

describe('acceptedStatuses', () => {
  test('an absent flag leaves the default to the server', () => {
    expect(acceptedStatuses(undefined)).toBeUndefined()
  })

  test('splits codes, classes and ranges', () => {
    expect(acceptedStatuses('200')).toEqual(['200'])
    expect(acceptedStatuses(' 2XX, 401,300-399 ')).toEqual(['2xx', '401', '300-399'])
  })

  test('refuses an empty list', () => {
    expect(() => acceptedStatuses(' , ')).toThrow('--accepted-statuses')
  })

  test('names the default', () => {
    expect(acceptedStatusesText([])).toBe('any response below 500 (default)')
    expect(acceptedStatusesText(['200', '401'])).toBe('200, 401')
  })
})

describe('statusText and statusReason', () => {
  test('a healthy application that answers a 401 is up, with the code', () => {
    const status = {
      current_status: 'operational',
      last_check_message: 'Returning HTTP 401',
      last_check_http_status: 401,
    }
    expect(statusText(status)).toBe('UP, returning HTTP 401')
    expect(statusReason(status)).toBeNull()
    expect(statusText({ current_status: 'operational', last_check_http_status: 200 })).toBe('UP')
  })

  test('every other status is named, with why', () => {
    expect(statusText({ current_status: 'major_outage' })).toBe('DOWN')
    expect(statusText({ current_status: 'degraded' })).toBe('DEGRADED')
    expect(statusText({ current_status: 'no_address' })).toBe('NO ADDRESS')
    expect(statusText({})).toBe('UNKNOWN')
    const unverified = { current_status: 'unknown', last_check_message: 'Temps answered HTTP 403 itself' }
    expect(statusText(unverified)).toBe('UNVERIFIED')
    expect(statusReason(unverified)).toBe('Temps answered HTTP 403 itself')
  })
})

describe('failureThreshold', () => {
  test('is left out when the flag is not passed', () => {
    expect(failureThreshold(undefined)).toBeUndefined()
  })

  test('takes a whole number from 1 to 10', () => {
    expect(failureThreshold('1')).toBe(1)
    expect(failureThreshold(' 3 ')).toBe(3)
    expect(failureThreshold('10')).toBe(10)
  })

  test('refuses anything else before a request is sent', () => {
    for (const value of ['0', '11', '-2', '2.5', 'three', '']) {
      expect(() => failureThreshold(value)).toThrow('--failure-threshold takes a whole number from 1 to 10')
    }
  })
})

describe('failureThresholdText', () => {
  test('names the default, including a server that does not report the setting', () => {
    expect(failureThresholdText(1)).toBe('1 failed check (default)')
    expect(failureThresholdText(undefined)).toBe('1 failed check (default)')
  })

  test('says how many failures in a row open an outage', () => {
    expect(failureThresholdText(3)).toBe('3 failed checks in a row')
  })
})
