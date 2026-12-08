// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Button } from '@/components/ui/button'
import { cn } from '@/lib/utils'
import { Sparkles } from 'lucide-react'

/**
 * The overview's always-visible way into the AI assistant. Its label stays
 * on phones too: it is the entry point, not an accelerator.
 */
export function OverviewAskAiButton({
  onAsk,
  label = 'Ask about traffic',
  title = "Ask AI about this project's traffic and conversions",
  className,
}: {
  onAsk: () => void
  label?: string
  title?: string
  className?: string
}) {
  return (
    <Button
      variant="outline"
      size="sm"
      className={cn('h-7 gap-1.5 text-xs', className)}
      onClick={onAsk}
      title={title}
    >
      <Sparkles className="size-3.5 shrink-0" aria-hidden="true" />
      {label}
    </Button>
  )
}
