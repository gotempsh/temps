// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type {
  OtherConnectionResponse,
  UnreadableValuesResponse,
} from '@/api/client/types.gen'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import { AlertTriangle } from 'lucide-react'
import type { ReactNode } from 'react'
import { connectionLabel, unreadableRows, valuesLabel } from './stored-secrets'

/** What to do about values in one column that cannot be read. */
export interface GiveUp {
  values: UnreadableValuesResponse
  action: 'accept' | 'delete'
}

/**
 * Stored secrets that need someone, by table, column and row. With `onGiveUp`,
 * the ones that cannot be read can be left as they are or deleted.
 */
export function StoredSecretsFindings({
  unreadable = [],
  undecided = [],
  oldFormat = [],
  unregistered = [],
  connections = [],
  onGiveUp,
}: {
  unreadable?: UnreadableValuesResponse[]
  undecided?: UnreadableValuesResponse[]
  oldFormat?: UnreadableValuesResponse[]
  unregistered?: string[]
  connections?: OtherConnectionResponse[]
  onGiveUp?: (choice: GiveUp) => void
}) {
  return (
    <>
      <Finding
        title={`${unreadableRows(unreadable)} cannot be read`}
        text="No key of this server opens them where they are stored, or an older Temps encrypted them twice. Enter the ones you need again."
        lines={unreadable.map(valuesLabel)}
      >
        {onGiveUp &&
          unreadable.map((values) => (
            <GiveUpActions
              key={`${values.table}.${values.column}`}
              values={values}
              onGiveUp={onGiveUp}
            />
          ))}
      </Finding>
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

function GiveUpActions({
  values,
  onGiveUp,
}: {
  values: UnreadableValuesResponse
  onGiveUp: (choice: GiveUp) => void
}) {
  const name = `${values.table}.${values.column}`
  return (
    <div className="mt-2 flex flex-wrap items-center gap-2">
      <span className="font-mono text-xs [overflow-wrap:anywhere]">{name}</span>
      <Button
        type="button"
        size="sm"
        variant="outline"
        title={`Leave the ones in ${name} as they are`}
        onClick={() => onGiveUp({ values, action: 'accept' })}
      >
        Leave as is
      </Button>
      {values.deletable && (
        <Button
          type="button"
          size="sm"
          variant="outline"
          title={`Delete the ones in ${name} ${values.deletable}`}
          onClick={() => onGiveUp({ values, action: 'delete' })}
        >
          Delete unused
        </Button>
      )}
    </div>
  )
}

export function Finding({
  title,
  text,
  lines,
  children,
}: {
  title: string
  text: string
  lines: string[]
  children?: ReactNode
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
        {children}
      </AlertDescription>
    </Alert>
  )
}
