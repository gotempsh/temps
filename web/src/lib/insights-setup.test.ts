// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { insightSetup } from './insights-setup'

describe('insightSetup', () => {
  test('a goal feature links to the conversions card', () => {
    expect(insightSetup('conversion_impact', 'shop', 'x')).toEqual({
      requirement: 'goal',
      line: 'No conversion goal is defined.',
      action: {
        label: 'Add a goal',
        href: '/projects/shop/analytics/conversions',
      },
    })
  })

  test('experiments accept a goal or a funnel', () => {
    expect(insightSetup('experiments', 'shop', null).line).toBe(
      'No goal or funnel to measure.'
    )
  })

  test('revenue and AI link to where they are connected', () => {
    expect(insightSetup('person_revenue', 'shop', null).action).toEqual({
      label: 'Connect provider',
      href: '/projects/shop/revenue',
    })
    expect(insightSetup('ai_cost_per_customer', 'shop', null).action).toEqual({
      label: 'Open AI gateway',
      href: '/ai-gateway',
    })
  })

  test('cookieless retention links to identity settings', () => {
    const setup = insightSetup('retention', 'shop', 'server words')
    expect(setup.line).toContain('cookieless tracking')
    expect(setup.action?.href).toBe(
      '/projects/shop/analytics/settings#visitor-identity'
    )
  })

  test('a storage limit shows the server reason and no button', () => {
    const setup = insightSetup(
      'funnel_drop_off_latency',
      'shop',
      'Request logs are stored in ClickHouse.'
    )
    expect(setup).toEqual({
      requirement: 'storage',
      line: 'Request logs are stored in ClickHouse.',
    })
  })
})
