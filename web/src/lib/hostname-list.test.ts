// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { parseHostnames, validateHostnames } from './hostname-list'

test('accepts exact hostnames, one per line or comma separated', () => {
  for (const value of [
    '',
    'workers.apps.example.com',
    'Workers.Apps.Example.com.\ninternal_api.example.com',
    'a.example.com, b.example.com',
  ]) {
    expect(validateHostnames(value)).toBe(true)
  }
  expect(parseHostnames(' a.example.com,\n b.example.com \n')).toEqual([
    'a.example.com',
    'b.example.com',
  ])
})

test('refuses what is not an exact hostname, naming it', () => {
  for (const value of [
    'https://a.example.com',
    'a.example.com:8443',
    'a.example.com/path',
    '*.example.com',
    'a..example.com',
    '-a.example.com',
    'a b.example.com',
  ]) {
    expect(validateHostnames(`ok.example.com\n${value}`)).toContain(value)
  }
})

test('refuses more hostnames than the server accepts', () => {
  const hosts = (count: number) =>
    Array.from({ length: count }, (_, index) => `h${index}.example.com`).join(
      '\n'
    )
  expect(validateHostnames(hosts(100))).toBe(true)
  expect(validateHostnames(hosts(101))).toBe(
    '101 hostnames are listed; at most 100 are allowed'
  )
  // A repeated name counts once, as the server stores it.
  expect(validateHostnames(`${hosts(100)}\nH0.Example.com.`)).toBe(true)
})
