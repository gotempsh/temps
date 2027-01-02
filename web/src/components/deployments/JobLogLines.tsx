// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  defaultRangeExtractor,
  type Range as IndexRange,
  useVirtualizer,
} from '@tanstack/react-virtual'
import AnsiToHtml from 'ansi-to-html'
import {
  memo,
  type ReactNode,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from 'react'
import { flushSync } from 'react-dom'
import type { JobLogEntry } from './job-log-state'
import { textLineCount, widestColumns } from './log-text-size'

/** Height of one line of text: `text-xs` (12px) at `leading-relaxed` (1.625). */
const LINE_HEIGHT_PX = 19.5
const PANE_PADDING_PX = 16
/**
 * A log this short is drawn whole: there is nothing to save, and the
 * browser's own find, select and read-aloud then see all of it.
 */
const DRAW_ALL_LINES_MAX = 200

const ansiConverter = new AnsiToHtml({
  fg: 'var(--foreground)',
  bg: 'var(--muted)',
  escapeXML: true,
})

/** Entries are immutable, so each message is converted once. */
const htmlByEntry = new WeakMap<JobLogEntry, string>()

function messageHtml(log: JobLogEntry): string {
  let html = htmlByEntry.get(log)
  if (html === undefined) {
    html = ansiConverter.toHtml(log.message)
    htmlByEntry.set(log, html)
  }
  return html
}

function levelColor(level: string): string {
  switch (level.toLowerCase()) {
    case 'error':
      return 'text-red-700 dark:text-red-500'
    case 'warning':
    case 'warn':
      return 'text-yellow-700 dark:text-yellow-500'
    case 'success':
      return 'text-green-700 dark:text-green-500'
    case 'info':
      return 'text-blue-600 dark:text-blue-500'
    default:
      return 'text-muted-foreground'
  }
}

/** Local time with milliseconds. */
function formatTimestamp(timestamp: string): string {
  const date = new Date(timestamp)
  const pad = (value: number, length = 2) =>
    value.toString().padStart(length, '0')
  return `${pad(date.getHours())}:${pad(date.getMinutes())}:${pad(date.getSeconds())}.${pad(date.getMilliseconds(), 3)}`
}

const ROW_CLASS = 'flex gap-2 items-start leading-relaxed'
const LINE_NUMBER_CLASS =
  'text-muted-foreground select-none min-w-[3ch] text-right shrink-0'
const TIMESTAMP_CLASS =
  'text-muted-foreground text-[10px] whitespace-nowrap shrink-0'

interface LogLineProps {
  log: JobLogEntry
  index: number
  /** Distance from the top of the lines, in px. */
  top: number
  measure: (element: HTMLElement | null) => void
}

const LogLine = memo(function LogLine({
  log,
  index,
  top,
  measure,
}: LogLineProps) {
  return (
    <div
      ref={measure}
      data-index={index}
      data-line={log.line}
      className={`${ROW_CLASS} absolute left-0 w-max min-w-full hover:bg-muted/50`}
      style={{ top }}
    >
      <span className={LINE_NUMBER_CLASS}>{log.line}</span>
      <span className={`min-w-[1ch] shrink-0 ${levelColor(log.level)}`}>●</span>
      <span
        className="whitespace-pre flex-1"
        dangerouslySetInnerHTML={{ __html: messageHtml(log) }}
      />
      <span className={TIMESTAMP_CLASS}>{formatTimestamp(log.timestamp)}</span>
    </div>
  )
})

/** Line number of the drawn row that holds `node`, if it is inside `pane`. */
function lineOf(node: Node | null, pane: HTMLElement): number | undefined {
  if (!node || !pane.contains(node)) return undefined
  const element = node instanceof Element ? node : node.parentElement
  const line = element?.closest<HTMLElement>('[data-line]')?.dataset.line
  return line === undefined ? undefined : Number(line)
}

function isFindShortcut(event: KeyboardEvent): boolean {
  if (event.key === 'F3') return true
  const key = event.key.toLowerCase()
  return (event.ctrlKey || event.metaKey) && (key === 'f' || key === 'g')
}

interface JobLogLinesProps {
  logs: JobLogEntry[]
  /** Shown instead of the lines when there are none. */
  empty: ReactNode
}

/**
 * The scrolling log pane. Only the lines on screen are in the page, so a
 * 10,000-line log costs what a short one does. What the browser does with the
 * whole log still works: a selection keeps its two ends in the page while it
 * scrolls away, and copying it or opening the browser's find draws every line
 * first.
 *
 * It opens at the newest line and follows it. A reader who scrolls up stays on
 * the line they are reading, also when old lines fall off the top.
 */
export function JobLogLines({ logs, empty }: JobLogLinesProps) {
  const paneRef = useRef<HTMLDivElement>(null)
  const [drawAll, setDrawAll] = useState(false)
  const everyLine = drawAll || logs.length <= DRAW_ALL_LINES_MAX
  // One array for as long as the lines stay the same, so scrolling a log that
  // is drawn whole does not build its rows again.
  const everyIndex = useMemo(
    () => (everyLine ? logs.map((_, index) => index) : null),
    [everyLine, logs]
  )

  const rangeExtractor = useCallback(
    (range: IndexRange) => {
      if (everyIndex) return everyIndex
      const indexes = new Set(defaultRangeExtractor(range))
      // A row that holds an end of the selection stays in the page: removing
      // it would drop that end. Read here rather than from `selectionchange`,
      // which comes later than a scroll that follows the click.
      const pane = paneRef.current
      const selection = document.getSelection()
      for (const node of [selection?.anchorNode, selection?.focusNode]) {
        const line = pane && node ? lineOf(node, pane) : undefined
        if (line === undefined) continue
        const index = logs.findIndex((log) => log.line === line)
        if (index !== -1) indexes.add(index)
      }
      return [...indexes].sort((a, b) => a - b)
    },
    [everyIndex, logs]
  )
  const getItemKey = useCallback((index: number) => logs[index].line, [logs])
  const estimateSize = useCallback(
    (index: number) => textLineCount(logs[index].message) * LINE_HEIGHT_PX,
    [logs]
  )
  // TanStack Virtual deliberately returns mutable measurement functions.
  // eslint-disable-next-line react-hooks/incompatible-library
  const virtualizer = useVirtualizer({
    count: logs.length,
    getScrollElement: () => paneRef.current,
    getItemKey,
    estimateSize,
    rangeExtractor,
    measureElement: (element) => element.getBoundingClientRect().height,
    overscan: 20,
    paddingStart: PANE_PADDING_PX,
    paddingEnd: PANE_PADDING_PX,
    anchorTo: 'end',
    followOnAppend: true,
    scrollEndThreshold: 8,
  })

  // Lines that are already there when the pane opens were never appended.
  useLayoutEffect(() => {
    const pane = paneRef.current
    if (pane) pane.scrollTop = pane.scrollHeight
  }, [])

  useEffect(() => {
    // The browser reads the selection after this event, so lines drawn here
    // are in what it copies.
    const onCopy = () => {
      const pane = paneRef.current
      const selection = document.getSelection()
      if (!pane || !selection || selection.isCollapsed) return
      const range = selection.getRangeAt(0)
      if (!range.intersectsNode(pane)) return
      const indexOf = (node: Node, outside: number) => {
        const line = lineOf(node, pane)
        return line === undefined
          ? outside
          : logs.findIndex((log) => log.line === line)
      }
      const first = indexOf(range.startContainer, 0)
      const last = indexOf(range.endContainer, logs.length - 1)
      const drawn = virtualizer
        .getVirtualItems()
        .filter((row) => row.index >= first && row.index <= last).length
      if (drawn >= last - first + 1) return
      flushSync(() => setDrawAll(true))
      setTimeout(() => setDrawAll(drawAll))
    }
    const onKeyDown = (event: KeyboardEvent) => {
      // There is no event for the find bar closing, so the lines stay.
      if (isFindShortcut(event)) flushSync(() => setDrawAll(true))
    }
    document.addEventListener('copy', onCopy)
    window.addEventListener('keydown', onKeyDown, true)
    return () => {
      document.removeEventListener('copy', onCopy)
      window.removeEventListener('keydown', onKeyDown, true)
    }
  }, [logs, drawAll, virtualizer])

  const visible = virtualizer.getVirtualItems()
  const measure = virtualizer.measureElement
  const rows = useMemo(
    () =>
      visible.map((row) => (
        <LogLine
          key={row.key}
          log={logs[row.index]}
          index={row.index}
          top={row.start}
          measure={measure}
        />
      )),
    [visible, logs, measure]
  )
  const columns = useMemo(() => widestColumns(logs), [logs])
  const lastLog = logs[logs.length - 1] as JobLogEntry | undefined

  return (
    // Native scroll container (not Radix ScrollArea) — Radix only wires up a
    // vertical scrollbar and its display:table viewport blocks horizontal
    // touch scrolling on mobile, so long log lines got clipped with no way to
    // reach them. A plain overflow-auto div gives reliable two-axis touch
    // scrolling.
    <div
      tabIndex={0}
      ref={paneRef}
      className="h-96 overflow-auto border rounded-md bg-background overscroll-contain [overflow-anchor:none]"
    >
      {lastLog === undefined ? (
        <div className="text-xs font-mono p-4">{empty}</div>
      ) : (
        // w-max + min-w-full lets the pane grow to the longest line so it can
        // be scrolled to horizontally, never shrinking below the viewport.
        <div className="text-xs font-mono px-4 w-max min-w-full">
          {/* As wide as the longest line of the whole log, so the width does
              not change with the lines on screen. */}
          <div aria-hidden className={`${ROW_CLASS} invisible h-0`}>
            <span className={LINE_NUMBER_CLASS}>{lastLog.line}</span>
            <span className="min-w-[1ch] shrink-0">●</span>
            <span className="shrink-0" style={{ width: `${columns}ch` }} />
            <span className={TIMESTAMP_CLASS}>
              {formatTimestamp(lastLog.timestamp)}
            </span>
          </div>
          <div
            className="relative"
            style={{ height: virtualizer.getTotalSize() }}
          >
            {rows}
          </div>
        </div>
      )}
    </div>
  )
}
