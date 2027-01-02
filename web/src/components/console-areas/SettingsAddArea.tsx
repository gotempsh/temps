// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Plus } from 'lucide-react'
import { useLocation } from 'react-router'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import {
  SidebarGroup,
  SidebarMenu,
  SidebarMenuButton,
  SidebarMenuItem,
  useSidebar,
} from '@/components/ui/sidebar'
import { areasOff } from '@/lib/console-areas/areas'
import { useConsoleAreas } from '@/lib/console-areas/store'
import { SETTINGS_AREAS, areaOwnsPath } from '@/lib/server-navigation'
import { cn } from '@/lib/utils'
import { useText } from '@/i18n'
import { AreaOffItems } from './AreaOffItems'

/**
 * The last row of the Settings menu while one of its areas is switched off:
 * "Add" lists them, and choosing one lists it again and opens it. The menu
 * that left an area out is where it is put back, as on the tab strips.
 */
export function SettingsAddArea() {
  const t = useText('shell')
  const { pathname } = useLocation()
  const { isMinimal, isMobile, setOpenMobile } = useSidebar()
  const compact = isMinimal && !isMobile
  const off = areasOff(useConsoleAreas()).filter(
    (area) =>
      SETTINGS_AREAS.includes(area) &&
      // The one whose page is shown is still an entry of the menu.
      !areaOwnsPath(area, pathname)
  )
  if (off.length === 0) return null
  return (
    <SidebarGroup
      className={compact ? '' : 'group-data-[collapsible=icon]:hidden'}
    >
      <SidebarMenu>
        <SidebarMenuItem>
          <DropdownMenu>
            <DropdownMenuTrigger asChild>
              <SidebarMenuButton
                tooltip={compact ? t('add') : undefined}
                aria-label={t('areas.add')}
                className={cn(
                  'text-muted-foreground',
                  compact ? 'justify-center' : 'justify-start'
                )}
              >
                <Plus aria-hidden="true" />
                {!compact && <span>{t('add')}</span>}
              </SidebarMenuButton>
            </DropdownMenuTrigger>
            <DropdownMenuContent
              side={isMobile ? 'bottom' : 'right'}
              align="start"
              // Above the drawer that holds this menu on a phone, which
              // would otherwise cover what it opens.
              className="z-[10002] w-72"
            >
              <AreaOffItems
                // Choosing one closes a phone's drawer like any other row.
                onNavigate={() => setOpenMobile(false)}
                entries={off.map((area) => ({
                  areaId: area.id,
                  title: area.title,
                  detail: area.description,
                  icon: area.icon,
                  to: area.url,
                }))}
              />
            </DropdownMenuContent>
          </DropdownMenu>
        </SidebarMenuItem>
      </SidebarMenu>
    </SidebarGroup>
  )
}
