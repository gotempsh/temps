// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { defineFilters, type FilterValues } from '@temps-sdk/ds'
import { Activity, User } from 'lucide-react'
import type { GetVisitorsData } from '@/api/client/types.gen'

/**
 * Every filter `GET /analytics/visitors` takes. URL parameters are unchanged
 * from the old panel, so the links from the analytics charts, segments, the
 * identity panel and the click-to-filter cells keep working. Every `filter_*`
 * is equality on one value.
 */
export const visitorFilters = defineFilters({
  groups: ['Location', 'Acquisition', 'Environment', 'Identity'],
  fields: [
    { id: 'filter_country', label: 'Country', group: 'Location', kind: 'enum' },
    {
      id: 'filter_region',
      label: 'Region',
      group: 'Location',
      kind: 'enum',
      // Facets are capped at 50 values, so one outside them can be typed.
      allowCustom: true,
      keywords: ['state', 'province'],
    },
    {
      id: 'filter_city',
      label: 'City',
      group: 'Location',
      kind: 'enum',
      allowCustom: true,
    },
    {
      id: 'filter_channel',
      label: 'Channel',
      group: 'Acquisition',
      kind: 'enum',
      keywords: ['source', 'utm'],
    },
    {
      id: 'filter_referrer',
      label: 'Referrer',
      group: 'Acquisition',
      kind: 'enum',
      allowCustom: true,
      keywords: ['source'],
    },
    {
      id: 'environment',
      label: 'Environment',
      group: 'Environment',
      kind: 'enum',
      integer: true,
    },
    {
      id: 'filter_user_id',
      label: 'User ID',
      group: 'Identity',
      kind: 'text',
      mono: true,
      operators: { is: 'filter_user_id' },
    },
    {
      id: 'visitor_type',
      label: 'Humans only',
      group: 'Identity',
      kind: 'flag',
      onValue: 'humans',
      keywords: ['crawler', 'bot'],
    },
    {
      id: 'activity',
      label: 'Include inactive',
      group: 'Identity',
      kind: 'flag',
      onValue: 'all',
      activeLabel: 'Inactive visitors included',
    },
  ],
  presets: [
    {
      id: 'humans',
      label: 'Humans only',
      icon: User,
      title: 'Hide crawlers and other automated visitors',
      field: 'visitor_type',
      value: true,
    },
    {
      id: 'inactive',
      label: 'Include inactive',
      icon: Activity,
      title: 'Also list visitor records with no recorded events or sessions',
      field: 'activity',
      value: true,
    },
  ],
})

export type VisitorFilterValues = FilterValues<typeof visitorFilters.fields>

type VisitorQuery = Omit<
  GetVisitorsData['query'],
  'start_date' | 'end_date' | 'project_id' | 'limit' | 'offset'
>

/**
 * The request for the parsed filters. The URL names differ from the API's
 * here: `environment` is `environment_id`, `visitor_type=humans` is
 * `include_crawlers=false`, and `activity=all` is `has_activity_only=false`.
 * With no activity choice the list keeps its default, visitors with activity.
 */
export function visitorQuery(values: VisitorFilterValues): VisitorQuery {
  return {
    environment_id:
      values.environment !== undefined ? Number(values.environment) : undefined,
    include_crawlers: values.visitor_type ? false : undefined,
    has_activity_only: !values.activity,
    filter_country: values.filter_country,
    filter_region: values.filter_region,
    filter_city: values.filter_city,
    filter_channel: values.filter_channel,
    filter_referrer: values.filter_referrer,
    // Sent as typed: identities are matched exactly, spaces included.
    filter_user_id: values.filter_user_id?.value,
  }
}
