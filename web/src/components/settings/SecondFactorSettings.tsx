// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useQuery } from '@tanstack/react-query'
import { KeyRound } from 'lucide-react'
import { type Control, type UseFormSetValue, useWatch } from 'react-hook-form'
import { Link } from 'react-router'
import {
  getCurrentUserOptions,
  listUsersOptions,
} from '@/api/client/@tanstack/react-query.gen'
import { Label } from '@/components/ui/label'
import { SettingsSection } from '@/components/ui/settings-section'
import { Switch } from '@/components/ui/switch'
import {
  countWithoutSecondFactor,
  describeWithoutSecondFactor,
} from '@/lib/second-factor'
import type { SecuritySettingsFormData } from './SecuritySettings'

interface SecondFactorSettingsProps {
  control: Control<SecuritySettingsFormData>
  setValue: UseFormSetValue<SecuritySettingsFormData>
  /** A save is in flight: an edit made now would be lost by its reset. */
  saving: boolean
  /** The rule for sensitive actions turns on by itself once an administrator
   * has a second factor. Its switch is on, and switching it off keeps it off. */
  awaitsAdministrator: boolean
}

export function SecondFactorSettings({
  control,
  setValue,
  saving,
  awaitsAdministrator,
}: SecondFactorSettingsProps) {
  const everybody = useWatch({ control, name: 'require_mfa_for_all_users' })
  const administrators = useWatch({ control, name: 'require_mfa_for_admins' })
  const sensitiveActions = useWatch({
    control,
    name: 'require_mfa_for_sensitive_actions',
  })
  // Only informs the choice, so a failed read leaves the switches usable.
  const users = useQuery(
    listUsersOptions({ query: { include_deleted: false } })
  )
  const me = useQuery(getCurrentUserOptions({}))
  // The server refuses the rule from somebody who has none themselves.
  const ownMissing = me.data?.mfa_enabled === false && !everybody
  const without = users.data ? countWithoutSecondFactor(users.data) : null
  const everybodyMissing = without
    ? describeWithoutSecondFactor(without.everybody, 'person', 'people')
    : null
  const administratorsMissing = without
    ? describeWithoutSecondFactor(
        without.administrators,
        'administrator',
        'administrators'
      )
    : null

  return (
    <SettingsSection
      id="second-factor"
      title="Second factor"
      description="Who must confirm a sign-in with an authenticator app"
      icon={KeyRound}
    >
      <div className="space-y-4">
        <div className="flex items-center justify-between gap-4">
          <div className="min-w-0 space-y-0.5">
            <Label htmlFor="require-mfa-for-all-users">Everybody</Label>
            <p className="text-sm text-muted-foreground">
              People without one are signed out and set it up when they sign in
              again. API keys keep working.
            </p>
            {ownMissing ? (
              <p className="text-sm">
                <Link to="/account" className="underline">
                  Set up your own second factor
                </Link>{' '}
                to turn this on.
              </p>
            ) : null}
            {everybodyMissing ? (
              <p className="text-sm text-muted-foreground">
                <Link to="/settings/users" className="underline">
                  {everybodyMissing}
                </Link>
              </p>
            ) : null}
          </div>
          <Switch
            id="require-mfa-for-all-users"
            checked={everybody}
            disabled={saving || ownMissing}
            onCheckedChange={(checked) =>
              setValue('require_mfa_for_all_users', checked, {
                shouldDirty: true,
              })
            }
          />
        </div>
        <div className="flex items-center justify-between gap-4">
          <div className="min-w-0 space-y-0.5">
            <Label htmlFor="require-mfa-for-admins">
              Administrators, before they sign in
            </Label>
            <p className="text-sm text-muted-foreground">
              An administrator without one cannot sign in with a password at
              all.
            </p>
            {administratorsMissing ? (
              <p className="text-sm text-muted-foreground">
                <Link to="/settings/users" className="underline">
                  {administratorsMissing}
                </Link>
              </p>
            ) : null}
          </div>
          <Switch
            id="require-mfa-for-admins"
            checked={administrators}
            disabled={saving}
            onCheckedChange={(checked) =>
              setValue('require_mfa_for_admins', checked, {
                shouldDirty: true,
              })
            }
          />
        </div>
        <div className="flex items-center justify-between gap-4">
          <div className="min-w-0 space-y-0.5">
            <Label htmlFor="require-mfa-for-sensitive-actions">
              Again before sensitive actions
            </Label>
            <p className="text-sm text-muted-foreground">
              Creating keys, giving roles, deleting environments and more. API
              keys can no longer create keys or users.
            </p>
            {awaitsAdministrator && sensitiveActions ? (
              <p className="text-sm">
                Starts once an administrator has a second factor.{' '}
                {me.data?.mfa_enabled === false ? (
                  <Link to="/account" className="underline">
                    Set up yours
                  </Link>
                ) : null}
              </p>
            ) : null}
          </div>
          <Switch
            id="require-mfa-for-sensitive-actions"
            checked={sensitiveActions}
            disabled={saving}
            onCheckedChange={(checked) =>
              setValue('require_mfa_for_sensitive_actions', checked, {
                shouldDirty: true,
              })
            }
          />
        </div>
      </div>
    </SettingsSection>
  )
}
