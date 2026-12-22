// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * The React SDK setups the analytics wizard hands out for an app Temps
 * deploys. Temps' proxy answers the tracker's `/api/_temps/*` itself, from
 * the visitor's own connection, so none of them puts a server-side proxy
 * (an API route or a rewrite) in front of it: Temps trusts forwarded
 * client addresses only from its own proxy or configured ranges, so it
 * would see the app server's address for every visitor, and a cookieless
 * project, which tells visitors apart by address and browser, would merge
 * them. An app hosted elsewhere sends from the browser with an ingest key
 * ("Not hosted on Temps").
 */
export type SdkFrameworkSetup = {
  id: SdkFrameworkId
  name: string
  category: string
  description: string
  /** The package the setup imports; every wizard step 1 installs it. */
  packageName: string
  setupCode: string
  envExample?: string
}

export type SdkFrameworkId =
  'nextjs-app' | 'nextjs-pages' | 'vite' | 'react' | 'remix'

export function sdkFrameworkSetups(projectSlug: string): SdkFrameworkSetup[] {
  return [
    {
      id: 'nextjs-app',
      name: 'Next.js',
      category: 'Next.js',
      description: 'App Router (13+)',
      packageName: '@temps-sdk/react-analytics',
      setupCode: `// app/layout.tsx
import { TempsAnalyticsProvider } from '@temps-sdk/react-analytics';
import type { Metadata } from "next";

export const metadata: Metadata = {
  title: "Your app",
  description: "Your app description",
};

export default function RootLayout({
  children,
}: Readonly<{
  children: React.ReactNode;
}>) {
  return (
    <html lang="en">
      <body>
        <TempsAnalyticsProvider basePath="/api/_temps">
          {children}
        </TempsAnalyticsProvider>
      </body>
    </html>
  );
}`,
      envExample: `# .env.local
TEMPS_API_KEY=your_api_key_here # Get this from your Temps dashboard
NEXT_PUBLIC_PROJECT_SLUG=${projectSlug}
NEXT_PUBLIC_TEMPS_API_URL=https://your-temps-instance.com`,
    },
    {
      id: 'nextjs-pages',
      name: 'Next.js',
      category: 'Next.js',
      description: 'Pages Router',
      packageName: '@temps-sdk/react-analytics',
      setupCode: `// pages/_app.tsx
import { TempsAnalyticsProvider } from '@temps-sdk/react-analytics';
import type { AppProps } from 'next/app';

function MyApp({ Component, pageProps }: AppProps) {
  return (
    <TempsAnalyticsProvider basePath="/api/_temps">
      <Component {...pageProps} />
    </TempsAnalyticsProvider>
  );
}

export default MyApp;`,
    },
    {
      id: 'vite',
      name: 'Vite',
      category: 'React',
      description: 'React + Vite',
      packageName: '@temps-sdk/react-analytics',
      setupCode: `// src/main.tsx
import React from 'react'
import ReactDOM from 'react-dom/client'
import { TempsAnalyticsProvider } from '@temps-sdk/react-analytics'
import App from './App'

ReactDOM.createRoot(document.getElementById('root')!).render(
  <React.StrictMode>
    <TempsAnalyticsProvider>
      <App />
    </TempsAnalyticsProvider>
  </React.StrictMode>,
)`,
    },
    {
      id: 'react',
      name: 'React',
      category: 'React',
      description: 'Create React App',
      packageName: '@temps-sdk/react-analytics',
      setupCode: `// src/index.tsx
import React from 'react';
import ReactDOM from 'react-dom/client';
import { TempsAnalyticsProvider } from '@temps-sdk/react-analytics';
import App from './App';

const root = ReactDOM.createRoot(
  document.getElementById('root') as HTMLElement
);

root.render(
  <React.StrictMode>
    <TempsAnalyticsProvider>
      <App />
    </TempsAnalyticsProvider>
  </React.StrictMode>
);`,
    },
    {
      id: 'remix',
      name: 'Remix',
      category: 'React',
      description: 'Remix Framework',
      packageName: '@temps-sdk/react-analytics',
      setupCode: `// app/root.tsx
import { TempsAnalyticsProvider } from '@temps-sdk/react-analytics';
import {
  Links,
  Meta,
  Outlet,
  Scripts,
  ScrollRestoration,
} from "@remix-run/react";

export default function App() {
  return (
    <html lang="en">
      <head>
        <meta charSet="utf-8" />
        <meta name="viewport" content="width=device-width, initial-scale=1" />
        <Meta />
        <Links />
      </head>
      <body>
        <TempsAnalyticsProvider basePath="/api/_temps">
          <Outlet />
          <ScrollRestoration />
          <Scripts />
        </TempsAnalyticsProvider>
      </body>
    </html>
  );
}`,
    },
  ]
}
