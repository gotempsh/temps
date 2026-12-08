# Session Recording

Privacy-aware session recording (rrweb under the hood) with visual replay in the Temps dashboard.

> **Verified against the real package.** There are **two distinct ways** to record, with different APIs. A prior version of this doc invented `<SessionRecordingProvider enabled maskAllInputs blockClass>` and a `/api/_temps/recordings` endpoint — both wrong.

## Recommended: configure recording on the analytics provider

Recording is driven by the **main** `TempsAnalyticsProvider`. This is the default path — no extra provider needed.

```tsx
import { TempsAnalyticsProvider } from '@temps-sdk/react-analytics';

<TempsAnalyticsProvider
  basePath="/api/_temps"
  enableSessionRecording={true}
  sessionRecordingConfig={{
    maskAllInputs: true,        // default true
    sessionSampleRate: 1.0,     // 0.0–1.0, default 1.0
    excludedPaths: ['/admin'],  // paths never recorded, on top of the built-in sensitive paths
    useDefaultExcludedPaths: true, // default true: login, signup, checkout, payment, billing, password reset, MFA, verification stay excluded
    blockClass: 'rr-block',     // CSS class to block (default 'rr-block')
    maskTextClass: 'rr-mask',   // CSS class to mask text (default 'rr-mask')
    ignoreClass: 'rr-ignore',   // CSS class to ignore (default 'rr-ignore')
    recordCanvas: false,        // default false
    collectFonts: true,         // default true (FontFace-loaded fonts, replay fidelity)
    batchSize: 100,             // events per flush (default 100)
    flushInterval: 10000,       // ms between flushes (default 10000)
    idleTimeout: 60000,         // pause after 60s idle; 0 = never (default 60000)
    debug: false,               // log every failed request and why a page is skipped (default false)
  }}
>
  {children}
</TempsAnalyticsProvider>
```

`sessionRecordingConfig` is the `TempsAnalyticsProviderProps["sessionRecordingConfig"]` shape — confirm the full field list in `package/dist/types.d.ts`.

Recording POSTs to `${basePath}/session-replay/init` once per session and `${basePath}/session-replay/events` for each batch (`/api/_temps/session-replay/...` for Temps-hosted apps), handled by the `temps-analytics-session-replay` backend.

The example above enables recording unconditionally to show the options. Where consent is required, follow [Consent controls the mounted recorder](#consent-controls-the-mounted-recorder) instead.

## Optional: user-toggleable recording (consent flows)

For a user-facing on/off toggle, use the separate `SessionRecordingProvider` and its control hooks. **Its props and hook shape are different from the config object above.**

```ts
// Real signatures from the package:
function SessionRecordingProvider(props: {
  children: React.ReactNode;
  defaultEnabled?: boolean;       // initial state
  persistPreference?: boolean;    // remember the user's choice (localStorage)
}): JSX.Element;

function useSessionRecording(): {
  isRecordingEnabled: boolean;
  enableRecording: () => void;
  disableRecording: () => void;
  toggleRecording: () => void;
  sessionId: string | null;
};

function useSessionRecordingControl(defaultEnabled?: boolean): {
  isEnabled: boolean;
  enable: () => void;
  disable: () => void;
  toggle: () => void;
};
```

> ⚠️ `SessionRecordingProvider` does **not** accept `enabled`, `maskAllInputs`, `blockClass`, or `sampling`. Masking/blocking is configured via `sessionRecordingConfig` on the analytics provider (above). The control hook returns `{ isEnabled, enable, disable, toggle }` — **not** `{ isRecording, startRecording, stopRecording }`.

### Setup

```tsx
'use client';
import { SessionRecordingProvider } from '@temps-sdk/react-analytics';

export function RecordingToggleRoot({ children }: { children: React.ReactNode }) {
  return (
    <SessionRecordingProvider defaultEnabled={false} persistPreference={true}>
      {children}
    </SessionRecordingProvider>
  );
}
```

### Control component

```tsx
'use client';
import { useSessionRecordingControl } from '@temps-sdk/react-analytics';

function RecordingControls() {
  const { isEnabled, enable, disable, toggle } = useSessionRecordingControl();
  return (
    <div>
      <span>Recording: {isEnabled ? 'On' : 'Off'}</span>
      <button onClick={toggle}>{isEnabled ? 'Stop' : 'Start'}</button>
    </div>
  );
}
```

### Consent controls the mounted recorder

`useSessionRecordingControl` keeps its own state, apart from the recorder the
analytics provider mounts: calling its `disable()` does not stop a recording
that is already running. Make consent decide whether the recorder exists:
derive `enableSessionRecording` from the stored consent and give the provider a
`key` that changes with it, so withdrawing consent unmounts the recorder.

```tsx
'use client';
import { TempsAnalyticsProvider } from '@temps-sdk/react-analytics';
import { useEffect, useState, type ReactNode } from 'react';

const CONSENT_KEY = 'session_recording_consent';

export function AnalyticsRoot({ children }: { children: ReactNode }) {
  // null = not asked yet; recording stays off until the visitor accepts.
  const [consent, setConsent] = useState<boolean | null>(null);

  useEffect(() => {
    const stored = localStorage.getItem(CONSENT_KEY);
    setConsent(stored === null ? null : stored === 'true');
  }, []);

  const decide = (value: boolean) => {
    localStorage.setItem(CONSENT_KEY, String(value));
    setConsent(value);
  };

  return (
    <TempsAnalyticsProvider
      key={consent === true ? 'recording' : 'not-recording'}
      enableSessionRecording={consent === true}
      sessionRecordingConfig={{ maskAllInputs: true }}
    >
      {children}
      <ConsentBanner open={consent === null} onDecide={decide} />
      <button onClick={() => decide(false)} hidden={consent !== true}>
        Stop recording my session
      </button>
    </TempsAnalyticsProvider>
  );
}

function ConsentBanner({ open, onDecide }: { open: boolean; onDecide: (value: boolean) => void }) {
  if (!open) return null;
  return (
    <div className="fixed bottom-4 right-4 rounded bg-white p-4 shadow-lg">
      <p>We record sessions to improve your experience.</p>
      <div className="mt-2 flex gap-2">
        <button onClick={() => onDecide(true)}>Accept</button>
        <button onClick={() => onDecide(false)}>Decline</button>
      </div>
    </div>
  );
}
```

Remounting the provider also restarts analytics tracking for the page, which
is the intended cost of a consent change. After wiring it, check in the
browser's Network panel that no `session-replay` request is sent before
Accept, and none after "Stop recording".

## Privacy controls (masking & blocking)

Masking/blocking is driven by the CSS classes you configure in `sessionRecordingConfig` (defaults: `rr-block`, `rr-mask`, `rr-ignore`).

```tsx
// Block an element entirely (replaced by a placeholder in replay)
<div className="rr-block"><CreditCardForm /></div>

// Mask text content (shown as asterisks in replay)
<span className="rr-mask">{accountBalance}</span>

// Ignore an element from recording
<div className="rr-ignore"><NoisyWidget /></div>
```

If you set custom class names in `sessionRecordingConfig`, use those instead.

## Verification

1. Open DevTools → Network and look for POSTs to `/api/_temps/session-replay`.
2. Interact with the app to generate events.
3. Open the session replay in the Temps dashboard.
4. Confirm masked/blocked elements are obscured in the replay.

## Troubleshooting

- **Nothing recorded:** confirm `enableSessionRecording={true}` on the provider (or that the user enabled it via the toggle), and that `ignoreLocalhost` isn't suppressing all traffic on localhost.
- **Sensitive data visible:** add the configured block/mask class to the element, and keep `maskAllInputs: true`.
- **Too many requests:** raise `sessionSampleRate` granularity, `batchSize`, or `flushInterval`.
