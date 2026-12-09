// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { CopyButton } from '@/components/ui/copy-button'
import { cn } from '@/lib/utils'

/**
 * A group's short ID (`SHOP-12`) with a copy button: the name people paste
 * into a commit message, a chat or the errors search to come back here.
 */
export function ShortId({
  value,
  className,
}: {
  value: string
  className?: string
}) {
  return (
    <span
      className={cn(
        'inline-flex items-center gap-0.5 rounded-md border px-1.5 font-mono text-xs',
        className
      )}
      title="Short ID: paste it in the errors search, or write 'Fixes' and it in a commit"
    >
      {value}
      <CopyButton
        value={value}
        minimal
        label="Copy short ID"
        className="h-6 w-6 p-0"
      />
    </span>
  )
}

/** A page title or breadcrumb for a group, led by its short ID when known. */
export function groupTitle(
  group: { short_id?: string | null; title?: string | null },
  fallback: string
): string {
  const title = group.title || fallback
  return group.short_id ? `${group.short_id} · ${title}` : title
}
