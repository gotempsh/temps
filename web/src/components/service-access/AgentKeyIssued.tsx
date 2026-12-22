// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import { useEffect, useRef, type ReactNode } from 'react'
import { Link } from 'react-router'
import { Button } from '@temps-sdk/ui'
import { Callout, fmtDateTime } from '@temps-sdk/ds'
import type { IssuedAgentKeyResponse } from '@/api/client'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { CopyButton } from '@/components/ui/copy-button'
import { HighlightedCode } from '@/components/ui/code-block'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { AgentProxyNotice } from './AgentProxyNotice'
import { agentKeysPath } from './agent-keys'
import type { AgentKeyIssuedContext } from './AgentKeyForm'

/**
 * The agent key, shown once on the page that issued it, with the command
 * that runs an agent under it. The command never contains the key: it goes
 * in `TEMPS_API_KEY`, so it stays out of shell history.
 */
export function AgentKeyIssued({
  issued,
  context,
  done,
}: {
  issued: IssuedAgentKeyResponse
  context: AgentKeyIssuedContext
  /** The primary button that leaves the result. */
  done: ReactNode
}) {
  const headingRef = useRef<HTMLHeadingElement | null>(null)
  // The form unmounts when the key is issued; move focus to the result so
  // the secret is announced and reachable.
  useEffect(() => headingRef.current?.focus(), [])
  return (
    <Card>
      <CardHeader>
        <CardTitle
          ref={headingRef}
          tabIndex={-1}
          className="text-xl focus-visible:outline-none"
        >
          Agent key created
        </CardTitle>
      </CardHeader>
      <CardContent className="space-y-4">
        <Callout tone="warning" title="Copy it now">
          You won&apos;t see this key again once you leave this page.
        </Callout>
        <div className="space-y-2">
          <Label htmlFor="new-agent-key">Agent key</Label>
          <div className="flex gap-2">
            <Input
              id="new-agent-key"
              value={issued.api_key}
              readOnly
              autoComplete="off"
              spellCheck={false}
              className="font-mono text-sm"
              onFocus={(event) => event.currentTarget.select()}
            />
            <CopyButton
              value={issued.api_key}
              variant="outline"
              size="icon"
              label="Copy agent key"
            />
          </div>
          <p className="text-xs text-muted-foreground">
            Set it as <code>TEMPS_API_KEY</code> where the agent runs. Keep it
            out of the command so it stays out of your shell history.
          </p>
        </div>
        <div className="space-y-2">
          <h3 className="text-sm font-medium">Run the agent</h3>
          <div className="flex items-start justify-between gap-2 rounded-md bg-muted p-3">
            <pre className="min-w-0 whitespace-pre-wrap text-xs leading-relaxed [overflow-wrap:anywhere]">
              <HighlightedCode code={issued.command} language="bash" />
            </pre>
            <CopyButton
              value={issued.command}
              minimal
              label="Copy command"
              className="shrink-0 rounded p-1"
            />
          </div>
        </div>
        <AgentProxyNotice />
        <dl className="grid grid-cols-1 gap-2 rounded-md bg-muted p-3 text-sm sm:grid-cols-[max-content_1fr] sm:gap-x-4">
          <dt className="text-muted-foreground">Name</dt>
          <dd className="[overflow-wrap:anywhere]">{issued.key.name}</dd>
          <dt className="text-muted-foreground">Vault</dt>
          <dd className="[overflow-wrap:anywhere]">{context.vaultName}</dd>
          <dt className="text-muted-foreground">Bundle</dt>
          <dd className="[overflow-wrap:anywhere]">{context.bundleName}</dd>
          {issued.key.expires_at && (
            <>
              <dt className="text-muted-foreground">Expires</dt>
              <dd>
                <time dateTime={issued.key.expires_at}>
                  {fmtDateTime(issued.key.expires_at)}
                </time>
              </dd>
            </>
          )}
        </dl>
        <div className="flex flex-col-reverse gap-2 sm:flex-row sm:justify-end">
          <Button variant="outline" asChild>
            <Link to={agentKeysPath(issued.key.vault_id)}>View vault</Link>
          </Button>
          {done}
        </div>
      </CardContent>
    </Card>
  )
}
