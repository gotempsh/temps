// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Button } from '@/components/ui/button'
import { cn } from '@/lib/utils'
import {
  parseTerminalEvent,
  resizeMessage,
  type TerminalEvent,
} from '@/components/ai/chat-terminal'
import { RotateCw } from 'lucide-react'
import { useEffect, useRef, useState } from 'react'
import { Terminal } from 'xterm'
import { FitAddon } from 'xterm-addon-fit'
import 'xterm/css/xterm.css'
import {
  containerTerminalUrl,
  describeSessionEnd,
  terminalOutputWriter,
} from './container-terminal'

// Dark in both console themes: programs pick ANSI colors for a dark background.
const TERMINAL_THEME = {
  background: '#0a0a0a',
  foreground: '#e5e5e5',
  cursor: '#e5e5e5',
  selectionBackground: '#525252',
}

type SessionStatus = 'connecting' | 'connected' | 'ended'

const STATUS_LABEL: Record<SessionStatus, string> = {
  connecting: 'Connecting…',
  connected: 'Connected',
  ended: 'Session ended',
}

const STATUS_DOT: Record<SessionStatus, string> = {
  connecting: 'bg-yellow-500',
  connected: 'bg-emerald-500',
  ended: 'bg-muted-foreground',
}

interface ContainerTerminalSessionProps {
  projectId: string
  environmentId: string
  containerId: string
  /** The connection was refused, so what allowed it may no longer hold. */
  onRefused: () => void
}

/**
 * One interactive shell. It lives as long as this component: leaving the page
 * or the tab ends the shell in the container.
 */
export function ContainerTerminalSession({
  projectId,
  environmentId,
  containerId,
  onRefused,
}: ContainerTerminalSessionProps) {
  const hostRef = useRef<HTMLDivElement>(null)
  const onRefusedRef = useRef(onRefused)
  const [attempt, setAttempt] = useState(0)
  const [status, setStatus] = useState<SessionStatus>('connecting')
  const [endReason, setEndReason] = useState('')

  useEffect(() => {
    onRefusedRef.current = onRefused
  }, [onRefused])

  useEffect(() => {
    const host = hostRef.current
    if (!host) return

    const terminal = new Terminal({
      cursorBlink: true,
      fontFamily: 'ui-monospace, SFMono-Regular, Menlo, Consolas, monospace',
      fontSize: 13,
      scrollback: 5000,
      theme: TERMINAL_THEME,
    })
    const fit = new FitAddon()
    terminal.loadAddon(fit)
    terminal.open(host)
    fit.fit()

    const socket = new WebSocket(
      containerTerminalUrl(
        { projectId, environmentId, containerId },
        document.baseURI
      )
    )
    socket.binaryType = 'arraybuffer'
    let opened = false
    let disposed = false
    let lastEvent: TerminalEvent | null = null
    const writeOutput = terminalOutputWriter(terminal)

    const sendInput = (bytes: Uint8Array<ArrayBuffer>) => {
      if (socket.readyState === WebSocket.OPEN) socket.send(bytes)
    }
    const sendSize = () => {
      if (socket.readyState === WebSocket.OPEN) {
        socket.send(resizeMessage(terminal.cols, terminal.rows))
      }
    }

    const encoder = new TextEncoder()
    terminal.onData((data) => sendInput(encoder.encode(data)))
    // Mouse reports are raw bytes, not text.
    terminal.onBinary((data) =>
      sendInput(Uint8Array.from(data, (char) => char.charCodeAt(0)))
    )
    terminal.onResize(sendSize)

    socket.onopen = () => {
      opened = true
      setStatus('connected')
      sendSize()
      terminal.focus()
    }
    socket.onmessage = ({ data }: MessageEvent<string | ArrayBuffer>) => {
      if (typeof data === 'string') {
        lastEvent = parseTerminalEvent(data) ?? lastEvent
      } else {
        writeOutput(new Uint8Array(data))
      }
    }
    socket.onclose = () => {
      if (disposed) return
      terminal.options.disableStdin = true
      terminal.options.cursorBlink = false
      setEndReason(describeSessionEnd(opened, lastEvent))
      setStatus('ended')
      if (!opened) onRefusedRef.current()
    }

    const resizeObserver = new ResizeObserver(() => fit.fit())
    resizeObserver.observe(host)

    return () => {
      disposed = true
      resizeObserver.disconnect()
      socket.close()
      terminal.dispose()
    }
  }, [projectId, environmentId, containerId, attempt])

  const handleReconnect = () => {
    setStatus('connecting')
    setEndReason('')
    setAttempt((current) => current + 1)
  }

  return (
    <div className="flex h-full min-h-96 flex-col bg-background">
      {/* Sticky: in a short window the page scrolls to the prompt, and the way
          to reopen an ended session must stay in view. */}
      <div className="sticky top-0 z-10 flex min-h-11 flex-wrap items-center gap-x-3 gap-y-2 border-b bg-background px-4 py-2 text-xs sm:px-6 lg:px-8">
        <div role="status" className="flex min-w-0 flex-1 items-center gap-1.5">
          <span
            className={cn('size-1.5 shrink-0 rounded-full', STATUS_DOT[status])}
            aria-hidden="true"
          />
          <span className="shrink-0">{STATUS_LABEL[status]}</span>
          {endReason && (
            <span className="min-w-0 break-words text-muted-foreground">
              {endReason}
            </span>
          )}
        </div>
        {status === 'ended' && (
          <Button
            type="button"
            variant="outline"
            size="sm"
            onClick={handleReconnect}
          >
            <RotateCw className="mr-1.5 size-4" aria-hidden="true" />
            Open new terminal
          </Button>
        )}
      </div>
      <div className="min-h-0 flex-1 bg-neutral-950 px-4 py-3 sm:px-6 lg:px-8">
        <div
          ref={hostRef}
          role="group"
          className="h-full overflow-hidden"
          aria-label="Container terminal"
        />
      </div>
    </div>
  )
}
