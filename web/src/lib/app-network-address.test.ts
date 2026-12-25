// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import {
  hostsFileLine,
  networkAddress,
  networkScope,
  wildcardDnsIp,
} from './app-network-address'

test('the address in the browser is the one offered: it works from here', () => {
  expect(
    networkAddress({
      previewDomain: 'localho.st',
      browserHost: '192.168.1.20',
      lanIp: '10.0.0.4',
    })
  ).toEqual({
    domain: '192-168-1-20.sslip.io',
    ip: '192.168.1.20',
    scope: 'network',
  })
})

test('a console opened by name falls back to the address the server reports', () => {
  expect(
    networkAddress({
      previewDomain: 'localho.st',
      browserHost: 'server.lan',
      lanIp: '10.0.0.4',
    })?.domain
  ).toBe('10-0-0-4.sslip.io')
})

test('nothing is offered when apps have a real domain or no address is known', () => {
  expect(
    networkAddress({
      previewDomain: 'apps.example.com',
      browserHost: '192.168.1.20',
    })
  ).toBeNull()
  expect(
    networkAddress({ previewDomain: undefined, browserHost: '192.168.1.20' })
  ).toBeNull()
  expect(
    networkAddress({ previewDomain: 'localho.st', browserHost: 'localhost' })
  ).toBeNull()
  expect(
    networkAddress({
      previewDomain: 'localho.st',
      browserHost: '127.0.0.1',
      lanIp: null,
    })
  ).toBeNull()
})

test('an address says who it opens for, and never names a computer to itself', () => {
  for (const ip of ['10.1.2.3', '172.16.0.1', '192.168.0.9', '100.64.0.7'])
    expect(networkScope(ip)).toBe('network')
  for (const ip of ['203.0.113.7', '172.32.0.1', '100.128.0.1'])
    expect(networkScope(ip)).toBe('internet')
  for (const ip of ['127.0.0.1', '0.0.0.0', '169.254.1.1', '224.0.0.1'])
    expect(networkScope(ip)).toBeNull()
  for (const ip of ['300.1.1.1', '1.2.3', 'example.com', '[::1]'])
    expect(networkScope(ip)).toBeNull()
})

test('the hosts-file line maps the app to the address its name carries', () => {
  const url = 'http://hello-production.192-168-1-20.sslip.io:8080/'
  expect(wildcardDnsIp(url)).toBe('192.168.1.20')
  expect(hostsFileLine(url, '192.168.1.20')).toBe(
    '192.168.1.20 hello-production.192-168-1-20.sslip.io'
  )
  expect(wildcardDnsIp('https://app.example.com')).toBeNull()
  expect(wildcardDnsIp('http://a.999-1-1-1.sslip.io')).toBeNull()
})

test('a name of any of the services is read as the service reads it', () => {
  for (const [host, ip] of [
    ['app.192-168-1-20.nip.io', '192.168.1.20'],
    ['app-10-9-8-7.traefik.me', '10.9.8.7'],
    ['app.10.9.8.7.sslip.io', '10.9.8.7'],
    // The leftmost numbers, though the name was written for others.
    ['apps-1.192.168.1.20.sslip.io', '1.192.168.1'],
    ['10-9-8-7.203.0.113.7.sslip.io', '10.9.8.7'],
    ['10.0-0.4.sslip.io', null],
    ['sslip.io', null],
    ['app.192-168-1-20.example.com', null],
  ] as const)
    expect(wildcardDnsIp(`http://${host}:8080`)).toBe(ip)
})
