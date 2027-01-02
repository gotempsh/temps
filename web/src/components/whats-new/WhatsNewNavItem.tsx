// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Megaphone } from 'lucide-react'
import { Link, useLocation } from 'react-router'
import {
  SidebarMenuButton,
  SidebarMenuItem,
  useSidebar,
} from '@/components/ui/sidebar'
import { useText } from '@/i18n'
import {
  WHATS_NEW_URL,
  hasUnseenNotes,
  latestNotedVersion,
  useSeenVersion,
} from '@/lib/whats-new/seen'

/**
 * The way to the release notes, in the sidebar footer on every page.
 *
 * It carries a dot after an upgrade, until the notes are opened, which is
 * how an upgrade announces itself: the instance was updated, often by
 * someone else or by a schedule, and nothing else on screen says so. A new
 * installation shows none: the release it starts on is not news.
 *
 * `latest` defaults to what the build bundled; a test passes its own.
 */
export function WhatsNewNavItem({
  latest = latestNotedVersion,
}: {
  latest?: string
}) {
  const t = useText('shell')
  const { isMinimal, isMobile } = useSidebar()
  const { pathname } = useLocation()
  const seen = useSeenVersion()
  const compact = isMinimal && !isMobile
  const unread = hasUnseenNotes(latest, seen)
  const label = t('whatsNew.title')
  const name = unread ? t('whatsNew.unread') : label

  return (
    <SidebarMenuItem>
      <SidebarMenuButton
        asChild
        tooltip={label}
        isActive={pathname === WHATS_NEW_URL}
        className={compact ? 'justify-center' : 'justify-start'}
      >
        <Link to={WHATS_NEW_URL} aria-label={name} className="relative">
          <Megaphone aria-hidden="true" />
          {!compact && <span>{label}</span>}
          {unread && (
            <span
              aria-hidden="true"
              data-unread
              className={
                compact
                  ? 'absolute right-1 top-1 size-2 rounded-full bg-primary'
                  : 'ml-auto size-2 shrink-0 rounded-full bg-primary'
              }
            />
          )}
        </Link>
      </SidebarMenuButton>
    </SidebarMenuItem>
  )
}
