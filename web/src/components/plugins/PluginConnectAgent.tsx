// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { ConnectAgentPanel } from '@/components/agent-handoff/ConnectAgentPanel'
import { Button } from '@/components/ui/button'
import { ReadFailure } from '@/components/ui/read-failure'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { pluginAiToolsOptions } from '@/hooks/usePluginAiTools'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'
import { cn } from '@/lib/utils'
import { useQuery } from '@tanstack/react-query'
import { Plug } from 'lucide-react'

/**
 * The plugin header's "Connect agent" control: a prompt that gives a coding
 * agent this plugin's tools.
 */
export function PluginConnectAgent({
  name,
  displayName,
  open,
  onOpenChange,
  onAiAccess,
  className,
}: {
  name: string
  displayName: string
  open: boolean
  onOpenChange: (open: boolean) => void
  /** Opens the plugin's AI access, where its tools are allowed. */
  onAiAccess: () => void
  className?: string
}) {
  const isAdmin = useIsInstanceAdmin()
  const tools = useQuery({ ...pluginAiToolsOptions(name), enabled: isAdmin })
  const off = tools.data !== undefined && !tools.data.enabled
  return (
    <>
      <Button
        variant="outline"
        size="sm"
        className={cn('h-7 gap-2 px-2.5', className)}
        title={`Connect a coding agent to ${displayName}`}
        onClick={() => onOpenChange(true)}
      >
        <Plug className="size-3.5" aria-hidden="true" />
        <span className="max-sm:sr-only">Connect agent</span>
      </Button>
      <Dialog open={open} onOpenChange={onOpenChange}>
        <DialogContent className="max-h-[85dvh] max-w-2xl overflow-y-auto">
          <DialogHeader>
            <DialogTitle>Connect agent</DialogTitle>
            <DialogDescription>
              Use {displayName} from Claude Code, Codex, Cursor or another
              coding agent.
            </DialogDescription>
          </DialogHeader>
          <ConnectAgentPanel
            plugin={name}
            aiAccessUnread={
              tools.isError && tools.data === undefined ? (
                <ReadFailure
                  resource="the plugin's AI access"
                  error={tools.error}
                  onRetry={() => void tools.refetch()}
                  retrying={tools.isFetching}
                />
              ) : undefined
            }
            aiAccessOff={
              off ? (
                <>
                  <p>
                    Agents see its tools marked disabled, and cannot run them
                    until it is allowed.
                  </p>
                  <Button
                    variant="outline"
                    size="sm"
                    className="mt-2"
                    onClick={onAiAccess}
                  >
                    AI access
                  </Button>
                </>
              ) : undefined
            }
          />
        </DialogContent>
      </Dialog>
    </>
  )
}
