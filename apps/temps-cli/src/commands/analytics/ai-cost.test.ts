// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { describeCustomer, describePlan, dollars } from './ai-cost'

describe('ai cost', () => {
  test('small amounts keep their cents', () => {
    expect(dollars(2.5)).toBe('$2.50')
    expect(dollars(0.0042)).toBe('$0.0042')
    expect(dollars(0)).toBe('$0.00')
  })

  test('a customer reads as cost, volume and what they pay', () => {
    expect(
      describeCustomer({
        user_id: 'u-pro',
        plan: 'pro',
        requests: 12,
        input_tokens: 1000,
        output_tokens: 500,
        cost_usd: 2,
        requests_without_price: 1,
        mrr: [{ currency: 'USD', amount_minor: 2000 }],
        cost_share_of_mrr: 0.1,
        person_path: '/projects/1/analytics/persons/profile?user_id=u-pro',
      }),
    ).toBe('u-pro [pro]: $2.00 over 12 requests (1 without a price); USD 20.00 MRR, AI is 10.0% of it')
  })

  test('a plan without a name says so', () => {
    expect(describePlan({ plan: null, customers: 2, cost_usd: 1, cost_per_customer_usd: 0.5 })).toBe(
      '(no plan): $1.00 for 2 customers, $0.50 each',
    )
  })
})
