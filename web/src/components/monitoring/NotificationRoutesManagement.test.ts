// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { NotificationProviderResponse } from '@/api/client/types.gen'
import { describe, expect, it } from 'bun:test'
import {
  acceptRouteProjectEdits,
  applyDraftEdit,
  applyProviderToggles,
  applyRouteProjectEdits,
  applySourceToggles,
  recordProviderToggle,
  recordSourceChange,
  routeFilterLifted,
  routeProjectConflicts,
  routeProjectFilter,
  cronAlarmCoverageQuery,
  providerAddedMessage,
  noRouteProjectEdits,
  recordRouteProjectChange,
  routeProjectsEdited,
  configuredSlackChannel,
  metricRuleCoverageEnvironment,
  routeProjectsLabel,
  routeCreateBody,
  routeUpdateBody,
  routeSourcesLabel,
  severityRangeLabel,
  toggleRouteEnvironment,
  toggleRouteProject,
  toggleSource,
} from './notificationRouteUtils'

const provider = (
  providerType: string,
  config: unknown
): NotificationProviderResponse => ({
  id: 1,
  name: 'Destination',
  provider_type: providerType,
  config,
  enabled: true,
  use_for_account_email: false,
  created_at: '1970-01-01T00:00:00Z',
  updated_at: '1970-01-01T00:00:00Z',
})

describe('notification route presentation', () => {
  it('describes default, exact, bounded, and threshold severity ranges', () => {
    expect(severityRangeLabel('debug', 'emergency')).toBe('All severities')
    expect(severityRangeLabel('warning', 'warning')).toBe('Warning only')
    expect(severityRangeLabel('warning', 'error')).toBe('Warning through Error')
    expect(severityRangeLabel('critical', 'emergency')).toBe(
      'Critical and above'
    )
  })

  it('uses a configured Slack channel only for Slack providers', () => {
    expect(
      configuredSlackChannel(provider('slack', { channel: ' #ops ' }))
    ).toBe('#ops')
    expect(configuredSlackChannel(provider('email', { channel: '#ops' }))).toBe(
      undefined
    )
    expect(configuredSlackChannel(provider('slack', { channel: null }))).toBe(
      undefined
    )
  })

  it('describes a route project filter, including one whose projects are gone', () => {
    const name = (id: number) => `project-${id}`
    expect(routeProjectsLabel(false, [], name)).toBe('All projects')
    expect(routeProjectsLabel(true, [], name)).toBe('No projects left')
    expect(
      routeProjectsLabel(
        true,
        [{ project_id: 1 }, { project_id: 2, environment_id: 5 }],
        name
      )
    ).toBe('project-1, project-2')
    expect(
      routeProjectsLabel(
        true,
        [
          { project_id: 1 },
          { project_id: 2 },
          { project_id: 3 },
          { project_id: 4 },
        ],
        name
      )
    ).toBe('project-1, project-2 +2')
  })

  it('describes a route source filter', () => {
    expect(routeSourcesLabel([])).toBe('All notification types')
    expect(routeSourcesLabel(['uptime', 'cron_monitor'])).toBe(
      'Uptime, Cron monitors'
    )
  })

  it('toggles sources without duplicates', () => {
    expect(toggleSource(['uptime'], 'uptime', true)).toEqual(['uptime'])
    expect(toggleSource(['uptime'], 'platform', true)).toEqual([
      'uptime',
      'platform',
    ])
    expect(toggleSource(['uptime', 'platform'], 'uptime', false)).toEqual([
      'platform',
    ])
  })

  it('selects a whole project and narrows it to environments', () => {
    const selected = toggleRouteProject([], 1, true)
    expect(selected).toEqual([{ project_id: 1 }])
    const narrowed = toggleRouteEnvironment(selected, 1, 10, true)
    expect(narrowed).toEqual([{ project_id: 1, environment_id: 10 }])
    const two = toggleRouteEnvironment(narrowed, 1, 11, true)
    expect(two).toEqual([
      { project_id: 1, environment_id: 10 },
      { project_id: 1, environment_id: 11 },
    ])
    expect(toggleRouteEnvironment(narrowed, 1, 10, false)).toEqual([
      { project_id: 1 },
    ])
    expect(toggleRouteProject(two, 1, false)).toEqual([])
  })

  it('updates a route without its filters unless they changed', () => {
    const saved = {
      name: 'Shop alerts',
      enabled: true,
      min_severity: 'debug',
      max_severity: 'emergency',
      provider_ids: [1],
      project_filter: true,
      projects: [],
      sources: ['uptime'],
    }
    // A route whose projects were all deleted keeps its filter when only the name changes.
    expect(routeUpdateBody(saved, { ...saved, name: 'Renamed' })).toEqual({
      name: 'Renamed',
    })
    const narrowed = {
      ...saved,
      projects: [{ project_id: 2, environment_id: 20 }, { project_id: 1 }],
      sources: ['uptime', 'platform'],
      project_filter: true,
    }
    expect(
      routeUpdateBody(narrowed, {
        ...narrowed,
        projects: [{ project_id: 1 }, { project_id: 2, environment_id: 20 }],
        sources: ['platform', 'uptime'],
        enabled: false,
      })
    ).not.toHaveProperty('projects')
    expect(
      routeUpdateBody(narrowed, {
        ...narrowed,
        projects: [],
        project_filter: false,
        sources: [],
      })
    ).toMatchObject({ projects: [], sources: [] })
  })

  it('lifts the filter of a route whose projects were deleted when every project is chosen', () => {
    const deleted = {
      name: 'Shop alerts',
      provider_ids: [1],
      project_filter: true,
      projects: [],
      sources: [],
    }
    // Selecting a project and deselecting it again ends on the same empty list, but not the same filter.
    const reselected = { ...deleted, projects: [], project_filter: false }
    expect(routeUpdateBody(deleted, reselected)).toEqual({
      projects: [],
    })
    expect(routeUpdateBody(deleted, { ...deleted, name: 'Renamed' })).toEqual({
      name: 'Renamed',
    })
  })

  it('creates a route without the draft-only filter state', () => {
    expect(
      routeCreateBody({
        name: 'Shop alerts',
        project_filter: true,
        projects: [{ project_id: 1 }],
        sources: [],
      })
    ).toEqual({
      name: 'Shop alerts',
      projects: [{ project_id: 1 }],
      sources: [],
    })
  })
})

describe('editing a route while another operator changes it', () => {
  const unrestricted = {
    name: 'Ops',
    enabled: true,
    min_severity: 'warning',
    max_severity: 'emergency',
    provider_ids: [1],
    project_filter: false,
    projects: [] as { project_id: number; environment_id?: number | null }[],
    sources: [] as string[],
  }

  it('a rename saved after a refetch keeps the restriction another operator added', () => {
    const changes = applyDraftEdit(unrestricted, {}, (current) => ({
      ...current,
      name: 'Ops on call',
    }))
    expect(changes).toEqual({ name: 'Ops on call' })

    // The page refetches and now sees the route narrowed to project 7 and one source.
    const refetched = {
      ...unrestricted,
      project_filter: true,
      projects: [{ project_id: 7, environment_id: null }],
      sources: ['uptime'],
    }
    const body = routeUpdateBody(refetched, { ...refetched, ...changes })
    expect(body.name).toBe('Ops on call')
    expect('projects' in body).toBe(false)
    expect('sources' in body).toBe(false)
  })

  it('keeps every field the user did edit, across several edits', () => {
    let changes = applyDraftEdit(unrestricted, {}, (current) => ({
      ...current,
      sources: ['uptime'],
    }))
    changes = applyDraftEdit(unrestricted, changes, (current) => ({
      ...current,
      name: 'Uptime',
    }))
    expect(changes).toEqual({ sources: ['uptime'], name: 'Uptime' })
  })
})

describe('saving a route another operator changed meanwhile', () => {
  const saved = {
    name: 'Ops',
    enabled: true,
    min_severity: 'warning',
    max_severity: 'emergency',
    provider_ids: [1, 2],
    project_filter: false,
    projects: [] as { project_id: number; environment_id?: number | null }[],
    sources: [] as string[],
  }

  it('sends only what the user changed, never the enabled state or destinations as loaded', () => {
    // Loaded enabled with destinations 1 and 2; meanwhile it was disabled and 2 removed.
    const refetched = { ...saved, enabled: false, provider_ids: [1] }
    const changes = applyDraftEdit(refetched, {}, (current) => ({
      ...current,
      name: 'Ops on call',
    }))
    expect(routeUpdateBody(refetched, { ...refetched, ...changes })).toEqual({
      name: 'Ops on call',
    })
  })

  it('applies the user ticks over the saved destinations, not over the ones first loaded', () => {
    // The user ticked destination 3; another operator removed 2 meanwhile.
    const toggles = { 3: true }
    expect(applyProviderToggles(saved.provider_ids, toggles)).toEqual([1, 2, 3])
    expect(applyProviderToggles([1], toggles)).toEqual([1, 3])
    expect(applyProviderToggles([1, 3], { 1: false })).toEqual([3])
    const refetched = { ...saved, provider_ids: [1] }
    expect(
      routeUpdateBody(refetched, {
        ...refetched,
        provider_ids: applyProviderToggles(refetched.provider_ids, toggles),
      })
    ).toEqual({ provider_ids: [1, 3] })
  })

  it('forgets a destination unticked and ticked again', () => {
    // Saved with 1 and 2. Unticking 2 and ticking it back is no change, so a
    // rename saved after another operator removed 2 does not put it back.
    const chosen = [1, 2]
    const unticked = recordProviderToggle(chosen, {}, 2, false)
    expect(unticked).toEqual({ 2: false })
    const undone = recordProviderToggle(chosen, unticked, 2, true)
    expect(undone).toEqual({})
    const refetched = { ...saved, provider_ids: [1] }
    expect(
      routeUpdateBody(refetched, {
        ...refetched,
        name: 'renamed',
        provider_ids: applyProviderToggles(refetched.provider_ids, undone),
      })
    ).toEqual({ name: 'renamed' })
    // A destination the route does not have is still added, and forgotten
    // when unticked again.
    const added = recordProviderToggle(chosen, {}, 3, true)
    expect(added).toEqual({ 3: true })
    expect(recordProviderToggle(chosen, added, 3, false)).toEqual({})
  })

  it('treats the same destinations in another order as unchanged', () => {
    expect(routeUpdateBody(saved, { ...saved, provider_ids: [2, 1] })).toEqual(
      {}
    )
  })
})

describe('metric rule coverage environment', () => {
  it('a new rule and a reopened console rule carry no environment, as their alerts do', () => {
    expect(metricRuleCoverageEnvironment(null)).toBe('none')
    expect(metricRuleCoverageEnvironment({ environment_id: null })).toBe('none')
  })

  it("a rule a deployment's config declares carries that environment", () => {
    expect(metricRuleCoverageEnvironment({ environment_id: 31 })).toBe(31)
  })
})

describe('route project edits', () => {
  const p = (project_id: number, environment_id: number | null = null) => ({
    project_id,
    environment_id,
  })

  it('applies the user ticks over the saved projects, not over the ones first loaded', () => {
    // Saved [1, 2]; the user ticks 3; another operator removed 2 meanwhile.
    const saved = [p(1), p(2)]
    const edits = recordRouteProjectChange(
      saved,
      noRouteProjectEdits(),
      saved,
      [...saved, p(3)]
    )
    const refetched = [p(1)]
    const projects = applyRouteProjectEdits(refetched, edits)
    expect(projects).toEqual([p(1), p(3)])
    expect(
      routeUpdateBody(
        { project_filter: true, projects: refetched, sources: [] },
        { project_filter: true, projects, sources: [] }
      )
    ).toEqual({ projects: [p(1), p(3)] })
  })

  it('keeps an untick when the route is refetched', () => {
    const saved = [p(1), p(2, 20)]
    const edits = recordRouteProjectChange(
      saved,
      noRouteProjectEdits(),
      saved,
      [p(1)]
    )
    expect(applyRouteProjectEdits([p(1), p(2, 20), p(4)], edits)).toEqual([
      p(1),
      p(4),
    ])
  })

  it('forgets a tick undone, so the saved filter stands', () => {
    const saved = [p(1)]
    const ticked = recordRouteProjectChange(
      saved,
      noRouteProjectEdits(),
      saved,
      [p(1), p(2)]
    )
    const undone = recordRouteProjectChange(saved, ticked, [p(1), p(2)], [p(1)])
    expect(routeProjectsEdited(undone)).toBe(false)
    // A route whose projects were all deleted keeps its filter too.
    const none = recordRouteProjectChange([], noRouteProjectEdits(), [], [p(5)])
    expect(
      routeProjectsEdited(recordRouteProjectChange([], none, [p(5)], []))
    ).toBe(true)
  })

  it('treats All projects as dropping every saved row, later ones included', () => {
    const saved = [p(1)]
    const cleared = recordRouteProjectChange(
      saved,
      noRouteProjectEdits(),
      saved,
      []
    )
    expect(applyRouteProjectEdits([p(1), p(2)], cleared)).toEqual([])
    const narrowed = recordRouteProjectChange(saved, cleared, [], [p(3)])
    expect(applyRouteProjectEdits([p(1), p(2)], narrowed)).toEqual([p(3)])
  })

  it('never forwards a project both whole and by environment after a refetch', () => {
    // The user added environment 11 to project 5 (saved with environment 10);
    // another operator then made project 5 whole. The form shows the user's
    // choice for project 5 (environments 10 and 11) and asks before saving it.
    const saved = [p(5, 10)]
    const edits = recordRouteProjectChange(
      saved,
      noRouteProjectEdits(),
      saved,
      [p(5, 10), p(5, 11)]
    )
    expect(routeProjectConflicts(saved, edits)).toEqual([])
    expect(applyRouteProjectEdits([p(5)], edits)).toEqual([p(5, 10), p(5, 11)])
    expect(routeProjectConflicts([p(5)], edits)).toEqual([5])
    // A project the user did not touch keeps the server's whole-project row.
    expect(applyRouteProjectEdits([p(5), p(6)], edits)).toEqual([
      p(6),
      p(5, 10),
      p(5, 11),
    ])
    // The user made project 5 whole; another operator added environment 12.
    const whole = recordRouteProjectChange(
      saved,
      noRouteProjectEdits(),
      saved,
      [p(5)]
    )
    expect(applyRouteProjectEdits([p(5, 10), p(5, 12)], whole)).toEqual([p(5)])
    expect(routeProjectConflicts([p(5, 10), p(5, 12)], whole)).toEqual([5])
    // Changing the choice again does not confirm it.
    const again = recordRouteProjectChange(
      [p(5)],
      edits,
      [p(5, 10), p(5, 11)],
      [p(5, 10), p(5, 11), p(5, 12)]
    )
    expect(routeProjectConflicts([p(5)], again)).toEqual([5])
    // Confirmed, it is the same rows, chosen on the route as saved now.
    const accepted = acceptRouteProjectEdits([p(5)], edits)
    expect(routeProjectConflicts([p(5)], accepted)).toEqual([])
    expect(applyRouteProjectEdits([p(5)], accepted)).toEqual([
      p(5, 10),
      p(5, 11),
    ])
  })

  it('replays an environment change on the environments saved now', () => {
    // Saved with environments 1 and 2; the user adds 3 while another operator
    // removes 2. The untouched 2 is not put back.
    const saved = [p(1, 1), p(1, 2)]
    const edits = recordRouteProjectChange(
      saved,
      noRouteProjectEdits(),
      saved,
      [p(1, 1), p(1, 2), p(1, 3)]
    )
    expect(applyRouteProjectEdits([p(1, 1)], edits)).toEqual([p(1, 1), p(1, 3)])
    expect(routeProjectConflicts([p(1, 1)], edits)).toEqual([])
    // One another operator added shows through, and the user's removal holds.
    const removal = recordRouteProjectChange(
      saved,
      noRouteProjectEdits(),
      saved,
      [p(1, 2)]
    )
    expect(
      applyRouteProjectEdits([p(1, 1), p(1, 2), p(1, 4)], removal)
    ).toEqual([p(1, 2), p(1, 4)])
    // The user removed 1 and another operator removed 2: the project has no
    // environment left, and is not widened to the whole project.
    expect(applyRouteProjectEdits([p(1, 1)], removal)).toEqual([])
    // The project was removed by another operator: only what the user added
    // comes back.
    expect(applyRouteProjectEdits([], edits)).toEqual([p(1, 3)])
  })

  it('lifts a saved project filter only when the user chose All projects', () => {
    // Saved [1, 2]; the user unticks 1, meaning to keep 2; project 2 is
    // deleted meanwhile, which leaves the route's `updated_at` alone.
    const saved = [p(1), p(2)]
    const edits = recordRouteProjectChange(
      saved,
      noRouteProjectEdits(),
      saved,
      [p(2)]
    )
    const refetched = [p(1)]
    const projects = applyRouteProjectEdits(refetched, edits)
    expect(projects).toEqual([])
    expect(routeProjectFilter(true, edits, projects)).toBe(true)
    const savedRoute = {
      project_filter: true,
      projects: refetched,
      sources: [],
    }
    const draft = { project_filter: true, projects, sources: [] }
    // Held although the route itself was not saved by anyone.
    expect(routeFilterLifted(false, savedRoute, draft)).toBe(true)
    // Confirmed, it is the user's own "All projects".
    const accepted = acceptRouteProjectEdits(refetched, edits)
    expect(accepted).toEqual({ cleared: true, overrides: {} })
    expect(routeProjectFilter(true, accepted, [])).toBe(false)
    expect(
      routeFilterLifted(false, savedRoute, { ...draft, project_filter: false })
    ).toBe(false)
    // A route whose projects were all deleted is not held by itself.
    const emptied = { project_filter: true, projects: [], sources: [] }
    expect(routeFilterLifted(false, emptied, emptied)).toBe(false)
    // Without a saved filter, the rows alone decide.
    expect(routeProjectFilter(false, noRouteProjectEdits(), [])).toBe(false)
    expect(routeProjectFilter(false, edits, [p(3)])).toBe(true)
  })

  it('names the projects the user cannot see', () => {
    expect(
      routeProjectsLabel(true, [p(1)], (id) => `project ${id}`, true)
    ).toBe('project 1, and projects you cannot access')
    expect(routeProjectsLabel(true, [p(1)], (id) => `project ${id}`)).toBe(
      'project 1'
    )
  })
})

describe('providerAddedMessage', () => {
  it('claims a route for all notifications only when the server made one', () => {
    expect(providerAddedMessage('Slack', {})).toBe(
      'Slack provider added with a route for all notifications.'
    )
    expect(providerAddedMessage('Slack', { route_notice: null })).toBe(
      'Slack provider added with a route for all notifications.'
    )
  })

  it('says what the server reports about a narrower route, or none', () => {
    const message = providerAddedMessage('Slack', {
      route_notice: 'No route was created for this provider',
    })
    expect(message).toBe(
      'Slack provider added. No route was created for this provider.'
    )
    expect(message).not.toContain('all notifications')
  })
})

describe('alarm coverage queries', () => {
  it('asks about a cron alarm as it is sent: its project and source', () => {
    expect(cronAlarmCoverageQuery(4)).toEqual({
      severity: 'warning',
      project_id: 4,
      source: 'cron_monitor',
    })
  })

  it('asks about a cron alarm with the environment its monitor carries', () => {
    // A route narrowed to another environment does not deliver it, so the
    // question names the monitor's own, or says it carries none.
    expect(cronAlarmCoverageQuery(4, { environment_id: 9 })).toEqual({
      severity: 'warning',
      project_id: 4,
      environment_id: 9,
      source: 'cron_monitor',
    })
    expect(cronAlarmCoverageQuery(4, { environment_id: null })).toEqual({
      severity: 'warning',
      project_id: 4,
      without_environment: true,
      source: 'cron_monitor',
    })
  })

  it('asks about a cron alarm at the severity its monitor chose', () => {
    // Routes filter by severity: a critical monitor's alarm is not delivered
    // by a route for warnings.
    expect(
      cronAlarmCoverageQuery(4, {
        environment_id: 9,
        config: { severity: 'critical' },
      })
    ).toEqual({
      severity: 'critical',
      project_id: 4,
      environment_id: 9,
      source: 'cron_monitor',
    })
    expect(cronAlarmCoverageQuery(4, { config: {} }).severity).toBe('warning')
  })

  it('keeps the notification types as ticks on top of the saved ones', () => {
    const saved = ['uptime', 'platform']
    let toggles = recordSourceChange(saved, {}, saved, [
      ...saved,
      'cron_monitor',
    ])
    expect(toggles).toEqual({ cron_monitor: true })
    // Another operator removed Platform meanwhile: it is not put back.
    expect(applySourceToggles(['uptime'], toggles)).toEqual([
      'uptime',
      'cron_monitor',
    ])
    // Unticking it again leaves nothing to send.
    toggles = recordSourceChange(
      saved,
      toggles,
      applySourceToggles(saved, toggles),
      saved
    )
    expect(toggles).toEqual({})
    expect(recordSourceChange(saved, {}, saved, ['uptime'])).toEqual({
      platform: false,
    })
  })

  it('asks before a route changed by someone else is saved for every project or type', () => {
    const filtered = {
      project_filter: true,
      projects: [{ project_id: 1 }],
      sources: ['uptime'],
    }
    const everyProject = { ...filtered, project_filter: false, projects: [] }
    const everyType = { ...filtered, sources: [] }
    expect(routeFilterLifted(true, filtered, everyProject)).toBe(true)
    expect(routeFilterLifted(true, filtered, everyType)).toBe(true)
    expect(routeFilterLifted(true, filtered, filtered)).toBe(false)
    // Chosen on the route as this user saw it: their own decision.
    expect(routeFilterLifted(false, filtered, everyProject)).toBe(false)
    expect(routeFilterLifted(false, filtered, everyType)).toBe(false)
    // Nothing is lifted where the saved route has no filter.
    expect(routeFilterLifted(true, everyProject, everyProject)).toBe(false)
  })
})
