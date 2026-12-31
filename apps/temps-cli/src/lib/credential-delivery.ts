// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

// How an environment's containers receive credential-like variables: in the
// container environment, or only as files under the secrets directory.
import type { CredentialDeliveryStatus, EnvironmentCredentialDelivery } from '../api/types.gen.js'
import { colors, header, icons, keyValue, newline, warning } from '../ui/output.js'

export const DELIVERY_MODES: readonly EnvironmentCredentialDelivery[] = ['env', 'file']

/** `--mode`, or an error naming the accepted values. */
export function parseDeliveryMode(value: string | undefined): EnvironmentCredentialDelivery | undefined {
  if (value === undefined) return undefined
  const mode = DELIVERY_MODES.find((candidate) => candidate === value.trim().toLowerCase())
  if (!mode) {
    throw new Error(`Unknown --mode '${value}'. Expected one of: ${DELIVERY_MODES.join(', ')}`)
  }
  return mode
}

/** What a mode does to a credential, in one line. */
export function describeDeliveryMode(mode: EnvironmentCredentialDelivery, secretsDir: string): string {
  return mode === 'file'
    ? `files only: credentials are files under ${secretsDir}; the environment carries NAME_FILE with the path`
    : 'environment variables: every variable, credentials included, is in the container environment'
}

export function printDeliveryStatus(title: string, status: CredentialDeliveryStatus): void {
  newline()
  header(`${icons.info} ${title}`)
  keyValue('Mode', status.mode === 'file' ? colors.success('file') : 'env')
  keyValue('Delivers', describeDeliveryMode(status.mode, status.secrets_dir))
  keyValue('Files available', status.file_supported ? 'yes' : 'no')
  if (!status.file_supported && status.unsupported_reason) {
    warning(status.unsupported_reason)
  }
  newline()
}
