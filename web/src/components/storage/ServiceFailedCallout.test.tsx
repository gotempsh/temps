// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, it } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import type { ServiceReadiness } from '@/api/client/types.gen'
import { ServiceFailedCallout } from './ServiceFailedCallout'

const noop = () => {}
const INTERRUPTED =
  'Creating this service was interrupted before it finished, so it may have no container yet.'

function render(
  props: Partial<Parameters<typeof ServiceFailedCallout>[0]> = {}
) {
  return renderToStaticMarkup(
    <ServiceFailedCallout
      status="failed"
      topology="standalone"
      errorMessage={INTERRUPTED}
      onStart={noop}
      onDelete={noop}
      {...props}
    />
  )
}

describe('ServiceFailedCallout', () => {
  // #2503: a service whose creation was interrupted used to sit in Pending
  // with nothing saying why. It is now failed, and the page says what
  // happened and offers both ways out.
  it('explains an interrupted creation and offers Start and Delete', () => {
    const html = render()
    expect(html).toContain('Service failed')
    expect(html).toContain('was interrupted before it finished')
    expect(html).toContain('>Start<')
    expect(html).toContain('>Delete<')
  })

  it('says no reason was recorded rather than showing nothing', () => {
    expect(render({ errorMessage: null })).toContain('No reason was recorded.')
  })

  it('renders nothing for a service that has not failed', () => {
    for (const status of ['pending', 'running', 'stopped', 'starting']) {
      expect(render({ status })).toBe('')
    }
  })

  it('leaves a cluster to its own callout', () => {
    expect(render({ topology: 'cluster' })).toBe('')
  })

  it('leaves a failed readiness check to the readiness panel', () => {
    const readiness: ServiceReadiness = {
      phase: 'failed',
      started_at: '2026-10-09T10:00:00Z',
      deadline_secs: 180,
      reason: null,
      restart_count: 0,
      failure: {
        kind: 'timeout',
        reason: 'No usable answer before the deadline',
        log_excerpt: [],
        next_actions: ['view_logs'],
      },
    }
    expect(render({ readiness })).toBe('')
  })
})
