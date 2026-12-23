// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * What an import says about starting the application before it runs: either
 * that it starts with the copied variables, or that it will not start.
 */

import { info, warning } from '../../ui/output.js'
import type { ImportPlan } from '../../api/types.gen.js'

/** Help text of the flag, shared by every command that executes an import. */
export const NO_START_HELP = 'Import without starting the application: no application container runs and automatic deploys are off'

/**
 * Servers that understand `start: false` put the notice on every plan. One
 * that does not would ignore the field and start the application anyway, so
 * without proof that it is understood the import must not run.
 */
export function requireNoStartSupport(start: boolean, plan: Pick<ImportPlan, 'start_notice'> | null | undefined): void {
  if (start || plan?.start_notice) return
  throw new Error(
    'Nothing was imported: could not confirm that this server supports --no-start, and one that does not would start the application. Update the server, or run the import without --no-start.',
  )
}

/** Used when the plan does not carry the notice (an older server). */
const GENERIC_NOTICE =
  'Executing this import starts the application in temps with the copied variables. A bot, queue consumer or scheduler inside it then runs in both places until you stop the old copy.'

export function startMessage(start: boolean, plan: Pick<ImportPlan, 'start_notice'> | null | undefined): string {
  if (!start) {
    return 'The application will be imported without starting it: no application container runs, and automatic deploys are off, so a Git push does not start it either.'
  }
  return plan?.start_notice || GENERIC_NOTICE
}

export function announceStart(start: boolean, plan: Pick<ImportPlan, 'start_notice'> | null | undefined): void {
  const message = startMessage(start, plan)
  if (start) {
    warning(message)
    info('To import it without starting it, use --no-start.')
  } else {
    info(message)
  }
}
