// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Which areas of the console the menus list.
 *
 * A short core is always there: projects, their logs, the server, its
 * databases and domains, Git and the assistant. Every other area is optional: switched
 * off, it leaves the tabs, the sidebar and the Settings menu, and nothing
 * else changes. Its pages still open by URL, the command palette still
 * finds it, and the tab strips keep it under "More", so switching an area
 * off never makes it unfindable.
 *
 * "Simple" and "everything" are not modes: they are the two starting points
 * for the same switches, and what a browser stores is a starting point and
 * the areas that differ from it. An area added in a later release then
 * follows the starting point the reader chose.
 */

import { GROUP_NAV_SECTIONS } from '@/lib/console-scope'
import {
  resolveProjectLocation,
  type ProjectSectionId,
} from '@/lib/project-navigation'
import {
  SERVER_AREAS,
  SERVER_PAGE,
  SERVER_VIEWS,
  SETTINGS_AREA_GROUPS,
  resolveServerLocation,
  type ServerNavArea,
} from '@/lib/server-navigation'

/** Where the switches are. */
export const CONSOLE_AREAS_URL = '/settings/console'

/** The areas every console lists; they have no switch. */
export const CORE_AREA_IDS: readonly string[] = [
  'projects',
  'logs',
  'servers',
  'databases',
  'domains',
  'git',
  // "Ask" is the top bar's one button on every page; it has no switch.
  'assistant',
]

/** The core areas by the names the menus give them. */
export const CORE_AREA_TITLES: string[] = CORE_AREA_IDS.flatMap((id) => {
  // The nodes are listed as the Server row of the sidebar.
  if (id === 'servers') return [SERVER_PAGE.title]
  const area = SERVER_AREAS.find((candidate) => candidate.id === id)
  return area ? [area.title] : []
})

const isOptional = (area: ServerNavArea) => !CORE_AREA_IDS.includes(area.id)

export interface OptionalAreaGroup {
  label: string
  areas: ServerNavArea[]
}

/** The areas with a switch, grouped by where the console lists them. */
export const OPTIONAL_AREA_GROUPS: OptionalAreaGroup[] = [
  { label: 'Across projects', areas: SERVER_VIEWS.filter(isOptional) },
  ...SETTINGS_AREA_GROUPS.map((group) => ({
    label: group.label,
    areas: group.areas.filter(isOptional),
  })),
].filter((group) => group.areas.length > 0)

export const OPTIONAL_AREAS: ServerNavArea[] = OPTIONAL_AREA_GROUPS.flatMap(
  (group) => group.areas
)

const OPTIONAL_IDS = new Set(OPTIONAL_AREAS.map((area) => area.id))

/**
 * The views and tabs of a service that belong to an optional area, by the
 * service's own section: a console without Errors lists no Errors under a
 * service either.
 */
export const SERVICE_SECTION_AREA: Partial<Record<ProjectSectionId, string>> = {
  errors: 'errors',
  analytics: 'analytics',
  traces: 'traces',
  alerts: 'alerts',
}

export type ConsoleBase = 'simple' | 'everything'

/** A starting point, and the optional areas that differ from it. */
export interface ConsoleAreas {
  base: ConsoleBase
  except: readonly string[]
}

/** Only the core. */
export const SIMPLE: ConsoleAreas = { base: 'simple', except: [] }
/** Every area: what a console lists when nothing was chosen. */
export const EVERYTHING: ConsoleAreas = { base: 'everything', except: [] }

/** Whether the menus list the area `id`. Anything without a switch is on. */
export function isAreaOn(areas: ConsoleAreas, id: string): boolean {
  if (!OPTIONAL_IDS.has(id)) return true
  return (areas.base === 'everything') !== areas.except.includes(id)
}

/** `areas` with the area `id` switched on or off. */
export function withArea(
  areas: ConsoleAreas,
  id: string,
  on: boolean
): ConsoleAreas {
  if (!OPTIONAL_IDS.has(id) || isAreaOn(areas, id) === on) return areas
  const except = areas.except.includes(id)
    ? areas.except.filter((other) => other !== id)
    : [...areas.except, id]
  return { base: areas.base, except }
}

/** The optional areas the menus leave out, in the console's order. */
export function areasOff(areas: ConsoleAreas): ServerNavArea[] {
  return OPTIONAL_AREAS.filter((area) => !isAreaOn(areas, area.id))
}

/** Which starting point `areas` still equals, if any. */
export function presetOf(areas: ConsoleAreas): ConsoleBase | 'custom' {
  const off = areasOff(areas).length
  if (off === 0) return 'everything'
  if (off === OPTIONAL_AREAS.length) return 'simple'
  return 'custom'
}

const optionalArea = (id: string | undefined) =>
  id === undefined ? undefined : OPTIONAL_AREAS.find((area) => area.id === id)

/**
 * The optional area whose page `pathname` is, if it is one's: a server-wide
 * page of the area, a service's page of it (`/projects/web/errors`) or a
 * project's (`/p/shop/errors`).
 */
export function optionalAreaOfPath(
  pathname: string
): ServerNavArea | undefined {
  const service = /^\/projects\/[^/]+\/(.+)$/.exec(pathname)
  if (service)
    return optionalArea(
      SERVICE_SECTION_AREA[resolveProjectLocation(service[1]).section.id]
    )
  // A project's views go by the id of the area they are a part of.
  const group = /^\/p\/[^/]+\/([^/]+)/.exec(pathname)
  if (group)
    return optionalArea(
      GROUP_NAV_SECTIONS.find((section) => section.url === group[1])?.id
    )
  const { area } = resolveServerLocation(pathname)
  return optionalArea(area?.id)
}

/**
 * The switched-off area a palette result opens, if it opens one: the page
 * still opens, and the palette offers to list the area again.
 */
export function areaOffForUrl(
  areas: ConsoleAreas,
  url: string
): ServerNavArea | undefined {
  const area = optionalAreaOfPath(url.split(/[?#]/)[0])
  return area && !isAreaOn(areas, area.id) ? area : undefined
}

/** Whether `value` is a stored choice this build can read. */
export function parseConsoleAreas(value: unknown): ConsoleAreas | null {
  if (typeof value !== 'object' || value === null) return null
  const { base, except } = value as { base?: unknown; except?: unknown }
  if (base !== 'simple' && base !== 'everything') return null
  if (!Array.isArray(except)) return null
  // An id this build does not know (an area since removed) is dropped.
  const known = except.filter(
    (id): id is string => typeof id === 'string' && OPTIONAL_IDS.has(id)
  )
  return { base, except: [...new Set(known)] }
}
