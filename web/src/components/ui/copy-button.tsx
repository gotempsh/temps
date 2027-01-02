// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

'use client'

import * as React from 'react'
import { type LucideIcon, CheckIcon, CopyIcon, XIcon } from 'lucide-react'
import { toast } from 'sonner'
import {
  Tooltip,
  TooltipContent,
  TooltipProvider,
  TooltipTrigger,
} from '@/components/ui/tooltip'

import { cn } from '@/lib/utils'
import { ButtonProps } from '@/components/ui/button'
import { writeToClipboard } from '@/lib/clipboard'

interface CopyButtonProps extends Omit<ButtonProps, 'value'> {
  /** The text, or a function that builds it when the button is pressed. */
  value: string | (() => string)
  icon?: LucideIcon
  children?: React.ReactNode
  minimal?: boolean
  /** Overrides the tooltip text and the accessible label. */
  label?: string
  /** Also confirm a copy with this toast, for a copy whose check mark is
   * easy to miss (in a menu, say). */
  copiedToast?: { title: string; description?: string }
}

/**
 * Copy `value` to the clipboard, or throw explaining why not.
 *
 * `navigator.clipboard` only exists in a secure context, which is not an edge
 * case here: a self-hosted instance reached over plain http on a LAN address
 * does not have it. So this falls back to a selection-based copy when the API
 * is missing, and lets the caller report a genuine failure — a checkmark shown
 * over an empty clipboard is only discovered later, by pasting the wrong thing
 * somewhere it matters.
 */
export function CopyButton({
  value,
  icon: IdleIcon = CopyIcon,
  className,
  children,
  minimal = false,
  label = 'Copy to clipboard',
  copiedToast,
  onClick,
  ...props
}: CopyButtonProps) {
  const [state, setState] = React.useState<'idle' | 'copied' | 'failed'>('idle')

  React.useEffect(() => {
    if (state === 'idle') return
    const timeout = setTimeout(() => setState('idle'), 2000)
    return () => clearTimeout(timeout)
  }, [state])

  const handleCopy = async () => {
    try {
      await writeToClipboard(typeof value === 'function' ? value() : value)
      setState('copied')
      if (copiedToast) {
        toast.success(copiedToast.title, {
          description: copiedToast.description,
        })
      }
    } catch (e) {
      // Both the icon and a toast: the icon alone is easy to miss, and the
      // reason (almost always an insecure origin) is not guessable.
      setState('failed')
      toast.error("Couldn't copy to clipboard", {
        description:
          e instanceof Error && e.message
            ? e.message
            : 'Your browser blocked the copy. Select the text and copy it manually.',
      })
    }
  }

  const Icon =
    state === 'copied' ? CheckIcon : state === 'failed' ? XIcon : IdleIcon

  const buttonContent = (
    <button
      type="button"
      tabIndex={0}
      aria-label={label}
      className={cn(
        'inline-flex items-center justify-center gap-2 text-sm font-medium transition-colors hover:bg-accent hover:text-accent-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2 disabled:pointer-events-none disabled:opacity-50',
        state === 'failed' && 'text-destructive',
        className
      )}
      {...props}
      // A caller's handler runs first and can cancel the copy; it never
      // replaces it (a menu item rendering this `asChild` passes its own).
      onClick={(event) => {
        onClick?.(event)
        if (!event.defaultPrevented) void handleCopy()
      }}
    >
      {children}
      <Icon className="h-4 w-4" />
    </button>
  )

  if (minimal) {
    return buttonContent
  }

  return (
    <TooltipProvider>
      <Tooltip>
        <TooltipTrigger asChild>{buttonContent}</TooltipTrigger>
        <TooltipContent>
          <p>
            {state === 'copied'
              ? 'Copied'
              : state === 'failed'
                ? 'Copy failed'
                : label}
          </p>
        </TooltipContent>
      </Tooltip>
    </TooltipProvider>
  )
}
