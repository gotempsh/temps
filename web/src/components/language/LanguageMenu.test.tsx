// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react'
import { Suspense } from 'react'
import { LOCALES, LocaleProvider } from '@/i18n'
import { resetTextForTest } from '@/i18n/catalogs'
import { setActiveLocale } from '@/i18n/locale-context'
import { LOCALE_STORAGE_KEY } from '@/i18n/preference'
import { installBrowserWindow } from '@/test/dom'
import { registerEnglish } from '@/test/text'
import { LanguageButton } from './LanguageMenu'

installBrowserWindow()
afterEach(() => {
  cleanup()
  setActiveLocale(undefined)
  localStorage.removeItem(LOCALE_STORAGE_KEY)
  resetTextForTest()
  registerEnglish()
  document.documentElement.lang = 'en'
})

test('the languages are listed in their own names, and choosing one switches', async () => {
  setActiveLocale('en')
  render(
    <LocaleProvider>
      <Suspense>
        <LanguageButton />
      </Suspense>
    </LocaleProvider>
  )
  const button = screen.getByRole('button', { name: 'Language: English' })
  await act(async () => {
    fireEvent.pointerDown(button, { button: 0, ctrlKey: false })
  })
  const items = screen.getAllByRole('menuitem')
  expect(items).toHaveLength(LOCALES.length)
  expect(items[0].getAttribute('aria-current')).toBe('true')
  const russian = screen.getByText('Русский')
  expect(russian.getAttribute('lang')).toBe('ru')
  // The reader knows it is unfinished before choosing it.
  expect(russian.closest('[role=menuitem]')?.textContent).toContain('Preview')
  expect(items[0].textContent).not.toContain('Preview')

  await act(async () => void fireEvent.click(russian))
  expect(
    await screen.findByRole('button', { name: 'Язык: Русский' })
  ).toBeDefined()
  expect(localStorage.getItem(LOCALE_STORAGE_KEY)).toBe('ru')
})
