// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { MfaSetupResponse } from '@/api/client'
import { CopyButton } from '@/components/ui/copy-button'
import { ScrollRegion } from '@/components/ui/scroll-region'
import { useText } from '@/i18n'

/**
 * The QR code, manual key and recovery codes of a new authenticator, shown
 * once while the user enrols.
 */
export function MfaSetupMaterial({ setup }: { setup: MfaSetupResponse }) {
  const t = useText('auth')
  return (
    <div className="space-y-5">
      <div className="flex justify-center">
        <img
          src={setup.qr_code}
          alt={t('mfa.qr')}
          className="size-48 rounded-md border bg-white p-2"
        />
      </div>
      <div className="space-y-2 text-sm">
        <div className="flex items-center justify-between gap-2">
          <span className="font-medium">{t('mfa.manualKey')}</span>
          <CopyButton value={setup.secret_key} />
        </div>
        <ScrollRegion
          className="rounded-md bg-muted p-3"
          regionLabel={t('mfa.manualKeyRegion')}
        >
          <code className="block w-max font-mono">{setup.secret_key}</code>
        </ScrollRegion>
      </div>
      {setup.recovery_codes.length > 0 ? (
        <div className="space-y-2 text-sm">
          <div className="font-medium">{t('mfa.recoveryCodes')}</div>
          <p className="text-muted-foreground">{t('mfa.recoveryHint')}</p>
          <div className="grid grid-cols-2 gap-2 rounded-md bg-muted p-3 font-mono">
            {setup.recovery_codes.map((code) => (
              <code key={code}>{code}</code>
            ))}
          </div>
        </div>
      ) : null}
    </div>
  )
}
