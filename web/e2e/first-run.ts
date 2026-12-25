// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import http from 'node:http'
import type { Page } from '@playwright/test'

/** The proxy origin deployed apps are reached through. */
const PROXY_URL = process.env.FIRST_RUN_PROXY_URL ?? 'http://127.0.0.1:8760'

/** GET through the proxy with the app's Host header (fetch cannot set Host). */
export function getViaProxy(
  appUrl: string
): Promise<{ status: number; body: string }> {
  const proxy = new URL(PROXY_URL)
  const app = new URL(appUrl)
  return new Promise((resolve, reject) => {
    const request = http.request(
      {
        host: proxy.hostname,
        port: proxy.port || 80,
        path: '/',
        method: 'GET',
        headers: { Host: app.host },
        timeout: 10_000,
      },
      (response) => {
        let body = ''
        response.setEncoding('utf8')
        response.on('data', (chunk) => (body += chunk))
        response.on('end', () =>
          resolve({ status: response.statusCode ?? 0, body })
        )
      }
    )
    request.on('timeout', () => request.destroy(new Error('timed out')))
    request.on('error', reject)
    request.end()
  })
}

/** Stops a test's own container and drops its route, then its project. */
export async function removeProject(page: Page, slug: string): Promise<void> {
  const found = await page.request.get(`/api/projects/by-slug/${slug}`)
  if (!found.ok()) return
  const project = (await found.json()) as { id: number }
  const last = await page.request.get(
    `/api/projects/${project.id}/last-deployment`
  )
  const deployment = last.ok()
    ? ((await last.json()) as { deployment: { id: number } | null }).deployment
    : null
  if (deployment) {
    await page.request.delete(
      `/api/projects/${project.id}/deployments/${deployment.id}/teardown`
    )
  }
  await page.request.delete(`/api/projects/${project.id}`)
}
