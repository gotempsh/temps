// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * How an environment's containers receive credential-like variables
 * (ADR-137): in the container environment, or only as files.
 */
import { FileKey, Variable } from 'lucide-react'

import type {
  CredentialDeliveryStatus,
  EnvironmentCredentialDelivery,
} from '@/api/client'
import type { Choice } from '@/components/ui/choice-list'

export const credentialDeliveryKey = (
  projectId: number,
  environmentId: number
) => ['credential-delivery', projectId, environmentId] as const

/** The two modes, each with what it does to a credential. */
export function deliveryChoices(
  secretsDir: string
): Choice<EnvironmentCredentialDelivery>[] {
  return [
    {
      value: 'env',
      label: 'Environment variables',
      description:
        'Every variable, credentials included, is set in the container environment.',
      icon: Variable,
    },
    {
      value: 'file',
      label: 'Files only',
      description: `Variables that hold a credential are files under ${secretsDir} and leave the environment. The app reads the path from NAME_FILE.`,
      icon: FileKey,
    },
  ]
}

/** What one credential looks like under `file`, for the card. */
export function fileExample(secretsDir: string): string[] {
  return [
    `DATABASE_URL_FILE=${secretsDir}/DATABASE_URL`,
    `cat ${secretsDir}/DATABASE_URL`,
  ]
}

/**
 * Whether the choice can be changed. An environment that cannot use files
 * keeps the list locked on `env`; one already on `file` can always go back.
 */
export function canChangeDelivery(status: CredentialDeliveryStatus): boolean {
  return status.file_supported || status.mode === 'file'
}

/** The toast a saved mode answers with. */
export function savedToast(mode: EnvironmentCredentialDelivery): {
  title: string
  description: string
} {
  return mode === 'file'
    ? {
        title: 'Credentials are delivered as files',
        description:
          'Applies to the next deployment. Running containers keep their environment until then.',
      }
    : {
        title: 'Credentials are delivered as environment variables',
        description: 'Applies to the next deployment.',
      }
}
