// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, describe, expect, test } from 'bun:test'
import { client } from '@/api/client/client.gen'
import { createBulkActivationJob } from '@/api/client/sdk.gen'
import { attachHttpStatus } from '@/lib/http-error-status'
import { restoreApiClient } from '@/test/api-client'
import { problemStatus, problemValue } from './cloud-telemetry-activation'

const original = client.getConfig()
afterEach(() => {
  restoreApiClient(original)
  client.interceptors.error.eject(attachHttpStatus)
})

const BATCH_ID = '00000000-0000-4000-8000-000000000001'

/** Submit a plan through the generated SDK against a canned 409 body. */
async function submitAgainst(body: Record<string, unknown>): Promise<unknown> {
  // As the console wires it (App.tsx): the HTTP status is copied onto the
  // thrown body when the body has no `status` of its own.
  if (!client.interceptors.error.exists(attachHttpStatus)) {
    client.interceptors.error.use(attachHttpStatus)
  }
  client.setConfig({
    baseUrl: 'http://console.example.test/api',
    fetch: (async () =>
      new Response(JSON.stringify(body), {
        status: 409,
        headers: { 'Content-Type': 'application/problem+json' },
      })) as unknown as typeof fetch,
  })
  try {
    await createBulkActivationJob({
      body: { plan_token: 'plan' },
      throwOnError: true,
    })
  } catch (error) {
    return error
  }
  throw new Error('the submit was expected to be refused')
}

describe('a 409 from submitting an activation plan', () => {
  test('is recognised, with the job to switch to, when the job state is in job_status', async () => {
    // The body the server sends: no `status` key of its own.
    const error = await submitAgainst({
      type: 'https://temps.sh/probs/bulk-activation-plan-already-submitted',
      title: 'This Activation Plan Was Already Submitted',
      batch_id: BATCH_ID,
      job_status: 'completed',
      status_path: `/otel/cloud-telemetry/bulk-jobs/${BATCH_ID}`,
    })
    expect(problemStatus(error)).toBe(409)
    expect(problemValue(error, 'batch_id')).toBe(BATCH_ID)
  })

  test('was not recognised when the job state overwrote the numeric status', async () => {
    // The shape the server used to send: a string `status` stopped the
    // interceptor from attaching 409, so the console's recovery never fired.
    const error = await submitAgainst({
      title: 'This Activation Plan Was Already Submitted',
      status: 'completed',
      batch_id: BATCH_ID,
    })
    expect(problemStatus(error)).toBeUndefined()
  })
})
