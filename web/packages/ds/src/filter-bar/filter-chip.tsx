// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  forwardRef,
  type ButtonHTMLAttributes,
  type KeyboardEvent,
  type ReactElement,
  type ReactNode,
} from 'react'
import { X } from 'lucide-react'
import { cn } from '../lib/cn'

export type FilterChipProps = {
  /** The field's name, for the accessible names: "Edit Country filter". */
  label: string
  /** Muted part: "Country:", "Path is". Empty for booleans and flags. */
  prefix?: string
  /** "Spain", "≥ 500 ms", "Bots only". */
  value: string
  /** Identifiers, IPs and paths. */
  mono?: boolean
  icon?: ReactNode
  /** Opens the editor. Without it (a flag) the chip has only its ×. */
  onEdit?: () => void
  onRemove: () => void
  /**
   * Wraps the body button, so a page can anchor a popover to it
   * (`body => <PopoverTrigger asChild>{body}</PopoverTrigger>`).
   */
  wrapBody?: (body: ReactElement) => ReactNode
  bodyRef?: (node: HTMLButtonElement | null) => void
  className?: string
}

const ChipBody = forwardRef<
  HTMLButtonElement,
  ButtonHTMLAttributes<HTMLButtonElement>
>(function ChipBody({ className, ...props }, ref) {
  return (
    <button
      ref={ref}
      type="button"
      className={cn(
        'inline-flex h-full min-w-0 items-center gap-1 rounded-s-md ps-2 pe-1 hover:bg-accent focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring',
        className
      )}
      {...props}
    />
  )
})

/**
 * One active filter: the body opens its editor, the × removes it, and Delete
 * or Backspace on the focused body removes it too. Sentence case, never
 * uppercase; the value carries the meaning, not a colour.
 */
export function FilterChip({
  label,
  prefix,
  value,
  mono,
  icon,
  onEdit,
  onRemove,
  wrapBody,
  bodyRef,
  className,
}: FilterChipProps) {
  const full = prefix ? `${prefix} ${value}` : value
  const content = (
    <>
      {icon ? (
        <span className="flex shrink-0 items-center" aria-hidden="true">
          {icon}
        </span>
      ) : null}
      <span className="min-w-0 max-w-64 truncate">
        {prefix ? (
          <span className="text-muted-foreground">{prefix} </span>
        ) : null}
        <span className={cn('font-medium', mono && 'font-mono')}>{value}</span>
      </span>
    </>
  )
  const onKeyDown = (event: KeyboardEvent<HTMLButtonElement>) => {
    if (event.key === 'Delete' || event.key === 'Backspace') {
      event.preventDefault()
      onRemove()
    }
  }
  const body = onEdit ? (
    <ChipBody
      ref={bodyRef}
      title={full}
      aria-label={`Edit ${label} filter`}
      onClick={onEdit}
      onKeyDown={onKeyDown}
    >
      {content}
    </ChipBody>
  ) : (
    <span
      className="inline-flex min-w-0 items-center gap-1 ps-2 pe-1"
      title={full}
    >
      {content}
    </span>
  )
  return (
    <div
      role="group"
      aria-label={`${label} filter`}
      className={cn(
        'inline-flex h-7 max-w-full items-center rounded-md border bg-secondary text-xs text-secondary-foreground',
        className
      )}
    >
      {onEdit && wrapBody ? wrapBody(body) : body}
      <button
        type="button"
        aria-label={`Remove ${label} filter`}
        onClick={onRemove}
        className="inline-flex h-full shrink-0 items-center rounded-e-md px-1.5 text-muted-foreground hover:bg-accent hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
      >
        <X className="size-3.5" aria-hidden="true" />
      </button>
    </div>
  )
}
