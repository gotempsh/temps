# ADR 109: What web analytics is missing to match Plausible

## Status

Proposed — 2026-11-19. D1 to D4 are implemented; what they settled is
recorded under "Settled while implementing D1" to "... D4". D5 to D9 are
not started.

Related: ADR 012 (ClickHouse analytics backend), ADR 076 (analytics ingest
keys), ADR 110 (product analytics gaps against PostHog; D2 here is the goal
metric its experiments use, and the user id of D4 is what its cohorts and
flag targeting key on).

This is one of four gap ADRs (109 Plausible, 110 PostHog, 108 Better Stack,
111 Sentry). Each one records what a comparable product offers that Temps does
not, ranked from most to least important. The target is 90% of what a typical
user of that product relies on, not feature-for-feature parity.

## Context

Plausible is the closest of the four. A site owner who moves from Plausible to
Temps today keeps most of the dashboard.

### What exists

| Area | Where | Today |
|---|---|---|
| Visitors, sessions, page views, bounce rate, live visitors | `crates/temps-analytics` | Yes |
| Breakdowns: pages, referrers, channels, UTM, country/region/city, browser, OS, device, language | `web/src/components/analytics/overview/` | Yes |
| Drill-downs by dimension, period comparison | `filter_*` fields in `crates/temps-analytics/src/types/requests.rs` (visitors list), the channel card's drill-down | Partly. There is no filter that applies to the whole overview; the `filter_*` fields segment the visitors list |
| Custom events | `/projects/{project_id}/events/*` in `crates/temps-analytics-events`, `/analytics/event-*` in `crates/temps-analytics` | Yes. Breakdowns were over fixed columns only (`PropertyColumn`); a breakdown by a custom property came with D1 (`GET /analytics/event-properties`) |
| Funnels | `crates/temps-analytics-funnels` | Yes |
| Engagement time (heartbeat, page leave) | `sdks/node/packages/analytics-core/src/EngagementTracker.ts` | Yes |
| Bot and AI-crawler filtering | `crates/temps-analytics-backend`, `web/src/pages/ProjectAiCrawlers.tsx` | Yes |
| Weekly email digest with visitors and top pages | `crates/temps-notifications/src/digest/` | Yes, weekly only |
| Revenue (Stripe MRR, customers) | `crates/temps-revenue` | Yes, not tied to a conversion |
| Visitor profiles with first-touch source, sessions and replays | `crates/temps-entities/src/visitor.rs`, `web/src/components/visitors/VisitorDetail.tsx` | Yes |
| Visitor enrichment | `PUT /analytics/visitors/{visitor_id}/enrich` | Server-side only |
| Journey of one visitor: sessions, pages, events | `/analytics/visitors/{visitor_id}/journey`, `web/src/components/visitors/VisitorJourney.tsx` | Yes, per browser |

### What the tracker sends by itself

The browser tracker emits three events without any code from the site owner:
`page_view`, `page_leave` and `heartbeat` (`Analytics.ts`,
`EngagementTracker.ts`). Everything else needs an explicit `track()` call.

### How a visitor is identified

Two mechanisms, both persistent:

- When Temps serves the page, the proxy sets `_temps_visitor_id` (365 days) and
  `_temps_sid` (30 minutes): `crates/temps-proxy/src/proxy.rs`,
  `visitor_max_age_days` and `session_max_age_minutes` in
  `crates/temps-proxy/src/traits.rs`.
- When Temps is only the analytics backend, the SDK stores `temps_visitor_id`
  and `temps_session_id` in `localStorage`
  (`sdks/node/packages/analytics-core/src/identity.ts`).

There is no mode that stores nothing on the visitor's device.

### How a visitor becomes a known user

Enrichment is a server-side `PUT` that merges a `custom_data` object into the
visitor row. To use it at signup, a developer has to do four things by hand:
get the visitor id from the browser to their backend (the sealed
`_temps_visitor_id` cookie when Temps proxies the app, otherwise the
`localStorage` id), hold a credential there (an API key, or the injected
deployment token with `visitors:enrich`), call the endpoint, and check
`success` in the answer.

The browser SDKs do not help:

- `identify(userId, traits)` exists in `analytics-core` and in the React
  provider and does nothing. Its body is a comment: "Placeholder for SDK
  parity; implement when identity endpoint is available"
  (`sdks/node/packages/analytics-core/src/Analytics.ts`).
- The analytics documentation shows `analytics.getVisitorId()` as the way to
  read the id in React. No SDK package defines it.

Nor does the data model. A visitor row has no user id: who the person is
lives in free-form `custom_data`. So the visitors list cannot be searched by
email or user id (its filters are country, region, city, channel and
referrer), and one person on a phone and a laptop is two unrelated visitors.

## Decision

The gaps, most important first. Each is a separate piece of work with its own
PR; this ADR fixes the order and the shape, not the implementation detail.

### D1. Outbound links, file downloads and 404s, tracked automatically

**Missing.** A Plausible user gets these three reports by ticking a box. In
Temps each needs hand-written `track()` calls, so most sites never have them.

**Shape.**

- *Outbound links and file downloads.* One delegated `click` listener in
  `analytics-core`, on by default, emitting `outbound_click` (property: target
  host and URL) and `file_download` (property: URL and extension). The
  extension list is configurable; the default covers documents, archives,
  media and installers. One listener for the whole document, no per-link
  handlers, `sendBeacon` as the existing events use.
- *404s, server side.* Temps is the proxy, so it already records the status
  code, path, referrer and bot flag of every request in `proxy_logs`. A
  "Not found" report (path, hits, top referrer) is a query over rows that
  exist today, with no change to the site and no new write on the request
  path.
- *404s, client side.* Single-page apps answer `200` for a missing route, and
  sites that only use Temps for analytics have no proxy logs. For those, a
  `trackNotFound()` call and a `data-temps-404` marker emit a `not_found`
  event.

These are ordinary events, so they appear in the existing event breakdowns and
can be used as goals (D2) and funnel steps with no extra work.

### D2. Conversion goals

**Missing.** There is no way to say "a signup is a conversion" and see a
conversion rate. Funnels are the only conversion view, and they need at least
two steps. The existing `/projects/{project_id}/analytics/activity/goals`
endpoint is unrelated: those are prompts for the AI activity report.

**Shape.**

- A goal is a named row per project: either an event (name plus an optional
  property filter) or a page (path pattern). It reuses the matching funnel
  steps already have (`funnel_steps.event_name`, `event_filter`).
- The overview gains a Goals section: unique conversions, total conversions,
  conversion rate against visitors in the selected period.
- A goal is a dashboard filter like any dimension: "show me sources for
  visitors who converted".
- A goal may name a numeric property and currency as its revenue value, giving
  revenue and average order value per source. This is separate from the Stripe
  MRR in `temps-revenue`, which is account-level and not attributed to a
  visit.
- Because the name collides with the AI report's "goals", the UI calls these
  **Conversions** and the entity is `analytics_goals`.

### D3. Cookieless tracking

**Missing.** Both identity mechanisms store an identifier on the device, so a
site in the EU needs a consent banner before it can count anyone. Plausible's
main selling point is that it does not.

**Shape.**

- A per-project identity mode, stored on the project's analytics settings row
  (not an environment variable): `persistent` (today's behaviour, the default
  for existing projects) or `cookieless`.
- In `cookieless` mode the visitor id is a hash of a daily salt, the project,
  the client address and the user agent. The salt rotates every 24 hours and
  the previous one is deleted, so a visitor cannot be followed across days or
  recovered from stored data. The proxy sets no analytics cookie and the SDK
  writes nothing to `localStorage`.
- The salt is one small value per instance, loaded into memory and swapped on
  rotation. Computing the id is one hash per event with no I/O, which keeps
  the ingest path within the hot-path rules. Every node that ingests must read
  the same salt, so it lives in the database, not in process memory alone.

**Consequences the UI must state.** In cookieless mode a returning visitor is
a new visitor the next day. Multi-day profiles of anonymous visitors,
"returning visitors" and the retention insight of ADR 110 do not work, and
unique-visitor counts over a period are sums of daily uniques. Visitors who
sign in and are identified (D4) are the exception: their user id joins their
days together. The settings page says so next to the switch; the affected
views show a short fact line rather than empty charts.

### D4. One call to identify a visitor at signup

**Missing.** See *How a visitor becomes a known user*. Linking a signup to the
visit that produced it is the most common thing a developer wants from
visitor-level analytics, and today it is a multi-step integration that the
browser SDK's own `identify()` silently ignores.

Plausible does not do this at all: it is aggregate-only by design. Temps
already keeps visitor profiles, so this is where it should be better than
Plausible rather than equal to it.

**Shape.**

- **Browser: make `identify()` real.** `identify(userId, traits)` in
  `analytics-core`, and therefore in the React, Vue and Svelte packages, sends
  the user id and traits through the existing ingest endpoint. The server
  applies them to the visitor the request already resolves to. A browser can
  therefore only label itself; it never names a visitor id.
- **Server: one helper.** `temps.analytics.identify(request, { userId,
  traits })` in the Node SDK reads the visitor from the incoming request (the
  sealed cookie, or the id the browser SDK forwards in a header) and calls
  enrichment with the injected deployment token. The developer passes the
  request and the user; nothing else. The same helper follows in other
  languages as analytics SDKs appear (ADR 110 D9).
- **Fix or remove `getVisitorId()`.** Either the SDK exports it or the
  documentation stops showing it. With the two calls above, few apps need it.
- **A user id on the visitor.** An indexed `user_id` column next to
  `custom_data`, set by `identify`. Traits stay in `custom_data`.
- **Trust.** Traits sent from a browser are claims by that browser. They are
  stored with their origin (`browser` or `server`) so the console can show
  which facts the app's backend vouched for, and a per-project setting can
  refuse browser-origin identity altogether for apps that need it verified.
  The limits deployment tokens already have apply to both paths: 32 keys,
  8 KB, a per-minute budget on visitor-changing writes.
- **Volume.** `identify` is called on sign-in, not per event. The SDK
  remembers what it last sent and skips an identical call, and the server
  writes the visitor row only when something changed, so a provider that
  calls `identify` on every render costs nothing.
- **Sign-out.** `reset()` clears the browser-side identity so the next person
  on a shared device starts as a new visitor.

**With cookieless mode (D3).** A user id is the one stable identity a
cookieless project has. An identified user's sessions can be joined across
days by `user_id`; the anonymous visits before sign-in can only be joined
within the same day.

### D5. Analysing a visitor's journey

> Amended by [ADR-126](./126-integrated-analytics-for-agents.md) D3: the person
> API, its timeline across signals, undoing an identify, and deletion as a job.

**Missing.** The journey view shows one visitor's sessions, pages and events,
with the channel and campaign of each session. Three things stop it answering
"how did this customer get here?":

1. **Finding the person.** No search by email, user id or any trait.
2. **One person, several browsers.** Each device is a separate visitor with a
   separate journey.
3. **One signal.** Replays are a separate tab; errors, feedback and revenue
   for the same visitor are in other parts of the console. Error events
   already carry a `visitor_id`.

And nothing answers the same question for many visitors at once.

**Shape.**

- **Search** the visitors list by `user_id` and by a small set of indexed
  traits (email, name), using the column D4 adds.
- **A person view.** Visitors sharing a `user_id` are shown as one person: one
  merged journey, with each session labelled by device. The rows are joined
  at query time, not rewritten, so a wrong `identify` call can be undone by
  correcting it.
- **One timeline.** The journey places sessions, conversions (D2), errors,
  replays, feedback and revenue events in time order, each linking to its own
  detail page. The first touch (`first_referrer`, `first_channel`,
  `first_utm_*`, already stored on the visitor) and the first conversion are
  called out at the top with the time between them.
- **Journeys in aggregate.** For a chosen conversion: the most common
  sequences of pages and events before it, the number of sessions and days it
  took, and the first-touch and last-touch source. This is the existing page
  flow run backwards from a goal instead of forwards from an entry page, over
  a bounded period and a bounded number of paths.
- **Deletion.** A person can be deleted as a unit (all their visitors, events
  and replays), which is what a data-subject request asks for.

### D6. Shared and public dashboards

**Missing.** Analytics can only be seen by a signed-in Temps user. There is no
link to send a client and no embed.

**Shape.** Status pages already solve this safely: a 128-bit random link, a
page built from an allowlist rather than by hiding fields, an in-memory
snapshot so public traffic never runs a query, and per-client rate limits
(`crates/temps-status-page/src/services/public_pages/`). A shared dashboard
uses the same pattern for a fixed set of aggregate views. It never exposes
visitor-level data, session replay or event properties. Optional password;
revocable by rotating the link.

### D7. CSV export

**Missing.** No breakdown, event list or funnel can be exported. Streamed
export per view, bounded by the selected period, with the same permissions as
the view.

### D8. Traffic spike and drop alerts, and a monthly report

> Amended by [ADR-126](./126-integrated-analytics-for-agents.md) D5: visitors and
> conversions per interval are an `analytics` source of metric alert rules.

**Missing.** Nothing tells the owner when traffic doubles or stops. The metric
alert evaluator and its anomaly detectors (`crates/temps-otel/src/detectors/`)
and notification routes already exist; this exposes visitors per interval as
an alertable series. The weekly digest gains a monthly option and per-project
recipients.

### D9. Search Console keywords and a Google Analytics import

**Missing.** No search-query data and no way to bring history across. Both are
integrations with an external account and matter mostly at migration time, so
they come last.

## Settled while implementing D1

- **Where the code lives.** Link and 404 detection is in
  `sdks/node/packages/analytics-core/src/AutoTracking.ts`, exported for
  reuse. The script tag, Vue and Svelte get it through `createAnalytics`;
  the React provider has its own copy of the tracker and calls the same
  functions.
- **Recorded URL.** Origin and path only. Query strings and fragments are
  dropped: download links are often pre-signed storage URLs whose query
  string is a credential, and tracking parameters would split one
  destination into many rows.
- **Precedence.** A link that is both a download and outbound (a PDF on a
  CDN) is reported once, as `file_download`. A link with the `download`
  attribute is a download whatever its extension. Only `http`/`https` links
  count.
- **Middle clicks.** The one delegated handler also receives `auxclick`, so
  a middle click (open in a new tab) counts. Right clicks do not.
- **The 404 marker.** Checked after each page view and once more one second
  later, for single-page apps that render their 404 view after the route
  change; at most one `not_found` per page view.
- **Server-side 404s.** No new query or endpoint: the report uses the
  existing API traffic aggregation (`POST /projects/{project_id}/api-analytics/query`,
  TimescaleDB and ClickHouse) with `status_code = 404` and `is_bot = false`.
  It gained one allowlisted dimension, `referrer`, for the "top referrer"
  column. The aggregation serves at most 30 days, so the card narrows a
  longer selection and says so. A server that predates `referrer` rejects
  that second query and the card lists paths without referrers.
- **Property breakdown.** The ADR assumed custom events already had
  property breakdowns; they had breakdowns over fixed columns only. D1 adds
  `GET /analytics/event-properties` (event name and one top-level property
  key, crawlers excluded, at most 100 values). It reads `events.props` on
  PostgreSQL, like the other `/analytics/event-*` endpoints. D2's property
  filters can reuse its key validation (`validate_event_property_key`).
- **Where it shows.** Three cards in the overview's Events tab, each with an
  explanation and a link to the tracker setup while empty; CLI
  `temps analytics outbound | downloads | not-found`.

## Settled while implementing D2

- **Where the code lives.** `crates/temps-analytics-funnels/src/goals/`,
  next to the funnels whose filter type (`SmartFilter`) a goal reuses. The
  table is `analytics_goals`; the API types are `AnalyticsGoal*` and the
  routes `/projects/{project_id}/analytics/goals`, because the AI chat
  already owns `list_goals` and the generated `listGoals`.
- **The shape other features read.** `AnalyticsGoal` is flat: `id`,
  `project_id`, `name`, `kind` (`event` or `page`), `event_name`,
  `event_filter` (array of `SmartFilter`), `page_path`, `revenue_property`,
  `revenue_currency`. `AnalyticsGoalService::stats(project_id, start, end,
  environment_id)` returns per goal `unique_conversions`,
  `total_conversions`, `conversion_rate` and an optional revenue total and
  average. ADR 110 experiments can store a goal id and call that.
- **Matching.** Read time, never on the ingest path, so a new goal covers
  history and costs nothing per event. An event goal matches
  `COALESCE(event_name, event_type)`, as funnel steps do. A page goal
  matches page views by `pathname`, exactly, or with `*` as the only
  wildcard. All goals of a project are counted in one scan of `events`
  (each row joins the goals it matches through a lateral `UNION ALL`);
  at most 50 goals per project bound that query. Crawlers never convert.
- **Conversion rate.** Converting visitors over distinct visitors with a
  page view in the period, the overview's visitor count. It is capped at
  100%, since a visitor can convert in the period without a page view in it.
- **Revenue.** A numeric event property and an ISO 4217 code per goal,
  event goals only. A value that is missing or not a plain decimal adds
  nothing but still counts as a conversion, so one malformed event cannot
  fail the report. Totals are returned as floating point, which is enough
  for a report and not meant for accounting.
- **"A goal is a dashboard filter like any dimension."** The overview has
  no filter that applies to every card (the context table above was wrong
  about that), so there was nothing to plug a goal into. The question the
  filter answers, "sources of the visitors who converted", is a breakdown of
  one goal instead: channel, referrer, UTM source, medium and campaign,
  page, country, device, browser, operating system, each with visitors,
  conversions, rate and revenue. Source dimensions are the visitor's first
  touch, as the visitors list's segment filters are. A filter across the
  whole overview, for goals and for every other dimension, is left for when
  the overview gets one.
- **Where it shows.** A Conversions card on the overview under the visitor
  chart, with a definition dialog (event or page, an optional property
  filter, optional revenue), edit and delete, and the breakdown. Without
  goals the card stays, explains what a conversion is, and offers to define
  one. CLI `temps analytics conversions list | create | update | delete |
  breakdown`. Writes are audit-logged (`ANALYTICS_GOAL_CREATED`,
  `_UPDATED`, `_DELETED`).

## Settled while implementing D3

- **The default for new projects.** `cookieless`, the column default since
  `m20261223_000001`. In `persistent` mode the proxy sets both cookies on the
  first page it serves, before a consent banner can ask and whether or not
  the site loads the tracker, so a project nobody configured must not be in
  it. Projects that existed before keep the mode they had: an upgrade does
  not change a running site's tracking or drop its profiles. An operator
  who wants visitors recognised across days switches the project to
  `persistent`.
- **Where the mode lives.** A column on `projects`,
  `analytics_identity_mode` (`persistent` or `cookieless`), not on
  `project_analytics_settings`. The proxy decides whether to set cookies on
  every request and must not do I/O for it; the project row is already in
  its route table, and the route-change trigger now also fires on this
  column, so a switch takes effect on the next route reload. The keyed
  ingest path, which has no route-table entry, reads the mode through a
  60-second cache that the settings endpoint clears in its own process.
  API: `GET`/`PUT /projects/{project_id}/analytics/identity`, audited as
  `ANALYTICS_IDENTITY_MODE_UPDATED`.
- **The id.** `cl_` + the first 128 bits of `SHA-256(salt, project id,
  client address, user agent)`, each part length-prefixed. The salt is 32
  random bytes per UTC day in `analytics_identity_salts`, encrypted with
  `EncryptionService`. The first event of a day on each node inserts it
  (`ON CONFLICT DO NOTHING`, so nodes agree) and deletes older days; an
  hourly sweep deletes them too when no cookieless traffic arrives.
- **Sessions.** With nothing on the device, a visitor's current session is
  held in memory: a cache of at most 50,000 visitors (about 10 MB), each
  entry expiring after 30 minutes without activity, the same window as
  `_temps_sid`. A miss looks up the visitor's last event inside the window
  once, so a restart or another node continues the session. Past the cap the
  least recently seen visitors are evicted and their next event looks the
  session up again. On ClickHouse-only event storage that lookup finds
  nothing, and a restart starts new sessions.
- **The proxy.** For a cookieless project it resolves no visitor or session,
  sets neither cookie, and expires both when a browser still sends them.
  Request logs of such a project therefore carry no visitor.
- **Ingest.** For a cookieless project the server ignores every visitor or
  session id a browser sends, cookie or payload, and derives both itself,
  so an old tracker cannot bring stored ids back. Keyed events from a
  backend are counted by the address that sent them; the docs say to send
  cookieless events from the browser.
- **New visitor rows.** Because the proxy writes none, ingest is the only
  creator of a cookieless project's visitor rows. The 120 new rows a project
  a minute that bound ids a client chooses (ADR 076) would leave every first
  visit of a spike beyond them out of the visitor counts, so on the
  project's own host the derived visitors have a budget of their own: 6,000
  new rows a project a minute, the rate the Host-resolved event ingest
  accepts writes at. One sender can still get a new derived id per request
  by changing its user agent, which that budget bounds, for Speed samples
  too. Requests with an ingest key keep the 120. A row refused by either
  budget leaves its event or sample stored without a visitor.
- **The tracker.** `cookieless: true` (`data-cookieless="true"` on the
  script tag, `<TempsAnalyticsProvider cookieless>`) writes nothing to
  `localStorage`, deletes the ids an earlier visit stored, and never starts
  session replay. It is one-way for the page's lifetime.
- **Where it shows.** A Visitor identity card under Analytics → Settings,
  with what each mode costs and the tracker snippet; a one-line note on the
  visitors, journey and replay views of a cookieless project. CLI `temps
  analytics identity show | set --mode`.
- **Left for later.** The geolocation table still stores the client
  address, under the existing IP retention policy; a cookieless project
  could store only the derived location. D4 settled that a cookieless
  project stores no user id at all (see below).

## Settled while implementing D4

- **Cookieless projects store nothing.** This replaces the "joined across
  days by `user_id`" paragraph above. Putting the same user id on each
  day's visitor is a durable link between days, which is the one thing
  cookieless mode promises not to keep. Both endpoints answer
  `cookieless_project` without writing, and the browser tracker in
  cookieless mode does not send the call. An app that wants signed-in users
  joined across days runs the project in `persistent` mode.
- **Where identity lives.** Four nullable columns on `visitor`: `user_id`,
  `identity_source` (`browser` or `server`), `identified_at`, and
  `trait_sources`, a JSON map from each `custom_data` key to who set it.
  Adding them rewrites no rows. `idx_visitor_user_id` (partial, non-null
  ids) is built `CONCURRENTLY` after boot with the other reference indexes,
  since migrations run in a transaction. Traits stay in `custom_data`.
  Visitors on other devices stay separate visitors linked by `user_id`; no
  rows are merged.
- **Browser path.** `POST /api/_temps/identify` resolves the visitor
  exactly as events do (the proxy's cookie on a Temps-served site; the
  tracker's stored id only on a keyed request), so a page can label only
  itself. It is bounded at 600 visitor-changing writes per project per
  minute per process and is not audited: it is end-user traffic, like
  events. `POST /api/_temps/reset` answers with both tracking cookies
  expired; the tracker also drops its stored ids and its memo of the last
  identify. The tracker waits for the page view in flight, since a first
  visit's visitor only exists after its first event.
- **Server path.** `PUT /projects/{project_id}/analytics/visitors/{visitor_id}/identify`,
  and `PUT /analytics/visitors/{visitor_id}/identify`, which takes the
  project from a deployment token so a deployed app needs no project id.
  Tokens follow the enrichment rules unchanged: `visitors:enrich`, sealed
  `enc_` ids only, own project, 32 keys and 8 KB, and the same 300-per-minute
  write budget. Every change is audited as `VISITOR_IDENTIFIED` with trait
  key names only; neither the user id nor any value is recorded. The Node
  SDK's `analytics.identify(request, { userId, traits })` reads the
  `_temps_visitor_id` cookie and the injected `TEMPS_API_URL` and
  `TEMPS_API_TOKEN`.
- **Trust.** The browser cannot replace a user id the server set, cannot
  overwrite a trait the server set, and repeating the server's own id keeps
  it marked `server`. Enrichment through a deployment token or the console
  marks its keys `server` as well. A `null` trait removes the key and its
  mark. The per-project setting `accept_browser_identify`
  (`project_analytics_settings`, default `true`) refuses browser identify
  altogether with `browser_identify_refused`; changing it is audited as
  `ANALYTICS_BROWSER_IDENTIFY_UPDATED`, separately from the mode.
- **`getVisitorId()`.** Exported by the tracker; it returns the id the
  tracker stored, without creating one. Deployment tokens do not accept that
  raw id, so it is for a backend calling with an API key; on Temps the Node
  helper needs no id from the page.
- **Where it shows.** An "Identify signed-in users" card under Analytics →
  Settings with the browser setting and snippets; the visitor page shows
  the user id with "Verified by backend" or "Claimed by browser", where each
  trait came from, and a link to the same user on other devices; the
  visitors list shows the user id and filters on `filter_user_id`. CLI:
  `temps analytics identify <visitor> --user-id`, and `temps analytics
  identity set --browser-identify accept|refuse`.
- **Left for later.** The same server helper in other languages (ADR 110
  D9). Server identify for a site Temps does not serve, where there is no
  sealed cookie for a deployment token to pass.

## Not doing

- **A sub-kilobyte script as a goal in itself.** D1 adds a listener to the
  tracker. The script stays small by keeping session replay and web vitals in
  the separate `auto-full` build, not by leaving features out.
- **Removing persistent identity.** Visitor profiles and session replay depend
  on it. Cookieless is a choice per project, not a replacement.

## Open questions

- Whether browser-origin identity (D4) should be accepted by default. It is
  what makes `identify()` a one-line integration, and it lets a visitor claim
  any user id for their own profile. Implemented as accepted by default, with
  `accept_browser_identify` to refuse it per project; awaiting confirmation.
- Whether D6 should allow embedding in an iframe, which changes the framing
  headers the public route sends.
