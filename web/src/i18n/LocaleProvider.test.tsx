// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, beforeEach, expect, test } from 'bun:test'
import { act, cleanup, render, screen } from '@testing-library/react'
import {
  Component,
  Profiler,
  startTransition,
  Suspense,
  useEffect,
  useState,
  type ReactNode,
} from 'react'
import { ENGLISH, registerEnglish } from '@/test/text'
import { installBrowserWindow } from '@/test/dom'
import { loadText, resetTextForTest, type Area } from './catalogs'
import { LocaleProvider } from './LocaleProvider'
import { setActiveLocale } from './locale-context'
import { useLocale, useText } from './hooks'
import { LOCALE_STORAGE_KEY } from './preference'
import type { Locale } from './locales'
import type { Catalog } from './translator'

installBrowserWindow()

/** Each download waits for the test to answer it. */
interface Download {
  locale: Locale
  area: Area
  answer: () => void
  fail: () => void
}
let downloads: Download[] = []

function catalog(locale: Locale, area: Area): Catalog {
  return Object.fromEntries(
    Object.entries(ENGLISH[area]).map(([key, text]) => [
      key,
      locale === 'en' ? text : `${locale}:${text}`,
    ])
  )
}

beforeEach(() => {
  downloads = []
  localStorage.removeItem(LOCALE_STORAGE_KEY)
  setActiveLocale('en')
  resetTextForTest(
    (locale, area) =>
      new Promise((resolve, reject) =>
        downloads.push({
          locale,
          area,
          answer: () => resolve(catalog(locale, area)),
          fail: () => reject(new Error('offline')),
        })
      )
  )
})
afterEach(() => {
  cleanup()
  setActiveLocale(undefined)
  localStorage.removeItem(LOCALE_STORAGE_KEY)
  resetTextForTest()
  registerEnglish()
  document.documentElement.lang = 'en'
})

const pending = (locale: Locale, area: Area) => {
  const found = downloads.filter((d) => d.locale === locale && d.area === area)
  if (found.length !== 1)
    throw new Error(`${locale}/${area} was asked for ${found.length} times`)
  return found[0]
}
const answer = (locale: Locale, area: Area) =>
  act(async () => pending(locale, area).answer())

function Language({ children }: { children?: ReactNode }) {
  return (
    <LocaleProvider>
      <Suspense fallback={<p>waiting</p>}>{children}</Suspense>
    </LocaleProvider>
  )
}

/** Rendered to the end: a page that has to wait shows its placeholder. */
const show = (page: ReactNode) => act(async () => void render(page))

let switchTo: (locale: Locale) => Promise<void>
function Switch() {
  const { setLocale } = useLocale()
  useEffect(() => {
    switchTo = setLocale
  }, [setLocale])
  return null
}

function SignIn() {
  const t = useText('auth')
  const [email, setEmail] = useState('')
  return (
    <label>
      {t('email.label')}
      <input value={email} onChange={(e) => setEmail(e.target.value)} />
    </label>
  )
}

test('a page waits for its texts once, behind its own placeholder', async () => {
  await show(
    <Language>
      <SignIn />
      <SignIn />
    </Language>
  )
  expect(screen.getByText('waiting')).toBeDefined()
  await answer('en', 'auth')
  expect(screen.getAllByText('Email')).toHaveLength(2)
  expect(downloads).toHaveLength(1)
})

test('switching keeps the page and what was typed until the new texts are here', async () => {
  await show(
    <Language>
      <Switch />
      <SignIn />
    </Language>
  )
  await answer('en', 'auth')
  const input = screen.getByLabelText<HTMLInputElement>('Email')
  await act(async () => {
    Object.getOwnPropertyDescriptor(
      HTMLInputElement.prototype,
      'value'
    )?.set?.call(input, 'someone@example.com')
    input.dispatchEvent(new Event('input', { bubbles: true }))
  })

  let switched = switchTo('es')
  await act(async () => undefined)
  // Still English, neither blank nor half changed.
  expect(screen.getByLabelText('Email')).toBe(input)
  expect(localStorage.getItem(LOCALE_STORAGE_KEY)).toBeNull()

  await act(async () => {
    pending('es', 'auth').answer()
    await switched
  })
  expect(screen.getByLabelText<HTMLInputElement>('es:Email')).toBe(input)
  expect(input.value).toBe('someone@example.com')
  expect(document.documentElement.lang).toBe('es')
  expect(localStorage.getItem(LOCALE_STORAGE_KEY)).toBe('es')

  // Back to a language already here: nothing is downloaded again.
  const before = downloads.length
  await act(async () => {
    switched = switchTo('en')
    await switched
  })
  expect(screen.getByLabelText('Email')).toBe(input)
  expect(downloads).toHaveLength(before)
})

test('the last language chosen wins, whichever arrives first', async () => {
  await show(
    <Language>
      <Switch />
      <SignIn />
    </Language>
  )
  await answer('en', 'auth')
  await act(async () => {
    const french = switchTo('fr')
    const german = switchTo('de')
    pending('de', 'auth').answer()
    await german
    pending('fr', 'auth').answer()
    await french
  })
  expect(screen.getByText('de:Email')).toBeDefined()
  expect(localStorage.getItem(LOCALE_STORAGE_KEY)).toBe('de')
})

test('a language that cannot be downloaded changes nothing and can be tried again', async () => {
  await show(
    <Language>
      <Switch />
      <SignIn />
    </Language>
  )
  await answer('en', 'auth')
  let error: unknown
  await act(async () => {
    const switched = switchTo('ja').catch((reason) => (error = reason))
    pending('ja', 'auth').fail()
    await switched
  })
  expect((error as Error).message).toBe('offline')
  expect(screen.getByText('Email')).toBeDefined()
  expect(localStorage.getItem(LOCALE_STORAGE_KEY)).toBeNull()

  downloads = []
  await act(async () => {
    const switched = switchTo('ja')
    pending('ja', 'auth').answer()
    await switched
  })
  expect(screen.getByText('ja:Email')).toBeDefined()
})

test('a page whose texts fail to download is shown in English', async () => {
  setActiveLocale('ru')
  await show(
    <Language>
      <SignIn />
    </Language>
  )
  await act(async () => pending('ru', 'auth').fail())
  await answer('en', 'auth')
  expect(screen.getByText('Email')).toBeDefined()
  // Not asked for again with every render.
  expect(downloads).toHaveLength(2)
})

test('loading the texts of one page renders no other', async () => {
  const renders = { menu: 0, page: 0 }
  const count = (id: string) => {
    renders[id as keyof typeof renders] += 1
  }
  function Menu() {
    return <p>{useText('nav')('projects')}</p>
  }
  let open: () => void = () => undefined
  function Page() {
    const [shown, setShown] = useState(false)
    useEffect(() => {
      open = () => setShown(true)
    }, [])
    return shown ? <SignIn /> : null
  }
  await show(
    <LocaleProvider>
      <Suspense fallback={null}>
        <Profiler id="menu" onRender={count}>
          <Menu />
        </Profiler>
      </Suspense>
      <Suspense fallback={null}>
        <Switch />
        <Profiler id="page" onRender={count}>
          <Page />
        </Profiler>
      </Suspense>
    </LocaleProvider>
  )
  await answer('en', 'nav')
  const menu = renders.menu
  await act(async () => open())
  await answer('en', 'auth')
  expect(screen.getByText('Email')).toBeDefined()
  expect(renders.menu).toBe(menu)

  // A switch renders each once: the texts of both arrive together.
  const before = { ...renders }
  await act(async () => {
    const switched = switchTo('tr')
    pending('tr', 'auth').answer()
    pending('tr', 'nav').answer()
    await switched
  })
  expect(screen.getByText('tr:Projects')).toBeDefined()
  expect(renders).toEqual({ menu: before.menu + 1, page: before.page + 1 })
})

test('a language chosen in another tab is followed here', async () => {
  await show(
    <Language>
      <SignIn />
    </Language>
  )
  await answer('en', 'auth')
  await act(async () => {
    localStorage.setItem(LOCALE_STORAGE_KEY, 'fr')
    window.dispatchEvent(
      new StorageEvent('storage', { key: LOCALE_STORAGE_KEY })
    )
    pending('fr', 'auth').answer()
  })
  expect(screen.getByText('fr:Email')).toBeDefined()
})

test('the files on disk are the ones a browser downloads', async () => {
  resetTextForTest()
  const t = await loadText('zh-CN', 'auth').promise
  expect(t('password.label')).toBe('密码')
})

test('texts that cannot be downloaded at all show the error, asked for once', async () => {
  class Boundary extends Component<{ children: ReactNode }> {
    state = { message: '' }
    static getDerivedStateFromError = (error: Error) => ({
      message: error.message,
    })
    render = () => this.state.message || this.props.children
  }
  const log = console.error
  console.error = () => undefined
  try {
    await show(
      <Boundary>
        <Language>
          <SignIn />
        </Language>
      </Boundary>
    )
    await act(async () => pending('en', 'auth').fail())
    expect(screen.getByText('offline')).toBeDefined()
    expect(downloads).toHaveLength(1)
  } finally {
    console.error = log
  }
})

test('texts already here hold back no update, in a test or outside one', () => {
  registerEnglish()
  const warnings: unknown[] = []
  const log = console.error
  console.error = (...args) => warnings.push(args[0])
  function Steps() {
    const t = useText('auth')
    const [step, setStep] = useState(0)
    useEffect(() => {
      if (step < 2) startTransition(() => setStep(step + 1))
    }, [step])
    return <p>{`${t('email.label')} ${step}`}</p>
  }
  try {
    render(<Steps />)
    expect(screen.getByText('Email 2')).toBeDefined()
    expect(warnings).toEqual([])
  } finally {
    console.error = log
  }
})
