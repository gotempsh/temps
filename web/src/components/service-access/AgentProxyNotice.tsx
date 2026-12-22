// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import { Link } from 'react-router'
import { useQuery } from '@tanstack/react-query'
import { Button } from '@temps-sdk/ui'
import { Callout } from '@temps-sdk/ds'
import { getAgentProxyOptions } from '@/api/client/@tanstack/react-query.gen'
import { AGENT_PROXY_SETTINGS_PATH, proxyReady } from './agent-keys'

/**
 * Says why `temps vault run` would be refused right now when the agent proxy
 * is off or not listening, with a link to the page that fixes it. Renders
 * nothing while the status loads, when it cannot be read, or when the proxy
 * is ready: issuing a key never depends on it.
 */
export function AgentProxyNotice({ active = true }: { active?: boolean }) {
  const status = useQuery({ ...getAgentProxyOptions(), enabled: active })
  if (!status.data || proxyReady(status.data)) return null
  const proxy = status.data
  return (
    <Callout
      tone="warning"
      title={
        proxy.enabled ? 'Agent proxy is not listening' : 'Agent proxy is off'
      }
    >
      <div className="space-y-2">
        <p>
          {proxy.reason ??
            'Agents cannot start a session until the proxy is listening.'}
        </p>
        <Button variant="outline" size="sm" asChild>
          <Link to={proxy.setup_path ?? AGENT_PROXY_SETTINGS_PATH}>
            Proxy settings
          </Link>
        </Button>
      </div>
    </Callout>
  )
}
