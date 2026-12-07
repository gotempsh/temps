// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'

import { getClusterHealthQueryKey } from '@/api/client/@tanstack/react-query.gen'

import { serviceRefreshQueryKeys } from './service-refresh-keys'

// CodeRabbit on #2306: Refresh re-checks the cluster health verdict too, so
// a recovered cluster stops reading "No writable primary" at once.
test('the service page refresh includes the cluster health query', () => {
  const keys = serviceRefreshQueryKeys(42, '42', ['backups', 42])
  expect(keys).toContainEqual(getClusterHealthQueryKey({ path: { id: 42 } }))
  expect(keys).toContainEqual(['pg-upgrades', '42'])
  expect(keys).toContainEqual(['backups', 42])
  expect(keys).toContainEqual(['service-health', 42])
})
