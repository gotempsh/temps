// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { LayoutGrid, Rows3 } from 'lucide-react'
import { ChoiceList } from '@/components/welcome/ChoiceList'
import {
  CORE_AREA_TITLES,
  OPTIONAL_AREAS,
  type ConsoleBase,
} from '@/lib/console-areas/areas'

/**
 * The two starting points for what the menus list, as one question. Neither
 * is selected once the reader has switched single areas on or off.
 */
export function ConsoleStartChoice({
  value,
  onChange,
}: {
  value: ConsoleBase | null
  onChange: (value: ConsoleBase) => void
}) {
  return (
    <ChoiceList<ConsoleBase>
      label="What the menus list"
      columns={2}
      value={value}
      onChange={onChange}
      choices={[
        {
          id: 'simple',
          label: 'Start simple',
          icon: <Rows3 className="size-4 text-muted-foreground" />,
          detail: `${CORE_AREA_TITLES.join(', ')}.`,
          note: 'Add an area when you need it.',
        },
        {
          id: 'everything',
          label: 'Show everything',
          icon: <LayoutGrid className="size-4 text-muted-foreground" />,
          detail: `Those, and ${OPTIONAL_AREAS.length} more: ${OPTIONAL_AREAS.slice(
            0,
            4
          )
            .map((area) => area.title)
            .join(', ')} and others.`,
          note: 'Every area is in the menus from the start.',
        },
      ]}
    />
  )
}
