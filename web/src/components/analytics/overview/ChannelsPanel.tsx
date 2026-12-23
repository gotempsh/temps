// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import * as React from 'react'
import { BreakdownList, DrillBack } from './BreakdownList'
import { channelIcon } from './channel-identity'
import { ReferrerIcon } from './ReferrerIdentity'
import { rankBreakdown, useBreakdown, type OverviewRange } from './useBreakdown'

/**
 * Visitors per channel; a channel opens the referrers that brought its
 * visitors, inside the panel.
 */
export function ChannelsPanel(range: OverviewRange) {
  const [channel, setChannel] = React.useState<string | null>(null)
  const query = useBreakdown({
    ...range,
    groupBy: channel ? 'referrer_hostname' : 'channel',
    filters: channel ? { filter_channel: channel } : undefined,
  })
  const rows = React.useMemo(
    () =>
      rankBreakdown(query.data).map((item) => {
        const value = item.value || (channel ? 'Direct' : 'Unknown')
        const Icon = channel ? null : channelIcon(value)
        return {
          key: value,
          label: value,
          icon: channel ? (
            <ReferrerIcon domain={value} />
          ) : Icon ? (
            <Icon className="text-muted-foreground" />
          ) : null,
          count: item.count,
          percentage: item.percentage,
          onClick:
            !channel && value !== 'Unknown'
              ? () => setChannel(value)
              : undefined,
        }
      }),
    [query.data, channel]
  )
  return (
    <BreakdownList
      noun={channel ? `${channel} sources` : 'channels'}
      isLoading={query.isLoading}
      isError={query.isError}
      onRetry={() => void query.refetch()}
      rows={rows}
      before={
        channel ? (
          <DrillBack
            label="Back to all channels"
            onBack={() => setChannel(null)}
          >
            {channel} sources
          </DrillBack>
        ) : undefined
      }
    />
  )
}
