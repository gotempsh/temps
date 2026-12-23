// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { buildDomainUpdateBody } from './domainUpdateBody'

describe('buildDomainUpdateBody', () => {
  test('an emptied redirect and service are cleared explicitly', () => {
    expect(
      buildDomainUpdateBody({
        domain: 'app.example.com',
        environment: '4',
        redirectTo: '',
        statusCode: 301,
        serviceName: '',
      })
    ).toEqual({
      domain: 'app.example.com',
      environment_id: 4,
      redirect_to: '',
      service_name: '',
    })
  })

  test('a redirect is sent with its status code', () => {
    expect(
      buildDomainUpdateBody({
        domain: 'old.example.com',
        environment: '4',
        redirectTo: 'https://new.example.com',
        statusCode: 308,
        serviceName: 'web',
      })
    ).toEqual({
      domain: 'old.example.com',
      environment_id: 4,
      redirect_to: 'https://new.example.com',
      status_code: 308,
      service_name: 'web',
    })
  })

  test('the branch, which the form does not show, is never sent', () => {
    const body = buildDomainUpdateBody({
      domain: 'app.example.com',
      environment: '4',
    })
    expect('branch' in body).toBe(false)
    expect(body.redirect_to).toBe('')
  })
})
