// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { HUB_QUESTIONS } from './hub-questions'
import { hubClient, renderHub } from './InsightsHub.test-data'

test('every question links to where its report lives', () => {
  const html = renderHub(hubClient())
  for (const q of HUB_QUESTIONS) {
    expect(html).toContain(q.question)
    expect(html).toContain(`href="/projects/shop/${q.path}"`)
  }
})

test('a question that is not set up says so, with the reason', () => {
  const html = renderHub(hubClient())
  expect(html).toContain('Needs setup')
  expect(html).toContain('title="No AI gateway request in the last 30 days."')
  expect(html).toContain('Ready')
})
