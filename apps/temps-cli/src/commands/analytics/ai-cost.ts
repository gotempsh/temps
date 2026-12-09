// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * `temps analytics ai-cost` (ADR-126 D8): AI gateway cost per customer and
 * per plan, against what they pay.
 */

import type { Command } from 'commander'
import { requireAuth } from '../../config/store.js'
import { setupClient, client, getErrorMessage } from '../../lib/api-client.js'
import { resolveAnalyticsProject } from './project.js'
import { listAiCostByCustomer } from '../../api/sdk.gen.js'
import type { CustomerAiCost, PlanAiCost } from '../../api/types.gen.js'
import { withSpinner } from '../../ui/spinner.js'
import { newline, header, json, colors, info } from '../../ui/output.js'
import { parsePositive } from './persons.js'
import { describeMoney } from './error-impact.js'

export function dollars(value: number): string {
  return value > 0 && value < 0.01 ? `$${value.toFixed(4)}` : `$${value.toFixed(2)}`
}

/** One customer as a line: cost, volume, then what they pay. */
export function describeCustomer(customer: CustomerAiCost): string {
  const plan = customer.plan ? ` [${customer.plan}]` : ''
  const unpriced = customer.requests_without_price > 0 ? ` (${customer.requests_without_price} without a price)` : ''
  const paid = describeMoney(customer.mrr, 'MRR')
  const share =
    customer.cost_share_of_mrr === null || customer.cost_share_of_mrr === undefined
      ? ''
      : `, AI is ${(customer.cost_share_of_mrr * 100).toFixed(1)}% of it`
  return `${customer.user_id}${plan}: ${dollars(customer.cost_usd)} over ${customer.requests} requests${unpriced}${paid ? `; ${paid}${share}` : ''}`
}

export function describePlan(plan: PlanAiCost): string {
  return `${plan.plan ?? '(no plan)'}: ${dollars(plan.cost_usd)} for ${plan.customers} customers, ${dollars(plan.cost_per_customer_usd)} each`
}

async function aiCost(options: {
  project?: string
  start?: string
  end?: string
  planTrait?: string
  plan?: string
  page?: string
  pageSize?: string
  json?: boolean
}): Promise<void> {
  const page = options.page === undefined ? undefined : parsePositive(options.page, '--page')
  const page_size = options.pageSize === undefined ? undefined : parsePositive(options.pageSize, '--page-size')
  await requireAuth()
  await setupClient()
  const projectId = (await resolveAnalyticsProject(options.project)).id
  const response = await withSpinner('Attributing AI cost to customers...', async () => {
    const { data, error } = await listAiCostByCustomer({
      client,
      path: { project_id: projectId },
      query: {
        start: options.start,
        end: options.end,
        plan_trait: options.planTrait,
        plan: options.plan,
        page,
        page_size,
      },
    })
    if (error || !data) throw new Error(getErrorMessage(error))
    return data
  })
  if (options.json) {
    json(response)
    return
  }
  header(`AI cost per customer (${response.total} customers)`)
  info(colors.muted(`${response.window_start} to ${response.window_end}`))
  info(
    `Attributed ${dollars(response.attributed_cost_usd)}; unattributed ${dollars(response.unattributed_cost_usd)} over ${response.unattributed_requests} requests`,
  )
  if (response.cost_per_paying_customer_usd !== null && response.cost_per_paying_customer_usd !== undefined) {
    info(
      `${response.paying_customers} paying customers cost ${dollars(response.paying_customers_cost_usd)}, ${dollars(response.cost_per_paying_customer_usd)} each`,
    )
  }
  if (response.total === 0) info(colors.muted(response.attribution))
  newline()
  for (const customer of response.customers) info(describeCustomer(customer))
  if (response.plans.length > 0) {
    newline()
    header('Per plan')
    for (const plan of response.plans) info(describePlan(plan))
  }
  if (response.total_pages > response.page) {
    info(colors.muted(`Page ${response.page} of ${response.total_pages}; use --page ${response.page + 1}`))
  }
  for (const note of response.not_included) info(colors.muted(`Not included: ${note}`))
  newline()
}

export function registerAnalyticsAiCostCommands(analytics: Command): void {
  analytics
    .command('ai-cost')
    .description("AI gateway cost per customer and per plan, against what they pay (requests tagged 'user:<user id>')")
    .option('-p, --project <project>', 'Project slug or ID')
    .option('--start <iso>', 'Window start (default 30 days before --end, at most 90 days)')
    .option('--end <iso>', 'Window end (default now)')
    .option('--plan-trait <name>', 'The person trait naming their plan (default plan)')
    .option('--plan <value>', 'Only customers on this plan')
    .option('--page <n>', 'Page, from 1')
    .option('--page-size <n>', 'Customers per page (default 20, at most 100)')
    .option('--json', 'Output in JSON format')
    .action(aiCost)
}
