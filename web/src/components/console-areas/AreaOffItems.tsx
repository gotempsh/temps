// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { SlidersHorizontal } from 'lucide-react'
import type { ComponentType } from 'react'
import { Link, useNavigate } from 'react-router'
import {
  DropdownMenuItem,
  DropdownMenuLabel,
  DropdownMenuSeparator,
} from '@/components/ui/dropdown-menu'
import { CONSOLE_AREAS_URL } from '@/lib/console-areas/areas'
import { useNavLabel, useText } from '@/i18n'
import { switchAreaOn } from './area-actions'

/** A page of an area the menus leave out, as an entry that lists it again. */
export interface AreaOffEntry {
  /** The area the entry switches on. */
  areaId: string
  title: string
  /** One line on what the area is for. */
  detail?: string
  icon: ComponentType<{ className?: string }>
  /** The page it opens. */
  to: string
}

/**
 * The areas switched off, as the entries of an "Add" menu: choosing one
 * lists it again and opens it, so what the console leaves out is always one
 * click from where it would be.
 */
export function AreaOffItems({
  entries,
  onNavigate,
}: {
  entries: AreaOffEntry[]
  onNavigate?: () => void
}) {
  const t = useText('shell')
  const navLabel = useNavLabel()
  const navigate = useNavigate()
  return (
    <>
      <DropdownMenuLabel className="text-xs font-normal text-muted-foreground">
        {t('areas.switchedOff')}
      </DropdownMenuLabel>
      {entries.map((entry) => (
        <DropdownMenuItem
          key={`${entry.areaId}:${entry.to}`}
          data-area-off={entry.areaId}
          className="items-start gap-2.5"
          onSelect={() => {
            switchAreaOn(entry.areaId, entry.title)
            void navigate(entry.to)
            onNavigate?.()
          }}
        >
          <entry.icon className="mt-0.5 size-4 shrink-0 text-muted-foreground" />
          <span className="min-w-0">
            <span className="block font-medium">{navLabel(entry.title)}</span>
            {entry.detail && (
              <span className="block text-xs text-muted-foreground">
                {navLabel(entry.detail)}
              </span>
            )}
          </span>
        </DropdownMenuItem>
      ))}
      <DropdownMenuSeparator />
      <DropdownMenuItem asChild>
        <Link to={CONSOLE_AREAS_URL} onClick={onNavigate} className="gap-2.5">
          <SlidersHorizontal className="size-4 shrink-0 text-muted-foreground" />
          {t('areas.choose')}
        </Link>
      </DropdownMenuItem>
    </>
  )
}
