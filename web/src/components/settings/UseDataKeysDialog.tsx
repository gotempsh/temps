// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type {
  StartDataKeysRequest,
  StoredSecretsCheckResponse,
} from '@/api/client/types.gen'
import { Button } from '@/components/ui/button'
import { Checkbox } from '@/components/ui/checkbox'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { Label } from '@/components/ui/label'
import { useId, useState } from 'react'
import { StoredSecretsFindings } from './StoredSecretsFindings'
import {
  backupNeeds,
  type Confirmation,
  neededConfirmations,
} from './stored-secrets'

const LABELS: Record<Confirmation, string> = {
  backup_taken: 'I have a backup of the database and the encryption key',
  accept_unreadable: 'Leave the secrets that cannot be read as they are',
  accept_unregistered: 'Leave the secrets in unknown columns as they are',
  accept_other_connections: 'None of the other connections is an older Temps',
}

/**
 * Says what the backup takes, and asks for everything `check` found by name. There
 * is no way back afterwards, so nothing is confirmed beforehand. Give it a new `key` for
 * each check: what was ticked belongs to what was shown.
 */
export function UseDataKeysDialog({
  open,
  onOpenChange,
  check,
  onConfirm,
}: {
  open: boolean
  onOpenChange: (open: boolean) => void
  check: StoredSecretsCheckResponse | undefined
  onConfirm: (request: StartDataKeysRequest) => void
}) {
  const id = useId()
  const [confirmed, setConfirmed] = useState<ReadonlySet<Confirmation>>(
    new Set()
  )
  const needed = check ? neededConfirmations(check) : []
  const complete =
    check !== undefined &&
    (check.backup.fits || !check.backup.automatic) &&
    needed.every((item) => confirmed.has(item))

  const toggle = (item: Confirmation, on: boolean) => {
    const next = new Set(confirmed)
    if (on) next.add(item)
    else next.delete(item)
    setConfirmed(next)
  }

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="max-h-[90vh] overflow-y-auto">
        <DialogHeader>
          <DialogTitle>Use data keys?</DialogTitle>
          <DialogDescription>
            This cannot be undone. Older Temps releases cannot read the stored
            secrets any more, and only a backup from before opens with them.
          </DialogDescription>
        </DialogHeader>
        {check && (
          <div className="min-w-0 space-y-4">
            <p className="text-sm [overflow-wrap:anywhere]">
              {backupNeeds(check.backup)}
            </p>
            <StoredSecretsFindings
              unreadable={check.unreadable}
              undecided={check.undecided}
              unregistered={check.unregistered}
              connections={check.other_connections}
            />
            {needed.map((item) => (
              <div key={item} className="flex items-start gap-2">
                <Checkbox
                  id={`${id}-${item}`}
                  checked={confirmed.has(item)}
                  onCheckedChange={(on) => toggle(item, on === true)}
                />
                <Label htmlFor={`${id}-${item}`} className="leading-snug">
                  {LABELS[item]}
                </Label>
              </div>
            ))}
          </div>
        )}
        <DialogFooter className="gap-2">
          <Button
            type="button"
            variant="outline"
            onClick={() => onOpenChange(false)}
          >
            Cancel
          </Button>
          <Button
            type="button"
            disabled={!complete}
            onClick={() =>
              onConfirm(Object.fromEntries(needed.map((item) => [item, true])))
            }
          >
            Use data keys
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
