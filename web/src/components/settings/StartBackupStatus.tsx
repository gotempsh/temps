// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { StartBackupResponse } from '@/api/client/types.gen'
import { formatBytesDecimal } from '@/lib/server-monitoring'
import { Finding } from './StoredSecretsFindings'
import { backupKeptUntil } from './stored-secrets'

/** The backup Temps makes before data keys: where it is, and how long. */
export function StartBackupStatus({
  backup,
}: {
  backup: StartBackupResponse | null | undefined
}) {
  if (!backup) return null
  if (backup.state === 'failed') {
    return (
      <Finding
        title="Data keys did not start"
        text="Nothing was changed."
        lines={[backup.problem ?? 'The backup could not be made']}
      />
    )
  }
  const size = backup.size_bytes
    ? ` (${formatBytesDecimal(backup.size_bytes)})`
    : ''
  return (
    <dl className="text-sm">
      <dt className="text-muted-foreground">Backup from before data keys</dt>
      <dd className="space-y-1">
        <p className="font-mono [overflow-wrap:anywhere]">
          {backup.path}
          {size}
        </p>
        <p className="text-muted-foreground">{backupKeptUntil(backup)}</p>
      </dd>
    </dl>
  )
}
