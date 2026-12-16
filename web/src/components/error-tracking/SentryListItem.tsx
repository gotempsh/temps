// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Badge } from '@/components/ui/badge'
import { cn } from '@/lib/utils'
import { sentryTimestampToMillis } from '@/lib/sentry-timestamp'
import {
  sentryEventTitle,
  sentryExceptions,
  sentryPairs,
} from '@/lib/sentry-utils'
import { SentryEvent } from '@/types/sentry'
import { format } from 'date-fns'
import { Clock, Code, Globe, Layers, Monitor, Paperclip } from 'lucide-react'

interface SentryListItemProps {
  event: SentryEvent
  onClick?: () => void
  className?: string
  /** Files stored with the event, shown as a paperclip and count. */
  attachmentCount?: number
}

export function SentryListItem({
  event,
  onClick,
  className,
  attachmentCount = 0,
}: SentryListItemProps) {
  const sentryData = event.sentry
  const mainException = sentryExceptions(event).slice(-1)[0]
  const tags = sentryPairs(sentryData.tags)
  const breadcrumbs = Array.isArray(sentryData.breadcrumbs)
    ? sentryData.breadcrumbs
    : (sentryData.breadcrumbs?.values ?? [])
  const contexts = sentryData.contexts || {}
  const timestampMs = sentryTimestampToMillis(sentryData.timestamp)

  const getSeverityColor = (level: string) => {
    switch (level?.toLowerCase()) {
      case 'error':
      case 'fatal':
        return 'destructive'
      case 'warning':
        return 'secondary'
      case 'info':
        return 'default'
      default:
        return 'outline'
    }
  }

  return (
    <div
      className={cn(
        'min-w-0 border rounded-lg p-4 hover:bg-accent/50 transition-colors',
        onClick && 'cursor-pointer',
        className
      )}
      onClick={onClick}
    >
      <div className="space-y-3">
        {/* Header Row: Time, Level, Exception */}
        <div className="flex flex-wrap items-start justify-between gap-x-3 gap-y-1">
          <div className="min-w-0 flex-1 basis-56">
            <div className="mb-1 flex flex-wrap items-center gap-x-2 gap-y-1">
              <Clock className="h-3.5 w-3.5 text-muted-foreground flex-shrink-0" />
              <span className="text-sm font-medium">
                {timestampMs !== null
                  ? format(new Date(timestampMs), 'PPpp')
                  : 'Unknown time'}
              </span>
              {sentryData.level && (
                <Badge variant={getSeverityColor(sentryData.level)}>
                  {sentryData.level}
                </Badge>
              )}
            </div>
            <p className="text-sm text-muted-foreground font-mono truncate">
              {sentryEventTitle(event, mainException)}
            </p>
          </div>
          <div className="flex shrink-0 items-center gap-2 text-xs text-muted-foreground">
            {attachmentCount > 0 && (
              <span
                className="inline-flex items-center gap-0.5"
                title={`${attachmentCount} ${attachmentCount === 1 ? 'file' : 'files'} attached`}
              >
                <Paperclip className="h-3 w-3" aria-hidden />
                <span className="sr-only">Attachments:</span>
                {attachmentCount}
              </span>
            )}
            <span className="font-mono">{sentryData.event_id.slice(0, 8)}</span>
          </div>
        </div>

        {/* Exception Type */}
        {mainException?.type && (
          <div className="flex items-center gap-2">
            <Code className="h-3.5 w-3.5 text-muted-foreground" />
            <span className="text-xs font-mono text-muted-foreground">
              {mainException.type}
            </span>
            {mainException.module && (
              <span className="text-xs text-muted-foreground">
                in {mainException.module}
              </span>
            )}
          </div>
        )}

        {/* Context Information Grid */}
        <div className="grid grid-cols-1 sm:grid-cols-2 gap-2 text-xs">
          {/* Environment */}
          {sentryData.environment && (
            <div className="flex items-center gap-1.5">
              <Globe className="h-3 w-3 text-muted-foreground" />
              <span className="text-muted-foreground">Env:</span>
              <span className="font-medium">{sentryData.environment}</span>
            </div>
          )}

          {/* Platform/Runtime */}
          {contexts.runtime && (
            <div className="flex items-center gap-1.5">
              <Layers className="h-3 w-3 text-muted-foreground" />
              <span className="text-muted-foreground">Runtime:</span>
              <span className="font-medium">
                {contexts.runtime.name} {contexts.runtime.version}
              </span>
            </div>
          )}

          {/* OS */}
          {contexts.os && (
            <div className="flex items-center gap-1.5">
              <Monitor className="h-3 w-3 text-muted-foreground" />
              <span className="text-muted-foreground">OS:</span>
              <span className="font-medium">
                {contexts.os.name} {contexts.os.version}
              </span>
            </div>
          )}

          {/* Transaction */}
          {sentryData.transaction && (
            <div className="flex min-w-0 items-center gap-1.5 sm:col-span-2">
              <Layers className="h-3 w-3 text-muted-foreground" />
              <span className="text-muted-foreground">Transaction:</span>
              <span className="font-medium font-mono text-xs truncate">
                {sentryData.transaction}
              </span>
            </div>
          )}
        </div>

        {/* Tags */}
        {tags.length > 0 && (
          <div className="flex flex-wrap gap-1">
            {tags.slice(0, 5).map(([key, value], index) => (
              <Badge key={index} variant="outline" className="text-xs">
                {key}: {value}
              </Badge>
            ))}
            {tags.length > 5 && (
              <Badge variant="outline" className="text-xs">
                +{tags.length - 5} more
              </Badge>
            )}
          </div>
        )}

        {/* Request Info */}
        {sentryData.request && (
          <div className="flex min-w-0 items-center gap-2 text-xs">
            <Badge variant="outline" className="font-mono">
              {sentryData.request.method}
            </Badge>
            <span className="font-mono text-muted-foreground truncate">
              {sentryData.request.url}
            </span>
          </div>
        )}

        {/* Breadcrumbs Count */}
        {breadcrumbs.length > 0 && (
          <div className="text-xs text-muted-foreground">
            {breadcrumbs.length} breadcrumb
            {breadcrumbs.length !== 1 ? 's' : ''}
          </div>
        )}
      </div>
    </div>
  )
}
