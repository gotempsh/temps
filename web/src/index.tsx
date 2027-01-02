// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import ReactDOM from 'react-dom/client'
import { lazy, Suspense } from 'react'
import { ThemeProvider } from '@/components/providers/ThemeProvider'
import { InitialLoadScreen } from '@/components/layout/InitialLoadScreen'
import { preloadText } from '@/i18n/locale-context'
import './globals.css'

// Beside the code below, not after it: the first page needs both. Whether it
// is the sign-in page is known only once the server answers; asking for its
// texts then would put the loading screen back up.
preloadText('shell', 'nav', 'auth')

// The entry point mounts the root; it is not a reusable component module.
// eslint-disable-next-line react-refresh/only-export-components
const Screen = lazy(() =>
  import('./App').then((m) => ({ default: m.TempsConsole }))
)

const rootEl = document.getElementById('root')
if (rootEl) {
  const root = ReactDOM.createRoot(rootEl)
  root.render(
    <Suspense
      fallback={
        <ThemeProvider defaultTheme="system" enableSystem attribute="class">
          <InitialLoadScreen />
        </ThemeProvider>
      }
    >
      <Screen />
    </Suspense>
  )
}
