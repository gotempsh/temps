// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

type ProjectCardMediaKind = 'template' | 'favicon' | 'screenshot'

interface ProjectCardMediaSource {
  kind: ProjectCardMediaKind
  src: string
}

/**
 * Where a site's icon is, tried in order until one loads. The console cannot
 * read a deployment's HTML (it is another origin), so it cannot follow the
 * `<link rel="icon">` a browser tab does. Plenty of sites declare their icon
 * there and never serve `/favicon.ico` (Next.js turns `app/icon.png` into
 * `<link rel="icon" href="/icon.png?..">`), so after the classic path come the
 * paths frameworks publish the declared icon at: `app/icon.*` in Next.js,
 * `favicon.svg` in Vite and Astro starters, and the touch icon most sites
 * ship. Kept short: each miss is one request to the user's app.
 */
export const DEPLOYMENT_ICON_PATHS = [
  '/favicon.ico',
  '/icon.svg',
  '/icon.png',
  '/favicon.svg',
  '/apple-touch-icon.png',
] as const

function deploymentFaviconUrls(deploymentUrl: string): string[] {
  try {
    const origin = new URL(deploymentUrl)
    return DEPLOYMENT_ICON_PATHS.map((path) => new URL(path, origin).toString())
  } catch {
    return []
  }
}

function screenshotUrl(location: string): string {
  return `/api/files${location.startsWith('/') ? location : `/${location}`}`
}

export function projectCardMediaSources(
  deploymentUrl?: string | null,
  screenshotLocation?: string | null,
  templateImageUrl?: string | null
): ProjectCardMediaSource[] {
  const sources: ProjectCardMediaSource[] = []
  const favicons = deploymentUrl ? deploymentFaviconUrls(deploymentUrl) : []

  if (templateImageUrl) {
    sources.push({ kind: 'template', src: templateImageUrl })
  }
  for (const src of favicons) sources.push({ kind: 'favicon', src })
  if (screenshotLocation) {
    sources.push({ kind: 'screenshot', src: screenshotUrl(screenshotLocation) })
  }

  return sources
}
