# @temps-sdk/analytics-browser

Vanilla JS analytics SDK for Temps. Use it programmatically or as a zero-config CDN script.

## Installation

```bash
npm install @temps-sdk/analytics-browser
```

## Programmatic

```ts
import { init, trackEvent } from "@temps-sdk/analytics-browser";

init({
  basePath: "/api/_temps",
  domain: "example.com",
  enableSessionRecording: false,
});

// Later in your app:
trackEvent("signup", { plan: "pro" });
```

The session-replay library is loaded with a dynamic `import()` when a recording
starts, so bundlers put it in a separate chunk. To build a single IIFE or UMD
file with Rollup, set `output.inlineDynamicImports: true`.

After `init()`, a global `window.temps` handle is exposed for convenience.

## CDN script tag (zero config)

```html
<script
  defer
  src="https://cdn.jsdelivr.net/npm/@temps-sdk/analytics-browser@0.0.8/dist/temps.min.js"
></script>
```

By default, the script posts to the current site's relative `/api/_temps/*`
endpoints. The script CDN origin is never used for ingest requests.

All `data-*` attributes on the script tag map to `AnalyticsOptions`
(kebab-case to camelCase), and are only needed for overrides.

```html
<script
  defer
  src="https://cdn.jsdelivr.net/npm/@temps-sdk/analytics-browser@0.0.8/dist/temps.min.js"
  data-session-recording="true"
></script>
```

For apps deployed on Temps, `/api/_temps/*` is handled by the platform. For
external apps, add a same-origin rewrite or proxy for `/api/_temps/*` to the
Temps instance.

### The light script

`temps.min.js` is one complete file. Most of it is the session-replay library,
which a page needs only while it records. `temps.light.min.js` leaves the
library out, which makes the script less than a third of the size, and takes
the same attributes:

```html
<script
  defer
  src="https://cdn.jsdelivr.net/npm/@temps-sdk/analytics-browser@<version>/dist/temps.light.min.js"
></script>
```

Replace `<version>` with a release after `0.1.0-beta.71`; earlier ones do not
have this file.

When a recording starts, the light script loads `temps.recorder.min.js` from
next to itself. Keep `temps.min.js` if that second file cannot load, for
example because you host a copy of a single file or your content security policy
allows one exact URL. If it is blocked anyway, analytics keeps working, nothing
is recorded, and the browser console says why, once.

With `integrity` on the script tag, the second file is checked against a hash
built into the first one. The tag's `nonce` and `crossorigin` are passed on too.

### Attributes

| Attribute | Type | Notes |
|---|---|---|
| `data-domain` | string | Overrides detected hostname |
| `data-base-path` | string | Optional override. Defaults to `/api/_temps` |
| `data-disabled` | `"true"` \| `"false"` | Kill switch |
| `data-cookieless` | `"true"` \| `"false"` | Default: false. Store nothing on the visitor's device. Ignored by `0.0.8`; use `0.1.0-beta.68` or later |
| `data-ignore-localhost` | `"true"` \| `"false"` | Default: true |
| `data-auto-track-pageviews` | `"true"` \| `"false"` | Default: true |
| `data-auto-track-page-leave` | `"true"` \| `"false"` | Default: true |
| `data-auto-track-speed-analytics` | `"true"` \| `"false"` | Default: true |
| `data-auto-track-engagement` | `"true"` \| `"false"` | Default: true |
| `data-heartbeat-interval` | number (ms) | Default: 30000 |
| `data-session-recording` | `"true"` \| `"false"` | Default: false |
| `data-session-sample-rate` | 0.0 - 1.0 | Default: 1.0 |
| `data-excluded-paths` | csv | e.g. `/admin/*,/settings/*` |

The attributes are read from the script's own tag, with or without `defer` or
`async`. Releases up to `0.1.0-beta.71` can miss them, `data-cookieless`
included, unless the tag has `defer`. A `type="module"` script cannot know its own tag: add `data-temps` to
it so its attributes are found.

## HTML attributes for declarative events

```html
<button temps-event-name="cta_click" temps-data-section="hero">Get started</button>
```

Any element with `temps-event-name` fires an event on click. All `temps-data-*`
attributes are sent as event properties.

## API

```ts
import { init, getAnalytics, trackEvent, trackPageview, destroy } from "@temps-sdk/analytics-browser";
import { createAnalytics } from "@temps-sdk/analytics-browser"; // re-exported from core
```

`init()` replaces any previous instance (useful for hot reload); `destroy()` tears it down.

## Publishing

`bun run build` emits:

- `dist/index.js` and `dist/auto.js` for ESM imports
- `dist/temps.js` and `dist/temps.min.js` for CDN script tags
- `dist/temps.light.min.js` and `dist/temps.recorder.min.js` for the light script

Before publishing, run:

```bash
bun run test:run
npm publish --access public
```
