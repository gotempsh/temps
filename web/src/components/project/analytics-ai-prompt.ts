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

When the user signs out, call \`reset()\`. Until it runs, this browser is still that user's visitor: what the next person does on it is recorded as theirs, and the next \`identify\` puts the new user's name on that same visitor, earlier activity included.

\`reset()\` rejects when Temps did not confirm it (the device was offline, or the request failed). The tracking cookie Temps set still names the signed-out visitor until a reset reaches it, so try again, and never call \`identify\` for anyone else before a reset has succeeded.

\`\`\`tsx
'use client';
import { useTempsAnalytics } from '@temps-sdk/react-analytics';

function SignOutButton({ signOut }) {
  const { reset } = useTempsAnalytics();

  async function resetAnalytics() {
    for (let attempt = 1; ; attempt += 1) {
      try {
        await reset();
        return;
      } catch (error) {
        // Temps did not confirm: the visitor is still the signed-out user's.
        if (attempt === 3) throw error;
        await new Promise((resolve) => setTimeout(resolve, attempt * 1000));
      }
    }
  }

  return (
    <button
      onClick={async () => {
        // Before the app's own sign-out, which may leave this page.
        await resetAnalytics();
        await signOut();
      }}
    >
      Sign out
    </button>
  );
}
\`\`\`

If every attempt fails, do not sign the user out as if the browser were clean: show the error and let them try again, or record in the app's own state that a reset is owed and call \`reset()\` on the next page load, before any \`identify\`.`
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
