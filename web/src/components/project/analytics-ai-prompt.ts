// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * The "Hand off to agent" prompt of the analytics setup wizard for a
 * framework that uses the Temps React SDK. Every provider tag in it carries
 * the project's identity mode, so an agent never installs a tracker that
 * stores ids on a cookieless project (ADR 109 D3).
 */
import { COOKIELESS_SDK_VERSION, pinCookielessSdk } from '@/lib/cookieless-sdk'
import { withCookielessTracker } from './analytics-tracker-snippets'

export type AnalyticsPromptFramework = {
  name: string
  description?: string
  /** Already adjusted to the identity mode (`withCookielessTracker`). */
  setupCode: string
  envExample?: string
}

/**
 * The provider's main options, as `<TempsAnalyticsProvider>` takes them
 * (`TempsAnalyticsProviderProps` of `@temps-sdk/react-analytics`): flat
 * props, every one shown with its default.
 */
const PROVIDER_CONFIGURATION = `<TempsAnalyticsProvider
  basePath="/api/_temps"
  autoTrackPageviews={true}
  autoTrackPageLeave={true}
  autoTrackSpeedAnalytics={true}
  autoTrackEngagement={true}
  heartbeatInterval={30000}
  ignoreLocalhost={true}
>
  {children}
</TempsAnalyticsProvider>`

const PROVIDER_OPTIONS = `- \`basePath\`: where the tracker sends its data (default \`/api/_temps\`)
- \`autoTrackPageviews\`: page views on route changes
- \`autoTrackPageLeave\`: page leave and time on page
- \`autoTrackSpeedAnalytics\`: Web Vitals (LCP, FCP, CLS, TTFB, INP)
- \`autoTrackEngagement\`, \`heartbeatInterval\`: engagement heartbeats, every 30 s by default
- \`ignoreLocalhost\`: send nothing from localhost
- \`cookieless\`: store nothing on the device (no visitor or session id)`

/**
 * The command that runs the Temps skill for analytics, carrying the
 * project's identity mode: the copyable command in the setup wizard and the
 * one in the hand-off prompt are the same text.
 */
export function analyticsSkillCommand(cookieless: boolean): string {
  return cookieless
    ? '/temps add analytics with the cookieless prop on TempsAnalyticsProvider'
    : '/temps add analytics'
}

/**
 * How to run the Temps skill. The skill does not know the project's identity
 * mode and installs the default, persistent tracker, so a cookieless
 * project's prompt tells it, and never lets the agent skip the setup below,
 * which carries the `cookieless` prop.
 */
function skillSection(cookieless: boolean): string {
  const invoke = analyticsSkillCommand(cookieless)
  const after = cookieless
    ? 'This project is cookieless. Left to its defaults the skill installs a tracker that stores a visitor id, so after it runs, compare its code with the Setup below: every `TempsAnalyticsProvider` passes `cookieless`, and nothing stores a visitor or session id (no cookie, localStorage or sessionStorage).'
    : 'If the skill is already installed, just run `/temps add analytics` and skip the manual steps below.'
  return `\`\`\`bash
# Install the skill (one-time)
npx skills add https://github.com/gotempsh/temps --skill temps

# Then invoke it in your CLI:
${invoke}
\`\`\`

${after}`
}

/**
 * How to identify users. A cookieless project stores no visitor id, so
 * `identify` has nothing to attach the user to and the SDK skips the call.
 * Its prompt says so instead of handing the
 * agent code that records nothing.
 *
 * A persistent project's `identify` is real, so its prompt also carries the
 * sign-out half: without `reset()` the browser stays the signed-out user's
 * visitor, and the next person's `identify` relabels that visitor.
 */
function identifySection(cookieless: boolean): string {
  if (cookieless) {
    return "This project is cookieless, so do not call `identify`: no visitor id is stored on the device, so there is nothing to attach a user to, and the SDK skips the call. To identify users, the project owner first switches visitor identity to persistent in the project's analytics settings."
  }
  return `\`identify\` needs \`@temps-sdk/react-analytics@${COOKIELESS_SDK_VERSION}\`, the release installed above. The release npm tags \`latest\` accepts the call and sends nothing.

\`\`\`tsx
'use client';
import { useTempsAnalytics } from '@temps-sdk/react-analytics';
import { useEffect } from 'react';

function UserProfile({ user }) {
  const { identify } = useTempsAnalytics();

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

When the user signs out, call \`reset()\` and then load a new page from the server. Until a reset is confirmed, this browser is still that user's visitor: what the next person does on it is recorded as theirs, and the next \`identify\` puts the new user's name on that same visitor, earlier activity included.

Three rules, all of them needed on a browser more than one person uses:

1. Sign the user out of the app first. Never keep someone signed in because analytics could not be reached.
2. After \`reset()\`, leave with a full page load (\`window.location.assign\`), not a client-side route change. Temps gives the browser its new, anonymous visitor when it serves a page. Without one, \`identify\` answers \`visitor_not_found\` and the next user is never identified.
3. \`reset()\` rejects when Temps did not confirm it (the device was offline, or the request failed): the tracking cookie Temps set still names the signed-out visitor. Try again. If it still fails, turn tracking off in this browser. Do not put the reset off to a later page load: until it ran, the tracker would send the next person's page views under that cookie.

\`\`\`tsx
'use client';
import { useTempsAnalytics } from '@temps-sdk/react-analytics';

// Set when a sign-out could not reset the visitor.
export const ANALYTICS_OFF_KEY = 'analytics-reset-unconfirmed';

function SignOutButton({ signOut }) {
  const { reset } = useTempsAnalytics();

  async function resetAnalytics() {
    for (let attempt = 1; attempt <= 3; attempt += 1) {
      try {
        await reset();
        return true;
      } catch {
        // Temps did not confirm: the visitor is still the signed-out user's.
        if (attempt < 3) {
          await new Promise((resolve) => setTimeout(resolve, attempt * 1000));
        }
      }
    }
    return false;
  }

  return (
    <button
      onClick={async () => {
        // The app's own sign-out, without navigating away yet.
        await signOut();
        if (!(await resetAnalytics())) {
          localStorage.setItem(ANALYTICS_OFF_KEY, '1');
        }
        // A full page load: Temps issues the new visitor with the page.
        window.location.assign('/');
      }}
    >
      Sign out
    </button>
  );
}
\`\`\`

While that key is set, render \`<TempsAnalyticsProvider disabled>\`: nothing is sent under the signed-out user's visitor, and \`identify\` does nothing. Read the key before the provider first renders (in a server-rendered app, keep it in a cookie the server reads instead), because the provider sends its first page view as soon as it mounts. Tracking then stays off in that browser. \`reset()\` is skipped too while the provider is disabled, so do not clear the key to try again.`
}

/**
 * The prompt. Its install command always names the release that has what the
 * prompt describes, whatever the identity mode: the one npm tags `latest`
 * has no `cookieless` prop, and its `identify` does nothing.
 */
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

${skillSection(cookieless)}

## Installation

\`\`\`bash
${pinCookielessSdk(installCommand)}
\`\`\`

## Setup

Wrap the app with the TempsAnalyticsProvider. Here is the framework-specific setup:

Temps answers the tracker's \`/api/_temps\` requests itself for an app it deploys. Do not add an API route, rewrite or other server-side proxy for them: Temps would see your server's address for every visitor instead of the visitor's own, and could no longer tell visitors apart.

\`\`\`tsx
${fw.setupCode}
\`\`\`
${fw.envExample ? `\n## Environment Variables\n\n\`\`\`bash\n${fw.envExample}\n\`\`\`` : ''}

## Provider Configuration

The TempsAnalyticsProvider takes its options as props:

\`\`\`tsx
${withCookielessTracker(PROVIDER_CONFIGURATION, cookieless)}
\`\`\`

${PROVIDER_OPTIONS}

## Available Hooks

| Hook | Purpose |
|------|---------|
| \`useTrackEvent\` | Track custom events |
| \`useTempsAnalytics\` | Access the analytics context: identify users, reset at sign-out |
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

${identifySection(cookieless)}

## Verification

After implementation:
1. Check browser DevTools Network tab for \`/api/_temps\` requests
2. Verify events appear in the Temps dashboard
3. Confirm Web Vitals are being captured`
}
