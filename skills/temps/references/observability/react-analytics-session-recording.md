# Session Recording

Privacy-aware session recording (rrweb under the hood) with visual replay in the Temps dashboard.

> **Verified against the real package.** Record from the analytics provider, or mount `<SessionRecorder>` yourself when consent decides. A prior version of this doc invented `<SessionRecordingProvider enabled maskAllInputs blockClass>` and a `/api/_temps/recordings` endpoint — both wrong.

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

## Consent controls the mounted recorder

Leave the provider's recording off and mount `<SessionRecorder>` yourself, only
while the visitor consents. Two things make this necessary:

- `enableSessionRecording` is only a default. The provider first reads
  `temps_session_recording_enabled` from `localStorage`, so a saved `true`
  records whatever the prop says. Remove that key before the provider renders.
- Changing the prop or the provider's `key` is no substitute: a new `key`
  remounts the whole app and loses its state, such as a half-filled form.

```tsx
'use client';
import { SessionRecorder, TempsAnalyticsProvider, useTempsAnalytics } from '@temps-sdk/react-analytics';
import { useEffect, useState, type ReactNode } from 'react';

// Apps hosted elsewhere also pass `ingestKey` to the provider and the recorder.
const BASE_PATH = '/api/_temps';
const CONSENT_KEY = 'session_recording_consent';
const SDK_PREFERENCE_KEY = 'temps_session_recording_enabled';

// Storage can be blocked or full, and then every access may throw.
function readConsent(): boolean | null {
  try {
    const stored = localStorage.getItem(CONSENT_KEY);
    return stored === null ? null : stored === 'true';
  } catch {
    return null; // unreadable is not consent
  }
}

// Returns whether the choice was saved.
function writeConsent(value: boolean): boolean {
  try {
    localStorage.setItem(CONSENT_KEY, String(value));
    return true;
  } catch {
    try {
      // Removing works on full storage, so an old "true" cannot come back.
      localStorage.removeItem(CONSENT_KEY);
    } catch {
      // Storage is blocked: nothing was saved and nothing can be read.
    }
    return false;
  }
}

export function AnalyticsRoot({ children }: { children: ReactNode }) {
  // Runs once, before the provider below reads the key.
  useState(() => {
    try {
      localStorage.removeItem(SDK_PREFERENCE_KEY);
    } catch {
      // Server render or blocked storage: the SDK cannot read it either.
    }
  });

  return (
    <TempsAnalyticsProvider basePath={BASE_PATH}>
      {children}
      <ConsentedRecording />
    </TempsAnalyticsProvider>
  );
}

function ConsentedRecording() {
  // False on localhost, when `disabled`, and for visitors who opted out.
  const { enabled } = useTempsAnalytics();
  // null = not asked yet; recording stays off until the visitor accepts.
  const [consent, setConsent] = useState<boolean | null>(null);

  useEffect(() => {
    setConsent(readConsent());
    // A choice made in another tab applies here too.
    const sync = (event: StorageEvent) => {
      if (event.key === CONSENT_KEY || event.key === null) setConsent(readConsent());
    };
    window.addEventListener('storage', sync);
    return () => window.removeEventListener('storage', sync);
  }, []);

  const decide = (value: boolean) => {
    // A "no" always applies. A "yes" applies only once saved: other tabs learn
    // of a withdrawal through the saved key, so they could not stop without it.
    const saved = writeConsent(value);
    setConsent(value && saved);
  };

  return (
    <>
      {enabled && consent === true && (
        // Takes the `sessionRecordingConfig` options as props.
        <SessionRecorder basePath={BASE_PATH} enabled maskAllInputs />
      )}
      <ConsentBanner open={consent === null} onDecide={decide} />
      <button onClick={() => decide(false)} hidden={consent !== true}>
        Stop recording my session
      </button>
    </>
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

After wiring it, check in the browser's Network panel that no `session-replay`
request is sent before Accept. "Stop recording" ends capture and then uploads
what was already buffered, so one last `session-replay/events` request can
follow the click. After it, interacting with the page must send no more.

## The SDK's toggle hooks are not a consent control

The package also exports `SessionRecordingProvider`, `useSessionRecording` and
`useSessionRecordingControl`. None of them starts or stops a recorder that is
already running, so do not build an on/off switch or a consent flow on them.
Their signatures, for reading code that already uses them:

```ts
function SessionRecordingProvider(props: {
  children: React.ReactNode;
  defaultEnabled?: boolean;       // initial state
  persistPreference?: boolean;    // remember the choice (localStorage)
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

- **Nothing recorded:** confirm `enableSessionRecording={true}` on the provider (or, with the consent flow, that the visitor accepted), and that `ignoreLocalhost` isn't suppressing all traffic on localhost.
- **Sensitive data visible:** add the configured block/mask class to the element, and keep `maskAllInputs: true`.
- **Too many requests:** raise `sessionSampleRate` granularity, `batchSize`, or `flushInterval`.
