// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { SERVER_AREAS } from '@/lib/server-navigation'
import {
  CORE_AREA_IDS,
  CORE_AREA_TITLES,
  EVERYTHING,
  OPTIONAL_AREAS,
  SERVICE_SECTION_AREA,
  SIMPLE,
  areaOffForUrl,
  areasOff,
  isAreaOn,
  optionalAreaOfPath,
  parseConsoleAreas,
  presetOf,
  withArea,
} from './areas'

const ids = (areas: { id: string }[]) => areas.map((area) => area.id)

describe('the catalog', () => {
  test('every area of the console is either core or has a switch, never both', () => {
    const optional = ids(OPTIONAL_AREAS)
    expect([...CORE_AREA_IDS, ...optional].sort()).toEqual(
      ids(SERVER_AREAS).sort()
    )
    expect(optional.filter((id) => CORE_AREA_IDS.includes(id))).toEqual([])
    expect(new Set(optional).size).toBe(optional.length)
  })

  test('the core is the short console: projects, logs, the server, databases, domains, Git and the assistant', () => {
    expect(CORE_AREA_TITLES).toEqual([
      'Projects',
      'Logs',
      'Server',
      'Databases',
      'Domains',
      'Git',
      'Assistant',
    ])
  })

  test("a service's sections follow areas that have a switch", () => {
    for (const area of Object.values(SERVICE_SECTION_AREA))
      expect(ids(OPTIONAL_AREAS)).toContain(area)
  })
})

describe('isAreaOn', () => {
  test('everything lists every area; simple lists only the core', () => {
    for (const area of SERVER_AREAS) {
      expect(isAreaOn(EVERYTHING, area.id)).toBe(true)
      expect(isAreaOn(SIMPLE, area.id)).toBe(CORE_AREA_IDS.includes(area.id))
    }
  })

  test('the exceptions are the areas that differ from the starting point', () => {
    expect(isAreaOn({ base: 'simple', except: ['errors'] }, 'errors')).toBe(
      true
    )
    expect(isAreaOn({ base: 'simple', except: ['errors'] }, 'traces')).toBe(
      false
    )
    expect(isAreaOn({ base: 'everything', except: ['email'] }, 'email')).toBe(
      false
    )
  })

  test('a core area cannot be switched off, and an unknown id is not hidden', () => {
    expect(isAreaOn({ base: 'everything', except: ['logs'] }, 'logs')).toBe(
      true
    )
    expect(isAreaOn(SIMPLE, 'settings')).toBe(true)
  })
})

describe('withArea', () => {
  test('switches one area and leaves the others where they were', () => {
    const next = withArea(SIMPLE, 'errors', true)
    expect(next).toEqual({ base: 'simple', except: ['errors'] })
    expect(ids(areasOff(next))).not.toContain('errors')
    expect(areasOff(next)).toHaveLength(OPTIONAL_AREAS.length - 1)
    expect(withArea(next, 'errors', false)).toEqual(SIMPLE)
  })

  test('returns the same choice when nothing changes, or for a core area', () => {
    expect(withArea(EVERYTHING, 'errors', true)).toBe(EVERYTHING)
    expect(withArea(EVERYTHING, 'logs', false)).toBe(EVERYTHING)
  })
})

describe('presetOf', () => {
  test('names the starting point a choice still equals', () => {
    expect(presetOf(SIMPLE)).toBe('simple')
    expect(presetOf(EVERYTHING)).toBe('everything')
    expect(presetOf(withArea(SIMPLE, 'email', true))).toBe('custom')
  })

  test('goes by what is listed, not by how the choice was reached', () => {
    const allOn = OPTIONAL_AREAS.reduce(
      (areas, area) => withArea(areas, area.id, true),
      SIMPLE
    )
    expect(presetOf(allOn)).toBe('everything')
  })
})

describe('areaOffForUrl', () => {
  test('names the switched-off area a URL opens, on any of its pages', () => {
    expect(areaOffForUrl(SIMPLE, '/errors')?.id).toBe('errors')
    expect(areaOffForUrl(SIMPLE, '/monitoring/rules')?.id).toBe('alerts')
    expect(areaOffForUrl(SIMPLE, '/ai-gateway/usage?range=7d')?.id).toBe(
      'providers'
    )
  })

  test('is nothing for a core page, an area that is on, or a page of no area', () => {
    expect(areaOffForUrl(SIMPLE, '/logs')).toBeUndefined()
    expect(areaOffForUrl(SIMPLE, '/storage')).toBeUndefined()
    // "Ask" is on every page: the assistant has no switch.
    expect(areaOffForUrl(SIMPLE, '/chat')).toBeUndefined()
    expect(areaOffForUrl(EVERYTHING, '/errors')).toBeUndefined()
    expect(areaOffForUrl(SIMPLE, '/settings/users')).toBeUndefined()
    // A service's own everyday pages belong to Projects, which is core.
    expect(areaOffForUrl(SIMPLE, '/projects/web/deployments')).toBeUndefined()
    expect(areaOffForUrl(SIMPLE, '/projects/web/logs')).toBeUndefined()
    expect(optionalAreaOfPath('/projects/web')).toBeUndefined()
    expect(optionalAreaOfPath('/projects/new')).toBeUndefined()
    expect(optionalAreaOfPath('/p/shop')).toBeUndefined()
    expect(optionalAreaOfPath('/p/shop/databases')).toBeUndefined()
  })
})

describe('parseConsoleAreas', () => {
  test('reads a stored choice, dropping ids this build does not know', () => {
    expect(
      parseConsoleAreas({
        base: 'simple',
        except: ['errors', 'errors', 'retired-area', 'logs', 7],
      })
    ).toEqual({ base: 'simple', except: ['errors'] })
  })

  test('refuses anything else, so a damaged value reads as never chosen', () => {
    for (const value of [
      null,
      'simple',
      {},
      { base: 'compact', except: [] },
      { base: 'simple' },
      { base: 'simple', except: 'errors' },
    ])
      expect(parseConsoleAreas(value)).toBeNull()
  })
})

describe('a page of an area inside a service or a project', () => {
  test("a service's page goes by the area its section belongs to", () => {
    expect(areaOffForUrl(SIMPLE, '/projects/web/errors')?.id).toBe('errors')
    expect(areaOffForUrl(SIMPLE, '/projects/web/analytics')?.id).toBe(
      'analytics'
    )
    expect(areaOffForUrl(SIMPLE, '/projects/web/traces?range=1d')?.id).toBe(
      'traces'
    )
    // The rules that alert on errors are Alerts', not Errors'.
    expect(optionalAreaOfPath('/projects/web/errors/alert-rules')?.id).toBe(
      'alerts'
    )
  })

  test("a project's view goes by the area of the same name", () => {
    expect(areaOffForUrl(SIMPLE, '/p/shop/errors')?.id).toBe('errors')
    expect(areaOffForUrl(SIMPLE, '/p/shop/traces')?.id).toBe('traces')
  })

  test('nothing is named once the area is on', () => {
    const on = withArea(SIMPLE, 'errors', true)
    expect(areaOffForUrl(on, '/projects/web/errors')).toBeUndefined()
    expect(areaOffForUrl(on, '/p/shop/errors')).toBeUndefined()
    expect(areaOffForUrl(on, '/projects/web/analytics')?.id).toBe('analytics')
  })
})
