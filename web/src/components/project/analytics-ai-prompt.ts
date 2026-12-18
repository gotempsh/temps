// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * The "Hand off to agent" prompt of the analytics setup wizard for a
 * framework that uses the Temps React SDK. Every provider tag in it carries
 * the project's identity mode, so an agent never installs a tracker that
 * stores ids on a cookieless project (ADR 109 D3).
 */
import { withCookielessTracker } from './analytics-tracker-snippets'

export type AnalyticsPromptFramework = {
  name: string
  description?: string
  /** Already adjusted to the identity mode (`withCookielessTracker`). */
  setupCode: string
  envExample?: string
  apiRouteCode?: string
}

/** Every option the provider takes, as the prompt documents them. */
const PROVIDER_CONFIGURATION = `<TempsAnalyticsProvider
  basePath="/api/_temps"
  autoTrack={{
    pageviews: true,       // Auto-track page views
    pageLeave: true,       // Track time on page
    speedAnalytics: true,  // Track Web Vitals (LCP, FCP, CLS, TTFB, INP)
    engagement: true,      // Track engagement
    engagementInterval: 30000,
  }}
  debug={process.env.NODE_ENV === 'development'}
>
  {children}
</TempsAnalyticsProvider>`

export function analyticsAiPrompt({
  framework: fw,
  installCommand,
  cookieless,
}: {
  framework: AnalyticsPromptFramework
  installCommand: string
  cookieless: boolean
}): string {
  return `Add Temps analytics to my ${fw.name}${fw.description ? ` (${fw.description})` : ''} application.

## Using an AI coding CLI? Install the Temps skill

Works with Claude Code, OpenCode, Codex, and any other CLI that supports the skills format. The \`temps\` skill has the canonical, framework-specific instructions and stays up to date.

\`\`\`bash
# Install the skill (one-time)
npx skills add https://github.com/gotempsh/temps --skill temps

# Then invoke it in your CLI:
/temps add analytics
\`\`\`

If the skill is already installed, just run \`/temps add analytics\` and skip the manual steps below.

## Installation

\`\`\`bash
${installCommand}
\`\`\`

## Setup

Wrap the app with the TempsAnalyticsProvider. Here is the framework-specific setup:

\`\`\`tsx
${fw.setupCode}
\`\`\`
${fw.envExample ? `\n## Environment Variables\n\n\`\`\`bash\n${fw.envExample}\n\`\`\`` : ''}
${fw.apiRouteCode ? `\n## API Route (for proxying analytics events)\n\n\`\`\`typescript\n${fw.apiRouteCode}\n\`\`\`` : ''}

## Provider Configuration

The TempsAnalyticsProvider accepts these options:

\`\`\`tsx
${withCookielessTracker(PROVIDER_CONFIGURATION, cookieless)}
\`\`\`

## Available Hooks

| Hook | Purpose |
|------|---------|
| \`useTrackEvent\` | Track custom events |
| \`useAnalytics\` | Access analytics context, identify users |
| \`useScrollVisibility\` | Track element visibility on scroll |
| \`usePageLeave\` | Track page leave and time on page |
| \`useEngagementTracking\` | Heartbeat engagement monitoring |
| \`useSpeedAnalytics\` | Web Vitals (LCP, FCP, CLS, TTFB, INP) |
| \`useTrackPageview\` | Manual page view tracking |

## Track Custom Events

\`\`\`tsx
'use client';
import { useTrackEvent } from '@temps-sdk/react-analytics';

function MyComponent() {
  const trackEvent = useTrackEvent();

  const handleClick = () => {
    trackEvent('button_click', {
      button_id: 'subscribe',
      plan: 'premium'
    });
  };

  return <button onClick={handleClick}>Subscribe</button>;
}
\`\`\`

## Identify Users

\`\`\`tsx
'use client';
import { useAnalytics } from '@temps-sdk/react-analytics';
import { useEffect } from 'react';

function UserProfile({ user }) {
  const { identify } = useAnalytics();

  useEffect(() => {
    if (user) {
      identify(user.id, {
        email: user.email,
        name: user.name,
        plan: user.subscription?.plan
      });
    }
  }, [user, identify]);

  return <div>Profile</div>;
}
\`\`\`

## Verification

After implementation:
1. Check browser DevTools Network tab for \`/api/_temps\` requests
2. Verify events appear in the Temps dashboard
3. Confirm Web Vitals are being captured`
}
