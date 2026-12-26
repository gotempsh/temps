// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type {
  OtherConnectionResponse,
  UnreadableValuesResponse,
} from '@/api/client/types.gen'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { AlertTriangle } from 'lucide-react'
import { connectionLabel, unreadableRows, valuesLabel } from './stored-secrets'

/** Stored secrets that need someone, by table, column and row. */
export function StoredSecretsFindings({
  unreadable = [],
  undecided = [],
  oldFormat = [],
  unregistered = [],
  connections = [],
}: {
  unreadable?: UnreadableValuesResponse[]
  undecided?: UnreadableValuesResponse[]
  oldFormat?: UnreadableValuesResponse[]
  unregistered?: string[]
  connections?: OtherConnectionResponse[]
}) {
  return (
    <>
      <Finding
        title={`${unreadableRows(unreadable)} cannot be read`}
        text="No key of this server opens them where they are stored, or an older Temps encrypted them twice. They are left as they are. Enter them again."
        lines={unreadable.map(valuesLabel)}
      />
      <Finding
        title={`${unreadableRows(undecided)} may be unencrypted`}
        text="They do not open, but an early release stored such values unencrypted."
        lines={undecided.map(valuesLabel)}
      />
      <Finding
        title={`${unreadableRows(oldFormat)} still encrypted with the server’s key`}
        text="They are encrypted again in the background."
        lines={oldFormat.map(valuesLabel)}
      />
      <Finding
        title="Secrets in columns Temps does not know"
        text="They are left as they are. Update the program these columns belong to."
        lines={unregistered}
      />
      <Finding
        title="Other database connections are open"
        text="An older Temps, or a separate `temps proxy`, could not read the secrets any more. Update or stop it first."
        lines={connections.map(connectionLabel)}
      />
    </>
  )
}

export function Finding({
  title,
  text,
  lines,
}: {
  title: string
  text: string
  lines: string[]
}) {
  if (lines.length === 0) return null
  return (
    <Alert>
      <AlertTriangle className="h-4 w-4" />
      <AlertTitle>{title}</AlertTitle>
      <AlertDescription>
        <p>{text}</p>
        <ul className="mt-2 font-mono text-xs">
          {lines.map((line) => (
            <li key={line} className="[overflow-wrap:anywhere]">
              {line}
            </li>
          ))}
        </ul>
      </AlertDescription>
    </Alert>
  )
}
