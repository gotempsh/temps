// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { defineFilters } from './schema'

/** One field of every kind, shared by the filter-bar tests and the sandbox demo. */
export const exampleFilters = defineFilters({
  groups: ['Request', 'Performance', 'Client', 'Location'],
  fields: [
    {
      id: 'method',
      label: 'Method',
      group: 'Request',
      kind: 'enum',
      options: [{ value: 'GET' }, { value: 'POST' }, { value: 'DELETE' }],
    },
    {
      id: 'path',
      label: 'Path',
      group: 'Request',
      kind: 'text',
      mono: true,
      operators: { contains: 'path', is: 'path_exact' },
    },
    {
      id: 'status_code',
      label: 'Status code',
      group: 'Request',
      kind: 'number',
      min: 100,
      max: 599,
      options: [
        { value: '200', label: 'OK', group: 'Success (2xx)' },
        {
          value: '500',
          label: 'Internal server error',
          group: 'Server error (5xx)',
        },
      ],
    },
    {
      id: 'response_time',
      label: 'Response time',
      group: 'Performance',
      kind: 'number-range',
      minParam: 'response_time_min',
      maxParam: 'response_time_max',
      units: [
        { label: 'ms', factor: 1 },
        { label: 's', factor: 1000 },
      ],
    },
    {
      id: 'is_bot',
      label: 'Bots',
      group: 'Client',
      kind: 'boolean',
      trueLabel: 'Bots only',
      falseLabel: 'No bots',
    },
    {
      id: 'exclude_synthetic',
      label: 'Exclude monitor',
      group: 'Client',
      kind: 'flag',
      activeLabel: 'Monitor excluded',
    },
    {
      id: 'activity',
      label: 'Include inactive',
      group: 'Client',
      kind: 'flag',
      onValue: 'all',
    },
    {
      id: 'country',
      param: 'filter_country',
      label: 'Country',
      group: 'Location',
      kind: 'enum',
      multiple: true,
      allowCustom: true,
    },
    {
      id: 'service',
      param: 'project_id',
      label: 'Service',
      group: 'Location',
      kind: 'enum',
      integer: true,
      resets: ['environment'],
    },
    {
      id: 'environment',
      param: 'environment_id',
      label: 'Environment',
      group: 'Location',
      kind: 'enum',
      integer: true,
    },
  ],
  presets: [
    { id: 'bots', label: 'Bots', field: 'is_bot', value: true },
    { id: 'post', label: 'Writes', field: 'method', value: 'POST' },
  ],
  search: { field: 'path', operator: 'contains', placeholder: 'Search path…' },
})
