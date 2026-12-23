// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import {
  errorsForAllEnvironments,
  networkReportsForAllEnvironments,
} from './error-setup-links'

test('the setup links open every environment', () => {
  expect(errorsForAllEnvironments('synthetic')).toBe(
    '/projects/synthetic/errors?env=all'
  )
  // The setup's DSN names no environment, so neither do its reports.
  const url = new URL(
    networkReportsForAllEnvironments('synthetic'),
    'https://console.example.test'
  )
  expect(url.pathname).toBe('/projects/synthetic/telemetry-logs')
  expect(url.searchParams.get('service')).toBe('sentry.nel')
  expect(url.searchParams.get('env')).toBe('all')
})
