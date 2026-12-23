// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { filterParams, parseFilters } from '@temps-sdk/ds'
import { visitorFilters, visitorQuery } from './visitor-filters'

const query = (search: string) =>
  visitorQuery(parseFilters(visitorFilters, new URLSearchParams(search)))

test('with no filters the list asks for visitors with activity, crawlers included', () => {
  expect(query('')).toEqual({
    environment_id: undefined,
    include_crawlers: undefined,
    has_activity_only: true,
    filter_country: undefined,
    filter_region: undefined,
    filter_city: undefined,
    filter_channel: undefined,
    filter_referrer: undefined,
    filter_user_id: undefined,
  })
})

test('URL names map to the API names', () => {
  expect(
    query(
      'visitor_type=humans&activity=all&environment=3&filter_country=Exampleland&filter_region=North&filter_city=Example%20City&filter_channel=Organic&filter_referrer=example.org&filter_user_id=user-1'
    )
  ).toEqual({
    environment_id: 3,
    include_crawlers: false,
    has_activity_only: false,
    filter_country: 'Exampleland',
    filter_region: 'North',
    filter_city: 'Example City',
    filter_channel: 'Organic',
    filter_referrer: 'example.org',
    filter_user_id: 'user-1',
  })
})

test('values the old URL never meant as filters are ignored', () => {
  const sent = query('visitor_type=all&activity=yes&environment=abc')
  expect(sent.include_crawlers).toBeUndefined()
  expect(sent.has_activity_only).toBe(true)
  expect(sent.environment_id).toBeUndefined()
})

test('the schema owns the parameters the old list read, and nothing else', () => {
  expect([...filterParams(visitorFilters)].sort()).toEqual(
    [
      'activity',
      'environment',
      'filter_channel',
      'filter_city',
      'filter_country',
      'filter_referrer',
      'filter_region',
      'filter_user_id',
      'visitor_type',
    ].sort()
  )
})

test('a user id is sent exactly as typed, spaces included', () => {
  const values = parseFilters(
    visitorFilters,
    new URLSearchParams({ filter_user_id: ' user-1 ' })
  )
  expect(visitorQuery(values).filter_user_id).toBe(' user-1 ')
})
