// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Button } from '@temps-sdk/ds'
import { ConsoleStartChoice } from '@/components/console-areas/ConsoleStartChoice'
import type { ConsoleBase } from '@/lib/console-areas/areas'

/**
 * The last question of first run: how much the menus list. It is asked
 * once, after something is live, and is a starting point, not a mode:
 * Settings has one switch per area.
 */
export function ViewStep({
  value,
  onChange,
  onContinue,
}: {
  value: ConsoleBase
  onChange: (value: ConsoleBase) => void
  onContinue: () => void
}) {
  return (
    <div className="space-y-6">
      {/* The stepper already names the step; the heading asks its question. */}
      <h2 className="text-lg font-semibold">How much do you want to see?</h2>
      <ConsoleStartChoice value={value} onChange={onChange} />
      <p className="text-sm text-muted-foreground">
        You can change this later in Settings, under Console.
      </p>
      <Button onClick={onContinue}>Continue</Button>
    </div>
  )
}
