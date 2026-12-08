<!--
SPDX-FileCopyrightText: 2024-2026 Temps Contributors
SPDX-License-Identifier: MIT OR Apache-2.0
-->

# ADR-126: Analytics that join Temps' own signals, as an API agents can use

**Status:** Proposed — 2026-12-06
**Date:** 2026-12-06

**Amends:** [ADR-109](./109-web-analytics-gaps-against-plausible.md) D5 (the person view and deletion) and D8 (traffic alerts)
**Amends:** [ADR-110](./110-product-analytics-gaps-against-posthog.md) D2 (experiments gain safety checks and an automatic stop)

Related: ADR-012 (ClickHouse analytics backend), ADR-087 (autofix incidents,
numbered 054 before the renumbering), ADR-108 (log alerts, whose series
source this reuses), ADR-111 (error tracking).

## Context

ADR-109 and ADR-110 measure Temps against standalone analytics products and
list what is missing. That framing undersells the one thing a standalone tool
cannot do. Temps runs the deploys, the backend, error tracking, traces,
revenue, feature flags, session replay, email and the AI gateway of the same
app, and most of the joins are already in the data:

- analytics `events` carry `deployment_id`;
- `error_events`, `session_replay_sessions` and `proxy_logs` carry the
  analytics `visitor_id`;
- `proxy_logs`, `error_events` and `revenue_events` share a `trace_id`
  (`m20260502_000001_add_observe_correlation`);
- `flag_exposure` events record which variant a visitor saw (ADR-110 D3);
- visitors carry the app's own `user_id` and traits (ADR-109 D4).

The questions people actually ask ("did yesterday's deploy hurt signups?",
"which error costs us paying customers?", "why did conversions drop?") are
joins across those signals. Today each lives on its own screen and nothing
answers the question directly.

The audience is as much an AI agent as a person. An agent cannot click
through five screens; it needs one endpoint per question, with a typed
answer, a stable operation id, a description that says what it answers, and
a statement of what is missing when the answer is incomplete.

## Decision

### D1. One crate, API only, read through the existing services

The features live in a new crate, `temps-insights` (observability layer). It
depends on the analytics, funnels, flags, revenue and alarm crates and reads
error tracking only through its entities. Nothing depends on it except the
binary, so it can join everything without creating a cycle.

No console UI in this round. Every endpoint is built for an agent first:

- an explicit `operation_id`, a summary, and a description that says what
  the endpoint answers, its main parameters and an example;
- typed DTOs only, every list paginated (default 20, max 100), dates ISO 8601
  with `Z`, every time window bounded;
- read endpoints on the assistant's read allowlist once their response is
  checked for secrets; writes on the write (propose, then confirm) list;
- a capability endpoint, `GET /projects/{project_id}/insights/capabilities`,
  that says per feature whether it can answer (`configured`, `reason`,
  `setup_path`) and which answers this installation's storage cannot give.
  `setup_path` is a web console route that fixes what is missing
  (`/projects/{slug}/analytics` for goals, `/projects/{slug}/revenue`,
  `/projects/{slug}/analytics/settings` for the identity mode,
  `/settings/ai-providers`), never an API path; a `Not Configured` (422)
  problem carries the same route as a `setup_path` member. A cookieless
  project reports persons, person conversions and revenue, experiments and
  retention as not available, with the identity setting as the fix.

### D2. Where each query runs

ADR-012 keeps PostgreSQL as the system of record: every event is written
there, ClickHouse is a derived replica for reads. These features follow its
routing table strictly:

| Query | Runs on | Why |
|---|---|---|
| Aggregates over `events` only (visitors per bucket, bounce, retention, device shares, channel shifts) | the `AnalyticsEvents` trait: Timescale and ClickHouse implementations, with a parity test | The same answer on either backend |
| Joins of events with operational rows (visitors, persons, errors, replays, revenue, flags, emails, AI usage, deployments, alarms) | PostgreSQL | ADR-012: "counts joined to OLTP entities → PG"; every event is there |
| Request volume, error rate, p95 latency per window | `ApiTrafficService` | Already storage-neutral over the selected request-log backend |
| Request latency **per visitor** (funnel drop-off, experiment safety checks) | `proxy_logs` on PostgreSQL | When request logs are stored in ClickHouse the section answers `not_supported_on_backend` instead of an empty number, and the capability endpoint lists it |

Conversion goals keep ADR-109 D2's rule: matched at read time over
PostgreSQL `events`. The goal condition builder becomes public so these
features reuse the exact matching the Conversions card uses.

### D3. A person, resolved at query time (amends ADR-109 D5)

- **A person is a `user_id` within a project.** Every visitor row that
  carries it belongs to the person; nothing is merged or rewritten. A visitor
  without a `user_id` is its own person, addressed by visitor id.
- **Undo.** `POST /projects/{project_id}/analytics/persons/unlink` clears the
  `user_id` of one visitor (audited as `ANALYTICS_PERSON_UNLINKED`), so a
  wrong `identify` is undone by detaching that visitor. The next server
  identify can set it again.
- **Search.** By `user_id` (exact or prefix), and by a fixed set of traits:
  `email` (case-insensitive) and `customer_ref` through indexes
  (`idx_visitor_project_email`, `idx_visitor_project_customer_ref`, built
  `CONCURRENTLY` after boot with the other deferred indexes), and `name` and
  `plan` (substring) among the project's identified visitors. The set stays
  small and fixed: an arbitrary trait would need an arbitrary index. A
  search reads the 5,000 most recently seen matching visitors (ties by id),
  so a query reads the same visitors on every page, and says `truncated`
  when more matched.
- **Timeline.** One time-ordered, cursor-paginated list of what happened to
  the person: session starts and page views (each labelled with the device,
  browser and visitor they came from), custom events, conversions (the goals
  each event matched), error events, replay references, email sends and
  opens, survey responses, revenue events and flag evaluations. Each source
  is read with `LIMIT page_size + 1` past the cursor and the sources are
  merged in memory, so a page costs at most eleven bounded queries whatever
  the person's history. The window is at most 366 days. A first-touch
  summary (the first visitor's `first_*` attribution, the first conversion,
  and the time between them) heads the response. Called by the assistant,
  the timeline leaves out revenue events and lists them as unavailable: the
  revenue tools on the assistant's allowlist show totals only, and one
  person's payments would be a wider class of data than any of them.
- **Cross-signal links.** Errors, replays and survey answers join by
  `visitor_id`. Emails join by the person's `email` trait against the
  recipients. Revenue joins by the `customer_ref` trait against
  `revenue_events.customer_ref`: the trace id would also link them, but only
  while request logs are in PostgreSQL, and one rule for every installation
  is easier to explain than two. The capability endpoint says how to set the
  trait.
- **Deletion.** `POST /projects/{project_id}/analytics/persons/deletions`
  queues a job that removes everything recorded about the person. A request
  by `visitor_id` for a visitor that carries a `user_id` deletes the whole
  person, every device. Per batch of their visitors, in one transaction:
  - **deleted:** the visitors; their events and replays; their error events,
    whole (the payload holds user context, headers and breadcrumbs, so
    clearing the visitor link alone kept personal data); their request logs
    (`proxy_logs`, linked by visitor or by one of their sessions, and the
    legacy `request_logs`); their request sessions (IP address, user agent,
    referrer); their web-vitals samples; and the sent emails addressed only
    to their `email` trait, with those emails' opens and clicks;
  - **redacted:** sent emails also addressed to others lose the person's
    address and the person's opens and clicks, and stay for the others.
    An error group opened by one of their events took its title and
    message from it, and an app's message can name the person: the group
    is kept (status, assignee, issue links) and re-titled from its earliest
    remaining event, or left with only the error type when none remains;
    its similarity embedding, computed from the message, is cleared. The
    error alerts that repeated the old title are deleted: in-app
    notifications, found by the group's ID in their metadata (`group_id`,
    or the group in the deep link of one written before the ID was
    recorded) or the project's current slug, so a slug change since the
    alert does not hide them; and the alarms, by project and group. All
    three are counted on the job (`error_groups_redacted`,
    `notifications_deleted`, `alarms_deleted`);
  - **anonymised, kept:** revenue records of their `customer_ref` trait, and
    renewals of the same subscriptions, keep amount, currency, time, product
    and event type, because accounting rules may require keeping a record of
    a payment; the customer and subscription references, the trace id and
    the provider's raw payload are removed, so nothing left identifies the
    person. The provider's current-state rows for them
    (`revenue_subscriptions_state`, `revenue_customers_state`) are deleted:
    they are derived state, not records, revenue over time is rebuilt from
    the kept events, and a row kept under a placeholder would go on counting
    in live totals and be duplicated by the provider's next event for that
    subscription, which instead starts a fresh row. AI usage rows keep tokens and cost and lose the
    `user:<user id>` tag.
  - **ClickHouse:** the person's `events` and `proxy_logs` rows are deleted
    there too, request logs by visitor and by the person's request sessions
    (a log can carry only the session), whose ids are kept on the job
    (`replica_sessions_pending`) since PostgreSQL deletes the sessions in
    the same batch. Request logs in ClickHouse have no foreign key, so nothing
    clears their visitor link on its own: without the purge they would keep
    the person's IP address, user agent and paths. The ClickHouse `sessions`
    table was dropped unused (analytics migration 0005), so there is nothing
    to purge there.
  - **Indexes:** error events are found through
    `idx_error_events_project_visitor_timestamp` (`project_id, visitor_id,
    timestamp DESC`), request sessions and web-vitals samples through
    their `visitor_id` indexes. They are built after boot like the other
    reference indexes (`temps-schema` maintenance), the hypertable one
    chunk per transaction, since a migration's `CREATE INDEX` would stop
    ingestion for the whole build. Compressed chunks are read by their
    `project_id` segment, not the index.
  - **Not covered:** records that never name the visitor, a session of
    theirs, their email or customer reference, or their user id (an error
    reported by a backend SDK without the visitor link, an email to an
    address the app never set as the trait, an error group opened by
    another visitor whose message names the person), and copies of an
    error alert already delivered by email, Slack or a webhook, which
    cannot be recalled. An in-app notification written before alerts
    recorded the group's ID, with no deep link (no external URL was
    configured), whose project's slug has changed since, has nothing left
    that ties it to the group and stays.

  Each count is reported on the job. Request logs are matched from one day
  before the visitor was first seen, which bounds the scan of a high-volume
  table; the proxy writes them at request time, after the visitor exists.
  It needs its own permission,
  `analytics_persons:delete` (admins), is audited, and through the assistant
  always needs the owner's confirmation of the card
  (`HUMAN_CONSENT_OPERATIONS`). The job row keeps a SHA-256 of the user id,
  never the id itself, and a status, counts and the last error. A worker
  leases one job at a time, deletes in committed batches, and resumes after
  a restart. Every write a worker makes is fenced on its claim (the
  `attempts` value the claim returned) and renews the ten-minute lease, so a
  long ClickHouse purge keeps the job, and a worker whose lease ran out and
  whose job another resumed rolls back and records nothing. Each batch locks its visitor rows before deleting their events,
  so an event ingested mid-delete is either deleted or refused by the
  foreign key; the ClickHouse purge runs after the commit, outside the
  delivery fence, and what it still owes is recorded on the job in the same
  commit and purged first on the next pass. A batch over TimescaleDB's
  decompression limit is halved, and a single visitor over it is deleted
  with the limit lifted, since a data-subject deletion skips nobody. A
  failed pass returns to `pending` with a `retry_after` that doubles from
  30 seconds to one hour; the fifth failure marks the job `failed`.

### D4. One impact service

`ImpactService::compare(project, change, metric, window)` answers "did this
change move this metric?" for any pair:

- **Change events:** a deployment (its `ready_at`, or `created_at`), a flag
  change (from the audit log), an alarm or incident window.
- **Metrics:** visitors, conversion on a goal, bounce rate, request error
  rate, p95 latency, revenue.
- **Windows:** the after window runs from the change for the requested
  length (default 24 h, at most 7 days), cut at now. Ratios (conversion,
  bounce, error rate) and p95 compare it with the same length right before
  the change.
- **Counts and amounts (visitors, revenue)** compare the after window with
  the same clock hours on up to five earlier days (for windows over a day,
  earlier spans of the window's own length in whole days), left out before
  the project existed. A before window of a different length or time of
  day would mislead: five hours after a midnight deploy against the full
  day before always looks like a drop, and distinct visitors do not add up
  across hours. The interval is a 95% prediction interval (Student t on the
  earlier periods), whose variance is the periods' own spread, so
  day-to-day variation is part of it, never below Poisson noise (the count,
  or for revenue the sum of squared payments). It needs three earlier
  periods; the response lists them under `baseline`.
- **Answer:** baseline, after value, absolute and relative change, a 95%
  interval on the difference where one exists (normal approximation for
  proportions, `seasonal_baseline` for counts and amounts), and a verdict:
  `not_enough_data`, `no_significant_change`, `improved` or `regressed`,
  read in the metric's own direction (fewer errors is an improvement).
- **Minimum data:** at least 30 visitors, sessions, requests or payments in
  each window (for counts and amounts, on average over the earlier
  periods, so an outage that empties the after window is still judged) and
  one hour of after window. Below that the verdict is `not_enough_data` and
  says what is missing.
- p95 latency has no interval: the request-log service returns per-bucket
  percentiles, and the window value is their request-weighted mean. The
  response says it is an approximation, and the verdict moves only on a
  relative change of 20% or more.
- Request counts come through the request-log service behind a small
  `RequestTraffic` trait, so they follow the request logs to ClickHouse
  when they live there (D2).

Built on it: deploy impact per deployment and a paginated list of recent
deployments with their impact.

### D5. Analytics series in metric alerts (amends ADR-109 D8)

A metric alert rule gains a third source, `analytics`, next to `metric` and
`logs` (ADR-108), with `analytics_series` = `visitors` or `conversions` and,
for conversions, `analytics_goal_id` (cascading on delete, like a log
rule's saved search). Windows run from 5 minutes to one day, and a rule
takes no labels, breakdowns or per-series alerting. The evaluator reaches the series
through a `temps_core::analytics_series::AnalyticsSeriesSource` trait that
`temps-insights` registers, as the log aggregator does for logs. The OTel
plugin registers before insights, so it hands both sources to its evaluator
in its initialization phase, after every plugin has registered, and marks
the `AnalyticsAlertWiring` service insights registered; until it is marked,
the capability endpoint reports `analytics_alerts` as not configured rather
than ready. Static
thresholds and the anomaly detector both work: the anomaly baseline is the
same series over its lookback, bucketed by the rule window and capped at
2,016 buckets, and only buckets that end before the scored window feed the
band. Firing goes
through `AlarmService`, so the existing notification routes deliver it. One
bounded query per rule per tick, never on ingest.

### D6. Funnel drop-off, errors by impact, incident impact

- **Drop-off.** For a funnel step, the sessions that reached it are split
  into those that reached the next step and those that did not, over a
  bounded period (at most 90 days) and a sample of at most 2,000 sessions
  per side. The two groups are compared on the top error groups they hit,
  the latency of their requests, the share on each browser and device, and
  the replay sessions available (ids only). Steps are matched by the funnels
  crate's own SQL, which it exposes for this. An error or replay belongs to
  a session when it falls between the session's first event and five
  minutes after its last. Latency reads PostgreSQL request logs; when
  ClickHouse holds them the section is reported unavailable.
- **Errors by impact.** Per error group: affected visitors, identified
  persons, paying customers (an active subscription under their
  `customer_ref`), and revenue at risk (their monthly recurring revenue plus
  the goal revenue they produced in the window). Ranked by paying customers,
  then persons, then visitors. Plus, per page, LCP against conversion rate.
  *Implemented:* the window defaults to 7 days (at most 90); "paying" means a
  subscription `active` or `past_due`; recurring revenue is summed per
  currency in minor units and goal revenue per goal currency for at most 10
  revenue goals, both only for the page returned. Error events without a
  visitor are counted separately rather than ranked. For page speed, each
  visitor's slowest LCP on a page puts them on the fast (at most 2,500 ms)
  or slow side, a conversion counts when it comes after that visitor's first
  measured load, and a verdict needs 30 visitors per side. Both read
  PostgreSQL only (error events, Web Vitals and, for goal revenue, the
  events table PostgreSQL always holds).
- **Incident impact.** For an alarm, an uptime incident or an explicit
  window: visitors, conversions and revenue during the window against the
  same weekday and hour of the previous four weeks.
  *Implemented:* `GET /projects/{project_id}/insights/incident-impact`
  (`get_incident_impact`, `analytics:read`). An alarm runs from when it
  fired until it resolved, an uptime incident from its start until it
  resolved, both cut at now while open; any window must be 5 minutes to 7
  days, so it never overlaps its own baseline. Each earlier week is the same
  UTC hours shifted by whole weeks, leaving out weeks that begin before the
  project was created. Per metric the response gives the value during the
  incident, each earlier week, their mean and range, and the shortfall
  against the mean. The verdict is deterministic: below or above normal
  means outside the range of every earlier week, and it needs 2 earlier
  weeks averaging at least 30 visitors, 5 converted visitors or 3 payments.
  Visitors are read through `AnalyticsEvents` (both backends); conversions
  and revenue read PostgreSQL, like the impact service. Revenue is per
  currency, at most three, in one query over all five windows.

### D7. Experiments with safety checks (amends ADR-110 D2)

- **Shape.** An experiment links one flag with at least two variants, a
  control variant, a primary metric (a conversion goal or a funnel), up to
  five secondary goals, and a start and end. States: `draft`, `running`,
  `stopped`, `completed`.
- **Exposure.** Starting an experiment raises its flag's
  `exposure_sample_rate` to the experiment's rate (the previous rate is kept
  and restored when it stops); every other flag keeps its own setting. On
  ingest, a `flag_exposure` event for a flag in a running experiment is
  offered to a bounded channel (`try_send`, 10,000 entries); a full channel
  drops the exposure and counts it. A background writer inserts first
  exposures per visitor (`ON CONFLICT DO NOTHING`), so a visitor is assigned
  to the variant they saw first. The running-experiment lookup is an
  in-memory `ArcSwap` map refreshed on every experiment write, so a
  non-experiment event pays one hash lookup.
- **Results.** Per variant: exposed visitors, converters, conversion rate
  with a 95% Wilson interval, and the probability that each variant is best
  under a Beta(1, 1) prior with a beta-binomial posterior (one method,
  computed by deterministic numerical integration, no sampling). "Enough
  data" means at least 100 exposed visitors and 10 conversions per variant.
  The reported `rate_lower`/`rate_upper` is the frequentist 95% Wilson score
  interval, not a credible interval: it is closed-form, well behaved at 0
  and 1, and within a fraction of a point of the Beta(1, 1) posterior's
  equal-tailed interval at the sample sizes "enough data" requires. The
  Bayesian posterior is used where a probability is reported
  (`probability_best`); the two are labelled separately in the API.
- **Safety checks.** Per variant: error rate (exposed visitors with an error
  event after exposure, over exposed visitors), p95 latency of their requests
  (`not_supported_on_backend` with ClickHouse request logs) and AI gateway
  cost per exposed person. A breach is a treatment variant worse than control
  by more than the project's threshold, with enough data on both sides.
- **Automatic stop.** Per project, `experiment_safety_settings` holds whether
  to stop automatically and the thresholds. A checker runs every five
  minutes over running experiments. On a breach with automatic stop on, it
  makes the flag serve the control variant in every environment (rules
  replaced by none and the environment value set to the control's value,
  through `FlagService`, with the replaced rules kept on the experiment so
  they can be restored), marks the experiment `stopped` with the reason,
  writes an audit entry and sends a notification through the configured
  channels. With automatic stop off it only notifies.
- *Implemented:* the ingest hook is `temps_core::flag_exposure`; the events
  service offers each stored `flag_exposure` event of a person (not a bot)
  to the recorder, which ignores flags in no running experiment without
  allocating. The writer batches 500 rows or one second. Exposures dropped
  on a full queue, lost in a batch that failed to insert, or stored without
  a visitor for a flag a running experiment measures (nobody to attribute
  them to) are counted per process and reported in every experiment's
  results. The safety
  checker runs every five minutes in one process at a time (it holds a
  PostgreSQL advisory lock for the tick, `pg_try_advisory_xact_lock`, and a
  process that cannot take it skips the tick; every process still reloads
  its running experiments each tick, so its recorder sees experiments
  started through another server), and takes at most 200
  running experiments per tick, least recently checked first
  (`safety_checked_at`), so every one is reached however many run. A stop
  claims the experiment (`stopping`) and records what it set out to do
  (`stop_outcome`, `stop_reason`, `stop_serve_control`) and what ended
  it (`stop_source`: `user` with `stopped_by`, `safety_check` or
  `planned_end`, which the experiment response shows); one that fails
  part way releases its claim, and each tick first finishes such stops
  (released, or claimed more than five minutes ago) as recorded, with an
  `EXPERIMENT_STOP_RESUMED` audit entry and a notification. Update and
  delete write only while the experiment is still a draft (or, for
  delete, not running), so a start between the check and the write wins. "Enough data" for a safety breach is the project's
  `min_exposed_per_variant` (default and lowest 100) on both sides. An
  error-rate breach also needs at least 5 visitors with an error on the
  treatment and the lower bound of Newcombe's hybrid score interval of the
  difference (built from the two Wilson intervals) above zero; a Wald
  interval is far too narrow at small counts. A latency breach needs 500
  requests per side and the treatment's p95 interval to lie wholly above
  the control's interval raised by the threshold, each interval bounded by
  the order statistics of a 95% binomial interval on the 95th percentile's
  rank, so two samples of the same latency do not breach by chance. Without automatic stop a breach is
  notified once per experiment (`breach_notified_at`). A manual stop may
  serve the control too (`serve_control`). Experiment writes need
  `flags:write` (`flags:delete` to delete) because they change the flag;
  reads need `analytics:read`, except the flag rules a stop replaced
  (`replaced_rules`), which are the flag's targeting and come back `null`
  without `flags:read`, in write responses too. The AI cost check is reported unavailable,
  pointing at the cost per person of D8; comparing it per variant needs its
  own threshold column and is left for later. A funnel as the
  primary metric counts a visitor who completed it in a session that
  began after their exposure.

### D8. Cost per customer

AI gateway cost is attributed to a person when the app tags the call
`user:<user_id>` (`x-tags` header). The report gives cost per person, per
paying person, and per value of a plan trait (default `plan`), plus the cost
it could not attribute. Compute and resource cost is not included: Temps
records container metrics, not per-workload cost, and the response says so.
*Implemented:* `GET /projects/{project_id}/insights/ai-cost/customers`
(`list_ai_cost_by_customer`, `analytics:read`), over a window of 30 days by
default and at most 90. A request belongs to a person when its first
`user:` tag names a user id some visitor of the project is identified with;
cost tagged with an unknown user id, or untagged, is reported as
unattributed and never spread. A person's plan is the plan trait of their
most recently seen visitor (the trait name is letters, digits and
underscores); "paying" means an `active` or `past_due` subscription under
their `customer_ref` trait, as in D6. Requests whose model has no known
price are counted but add no cost. Cost as a share of recurring revenue is
given only for a person paying in US dollars, the gateway's currency, with
the window's cost scaled to 30 days. The `plan` filter narrows the person
list; the per-plan and paying totals always cover every attributed person.
The usage table lives in PostgreSQL on every backend.

### D9. "What changed"

`GET /projects/{project_id}/insights/what-changed?metric=…&start=…&end=…`
compares the window with the window before it and returns candidate causes,
ranked by a deterministic score, each with evidence and the API path of the
resource: deployments in or just before the window (with their impact on the
metric), flag changes, new and regressed error groups, latency shifts per
route, traffic shifts per channel, and uptime incidents. No model call. This
is the first endpoint an agent calls for "why did signups drop yesterday?".

*Implemented:* `explain_what_changed`, `analytics:read`. The window is 1
hour to 7 days (default the last 24 hours) and the previous window has the
same length. The headline is an impact comparison of the two windows
(visitors and revenue compare the two totals directly, `poisson_difference`,
not the same hours of earlier days), and
its verdict gives the metric's direction. Candidates:
- deployments, flag changes and experiment starts and stops in the window,
  or up to a quarter of it (at most 6 hours) before it. The eight most
  recent get their own before/after impact on the metric, over windows of
  the window's length capped at 24 hours;
- uptime incidents overlapping the window;
- error groups that are new or fire more than in the previous window;
- routes whose mean latency moved by 20% or error rate by 2 points, with
  100 requests on both sides (from the API traffic top routes, so either
  storage backend);
- channels whose visitors moved by 20%, with 30 visitors on one side
  (through `AnalyticsEvents`).

Each source reads at most 10 rows. `score = relevance x strength x
alignment`, all three in [0, 1]:
- relevance is a fixed table of kind against metric;
- strength is the change's own verdict, the share of the shift, or the
  incident's severity and overlap;
- alignment is 1 when the cause moved the metric's way, 0.2 when it moved
  against it, and 0.5 when the direction is unknown.

Ties are broken by kind and id. A source that fails to load is listed as
unavailable; it does not fail the call. Request paths are written by
whoever sends the request, so for an assistant call a route is named by
its method and a stable hash, never by its path.

### D10. Retention, saved insights, CSV export

- **Retention** (ADR-110 D4 item 1): of the visitors whose first X fell in a
  week, the share that did Y in each following week, at most 12 cohorts and
  12 periods. It can split each cohort by an operational signal: hit an error
  in the first session, or saw a given flag variant. It is a method on the
  `AnalyticsEvents` trait with both implementations. A cookieless project
  gets `retention_unavailable_cookieless`, since a visitor there lasts a day.
  *Implemented:* `get_retention` (`analytics:read`) over
  `AnalyticsEvents::query_retention`, with a Timescale and a ClickHouse
  implementation checked against one seed. Weeks start Monday 00:00 UTC. A
  visitor's cohort is the week of their first start event within the
  cohort weeks, so a visitor active before the first week joins the first
  cohort; reading all history for a "first ever" event would be unbounded.
  Period 0 is the cohort's own week, and a period is returned once its week
  has started, flagged incomplete until it ends. The flag split uses the
  variant in the visitor's first `flag_exposure` of that flag; visitors
  never exposed form their own row. The error split reads `error_events`,
  which only PostgreSQL holds, so on ClickHouse events it is
  `not_supported_on_backend`. A cookieless project gets 422 with type
  `https://temps.sh/probs/retention-unavailable-cookieless`. A split joins
  each cohort visitor to their exposures or errors, so it reads at most
  50,000 cohort visitors: past that, a sample ordered by a multiplicative
  hash of the visitor id that both backends compute identically, so the
  same visitors are read on every call and on either backend. The response
  says `sampled: true` and `visitors_total` counts every cohort visitor.
- **Saved insights:** a name and a typed query definition (retention,
  impact, what-changed, funnel drop-off, breakdown), per project, API only.
  *Implemented:* `list_saved_insights`, `get_saved_insight`
  (`analytics:read`), `create_saved_insight`, `update_saved_insight`,
  `delete_saved_insight` (`analytics:write`, deployment tokens refused,
  audit-logged as `SAVED_INSIGHT_*`). The definition is tagged by `kind` and
  refuses unknown fields; its parameters are checked against the limits of
  the endpoint that answers it, its references (funnel, goal, change) when it
  runs. Windows are relative (`window_days`, `window_hours`), and each
  response carries `run_operation_id` and `run_path`, that endpoint's GET
  path with the window resolved to the time of the response. Results are
  never stored. Names are unique per project; a project keeps at most 500,
  counted and inserted under a per-project advisory lock so concurrent
  creates cannot pass the cap.
- **CSV export:** breakdowns, event lists and funnels, streamed in pages of
  5,000 rows, bounded by a period of at most 366 days and at most 1,000,000
  rows, with the permission of the view it exports.
  *Implemented:* `export_events_csv`, `export_breakdown_csv` and
  `export_funnel_csv` (`analytics:read`, deployment tokens refused). Events
  come from a new `AnalyticsEvents::query_event_page` with a Timescale and
  a ClickHouse implementation checked against one seed: pages of 5,000 in
  `(timestamp, id)` order, each resumed strictly after the last row, so
  events sharing a timestamp are neither skipped nor repeated. The first
  page is read before the response starts, so a bad request or an
  unreachable store is a Problem; a later failure ends the body early. The
  next page is read only once the client has taken the previous one, so
  memory holds one page and a slow reader slows only its own export. Two
  event exports run at once per server; a third gets 429. A client that
  takes no chunk for 60 seconds without disconnecting, or an export running
  over 30 minutes, is cut off by a watchdog that frees the slot at once (the
  body then ends with an error); a disconnect frees it when the stream is
  dropped. Time spent reading a page from storage does not count as the
  client's stall. Before streaming, the matching events are counted up to
  `max_rows + 1` (`AnalyticsEvents::count_event_pages`, both backends), so
  an export `max_rows` cuts short says so: `X-Temps-Export-Truncated: true`
  and a last row whose first cell starts with `#truncated` and names the
  `start` and `after_id` to resume with. Query strings, full URLs and user
  agents are not exported, and text a spreadsheet would run as a formula
  (leading `=`, `+`, `-`, `@`, tab, carriage return or line feed) is
  prefixed with `'`. Breakdowns (at most 100 values)
  and funnels are written in one chunk; a funnel is checked to belong to
  the project before its metrics are read. The exports are not offered to
  the assistant.

### D11. What stays out

The SQL editor or any raw SQL endpoint over events, shared or public
dashboards, autocapture and heatmaps, replay network capture, mobile and
server SDKs, Search Console and analytics imports, and every console UI.

## Footprint

Every endpoint is bounded by window (at most 366 days, most at 90 or less),
by sample (at most 2,000 sessions per side for drop-off, 50,000 visitors in
a retention split), and by page. Cross-signal joins are single statements,
not per-row lookups. The only work on the ingest path is one map lookup per
`flag_exposure` event and a `try_send`; drops are counted. The background
loops (deletion worker, safety checker, exposure writer) each hold at most
one database connection at a time, except the safety checker, which also
keeps the idle connection that holds its leader lock for the tick.

## Consequences

- An agent can answer "what happened and why" with a handful of typed calls.
- A second place now reads analytics events directly from PostgreSQL. That
  is ADR-012's own routing for joins, and the capability endpoint is where an
  operator sees which answers their storage choice limits.
- Experiments write to flags on their own when automatic stop is on. That is
  a production change without a human, so it is off by default, audited, and
  notified, and the replaced rules are kept.
