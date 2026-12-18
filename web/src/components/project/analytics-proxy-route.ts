// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * The Next.js Pages Router API route the analytics setup hands out to proxy
 * the tracker through the app. The tracker posts to `/api/_temps/<path>`
 * (its default `basePath`: `event`, `speed`, `speed/update`, `identify`,
 * …); the route forwards each request unchanged to the same path of Temps'
 * public ingest, with the project's analytics ingest key, which is what
 * tells Temps the project of an app it does not serve.
 */
export const NEXT_PAGES_PROXY_ROUTE = `// pages/api/_temps/[...path].ts
import type { NextApiRequest, NextApiResponse } from 'next';

// Forward the body as sent: the tracker's beacons are JSON or text/plain.
export const config = { api: { bodyParser: false } };

export default async function handler(
  req: NextApiRequest,
  res: NextApiResponse
) {
  if (req.method !== 'POST') {
    return res.status(405).json({ error: 'Method not allowed' });
  }

  const segments = req.query.path;
  const path = Array.isArray(segments) ? segments.join('/') : (segments ?? '');
  const chunks: Buffer[] = [];
  for await (const chunk of req) {
    chunks.push(typeof chunk === 'string' ? Buffer.from(chunk) : chunk);
  }

  const headers: Record<string, string> = {
    'Content-Type': req.headers['content-type'] ?? 'application/json',
    'User-Agent': req.headers['user-agent'] ?? '',
  };
  const key = process.env.TEMPS_ANALYTICS_KEY;
  if (key) headers['X-Temps-Analytics-Key'] = key;
  const clientIp = req.headers['x-forwarded-for'] ?? req.socket.remoteAddress;
  if (clientIp) headers['X-Forwarded-For'] = String(clientIp);

  // Temps' public ingest: /api/_temps/event, /api/_temps/speed, ...
  const response = await fetch(\`\${process.env.TEMPS_URL}/api/_temps/\${path}\`, {
    method: 'POST',
    headers,
    body: Buffer.concat(chunks),
  });
  res.status(response.status).send(await response.text());
}`

/** The variables {@link NEXT_PAGES_PROXY_ROUTE} reads. */
export const NEXT_PAGES_PROXY_ENV = `# .env.local
TEMPS_URL=https://your-temps-instance.com
# An analytics ingest key of this project (Analytics settings)
TEMPS_ANALYTICS_KEY=pa_your_ingest_key`
