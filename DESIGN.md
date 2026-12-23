# Temps console design standard

This is the authoritative UI reference for existing contributions to
`web/src`. Use the existing shadcn/ui components, Tailwind semantic tokens,
and shared layouts. The separate "operator ink" prototype app has been
retired; it is not an alternative design direction and never was one worth
resurrecting.

`web/packages/ds` (`@temps-sdk/ds`) is a real, maintained package — the
codification of these same conventions into reusable page/record/list/
settings templates, built on `@temps-sdk/ui`. See its
`docs/design-system-handoff.md` and `docs/RULES.md`. It is not yet a mandate
to migrate `web/src` screen by screen — that migration is tracked as numbered
follow-ups in the handoff doc, not assumed to have happened. New work that
fits one of its templates should use it; retrofitting an existing screen is a
deliberate, separate decision, not an incidental side effect of an unrelated
change.

The product should feel like one application: consistent page width, compact
resource lists, predictable controls, and useful states when data is absent.
These rules describe the target standard, not a claim that every old screen
already follows it. When changing a screen, bring its affected layout and states
into line. Do not copy a legacy inconsistency into new code.

### Resource first, optional configuration second

A resource page must lead with its resource list, empty state, and primary add
action. On project Domains, show domains first. Keep optional DNS/CDN defaults
and managed delivery in a secondary, initially collapsed section below the
domains. Provider configuration must not displace the page’s primary task.

### One surface per section

Avoid nested cards and bordered panels. A section may have one card or one
bordered choice group, but do not put another card inside it. Use spacing,
dividers, headings, and flat rows to separate content within a section. For
provider alternatives, use buttons or a segmented choice group instead of
three cards inside a larger settings card. Apply this rule to loading, empty,
and error states as well as populated content.

## 1. Page layout: two widths, one padding owner

Settings read badly when stretched; tables, charts and logs read badly when
squeezed. The page shell picks one of two widths per route.

| Width | About | For |
|---|---|---|
| `form` | 1024px (`max-w-5xl`) | Settings and other forms: Configure pages that are forms, environment settings |
| `full` | the whole content area, inside the gutters | Everything else: overview, deployments, environments, errors, analytics, monitoring, logs, traces, session replay, environment variables, secrets, tokens, scans |

**The pages of one entity share one column.** Going from a service's
Deployments to its Settings must not move or resize the header and the tabs.
So inside an entity (a service, a project, any record with several pages) the
shell is `full` on every page, and `form` only keeps the *body* of a form page
to the form measure, starting at the same left edge as the tabs above it;
nothing is re-centred. A centred `form` column (`mx-auto`, header included) is
for an area whose every page is a form, where there is nothing to jump from.

A `full` page starts at the same left edge as the project/environment bar
above it, so lists and dashboards line up with the header instead of floating
in a narrower column.

- Use [PageContainer and PageHeader](web/src/components/layout/PageContainer.tsx).
  `PageContainer` takes `width="form" | "full"` (default `full`).
- The route shell owns the width and the gutters (`px-4 py-6 sm:px-6 lg:px-8`),
  not the page. In a service each section declares in
  `web/src/lib/project-navigation.ts` whether its pages are forms, a tab can
  override it, and the shell (`ProjectSectionChrome`) keeps a form's body to
  the form measure inside the one `full` column. Pages do not add their own
  `max-w-*`, `container` or `mx-auto` wrappers, so the width is decided in one
  place.
- The page header and section tabs sit inside the same column as the content,
  so the title, tabs and body share one left edge. App chrome above the page
  (the project/environment bar) stays full width so it does not move as you
  switch pages, and uses the same horizontal gutters as `PageContainer`, so
  its left and right edges line up with the page below.
- Settings routes inherit the container from their parent layout. Their root
  should be `w-full min-w-0 space-y-6`, not another `PageContainer`. A page
  template (`Ledger`, `CardGrid`, `Detail`) rendered inside a shell that
  already has one adds no second gutter: only the outermost `PageContainer`
  pads. Never put `p-4`/`p-6` on a page's root either; the shell owns it.
- Use `PageHeader` for every page title, never a hand-rolled `h1`/`h2`. When
  a section's tab strip already names the page (the "Metrics" tab on the
  Metrics page), the title stays for screen readers only and the description
  and actions keep their place.
- **One row of tabs per page, never two.** A strip stacked under another (a
  row of views, a row of their pages below it, a third below that) is
  forbidden: it reads as two navigations, costs a third of a phone screen and
  each row is cut off at a different place.
  - What would be the upper row is navigation and belongs in the sidebar. A
    service's views (Deployments, Logs, Errors, Settings) are listed under
    the service in the tree, at every width; on a phone the tree is a drawer,
    and a button that names the view shown opens it (`ViewMenuButton`).
    Folded to icons, the sidebar shows one icon per view.
  - What would be a lower row is a menu. A tab that holds several pages
    opens a menu of them and, while one of them is shown, says which beside
    its own title (`PageTab.pages`).
  - Every tab of the row leads with its icon, at every width, and so does
    every entry of a tab's menu and of "More". `PageTabStrip` has no switch
    to leave them off.
  - `PageTabStrip` draws one row and has no levels, so a second row cannot be
    asked for. A page inside a tabbed section does not add its own strip for
    the same pages either.
- Tabs that switch between sections of a page, or between choices in a
  form, carry an icon before the label through `TabsTrigger`'s `icon` prop
  (never a hand-drawn icon in the children): every tab has one, always.
  Reuse the icon the sidebar or project navigation already gives the same
  concept. Counts go in the `count` prop, not in brackets in the label. Leave
  icons off code-language switchers, compact metric pickers beside a chart,
  strips that show brand logos, and strips where each tab is a record.
- Every group of settings is saved the same way: `SaveRow` from
  `@temps-sdk/ds`, a rule with a hint on the left and Save on the right,
  always mounted and disabled until something changed. A page saved as one
  form uses one sticky `SaveRow`; a group that saves on its own ends in one
  (a console `Card` on a settings surface renders its `CardFooter` as the same
  row). Headings, labels and navigation entries are sentence case, and a
  group never repeats the page title or a group title inside it.
- Every setting can be found from ⌘K and linked to directly. Give its group,
  card or row a DOM id (`setting-<name>`), add it to
  `web/src/lib/project-settings-index.ts` with the words people use for it,
  and the palette entry opens the page scrolled to that setting.
- Constrain explanatory text where it improves reading, beyond the page width.
- Align the heading, toolbar, collection, and footer to the same content edges.
  Use `min-w-0` for flex/grid children containing long names or URLs.
- Use `space-y-6` between major sections, `gap-4` within groups, and
  `gap-2` between related controls.

A page header has one `h1`, its primary action, and usually nothing else.
Use `PageHeader` instead of hand-written variants. The title is
`text-2xl font-semibold tracking-tight`; an optional description is
`text-sm text-muted-foreground`. Actions wrap below the title on small screens.
No large hero, oversized title, or decorative introduction before useful content.

### Pages don't explain themselves

People open a page to do something, not to read about it. A page or section
title is not followed by a paragraph saying what the page is, how the feature
works, or why it is safe. Users skip that text, and it pushes the content down.

- **No description by default.** `PageHeader` and section headings carry a
  description only when it states something the user must know to act and the
  page can't show any other way, in one short line ("Use in a service as
  `{{NAME}}`."). Never a definition of the noun in the title, a tour of the
  feature, or how it works inside.
- **Data, not prose.** A record's own description or scope may sit under its
  title. A placeholder like "No description" is noise; render nothing.
- **Say it where it applies.** A constraint goes next to the control it
  affects: "can't be read back once saved" belongs on the secret field, a
  consequence in the confirm dialog, a requirement in the empty or not-set-up
  state. Longer background goes in a `HelpPopover`, `Disclosure` or the docs.
- **A setting gets one line** saying what it controls when its title doesn't.
  Not the reasoning behind it.
- **Instructions are the command, not the story.** A "connect a client" or
  "run this" section shows the snippet with at most a one-line caption.

## 2. Canonical resource-list structure

Use the Teams page's structural approach, with a **compact** empty state.
Do not copy its oversized empty panel or Authentication's nested dashed box.

The order is:

1. Page heading and primary create/add action (no explanatory description;
   see "Pages don't explain themselves").
2. Search, filters, and optional bulk actions when applicable. The filter
   row is `FilterBar` from `@temps-sdk/ds`: search, an add menu, up to three
   presets and the time range on one row, removable chips under it, all
   applied at once and kept in the URL. Proxy logs and visitors use it; other
   list pages move to it as they are touched (`web/packages/ds/docs/RULES.md`,
   "List filters").
3. One full-width, solid-bordered collection surface.
4. Shared pagination when needed.

The surface is `rounded-lg border bg-card text-card-foreground`. It has no
decorative shadow. A shared `Card` may be used with `shadow-none`; do not
put another bordered card or dashed empty box inside it. Use dividers between
rows and sections rather than nesting surfaces.

The same collection surface holds loading, empty, error, or populated content.
An empty collection must not become a separate page design.

## 3. Collection states

Never infer "empty" from a failed or still-loading request.

| State | Content | Action |
| --- | --- | --- |
| Initial loading | Skeletons shaped like the expected list/table | Keep the page heading visible |
| No records yet | Compact icon, specific title, short explanation | Create/add if permitted |
| No filter matches | "No matching …", explain the active filters | Clear filters; do not imply there are no records |
| Request failed | Contextual error in the collection surface | Retry; retain filters and useful existing data |
| Feature not configured | Name the missing dependency and explain the outcome | Link directly to setup |
| Records available | Shared table or an explicitly justified card collection | Row actions and pagination |

Background refreshes must not replace usable rows with an empty state.
Keep existing data visible and communicate the refresh or refresh failure
without losing the user's position.

Unconfigured features remain discoverable. A permission restriction changes
the available action and explanation; it does not turn a failed request into
an empty collection.

### Compact empty state

Use [EmptyState](web/src/components/ui/empty-state.tsx) with
`size="compact"` explicitly. Its compact variant uses a 240px minimum height,
a small muted icon circle, a base-size title, and a short muted description.
The height may grow for wrapped content; it is not a fixed-height clipping box.

```tsx
import { Users } from 'lucide-react'
import { Button } from '@/components/ui/button'
import { EmptyState } from '@/components/ui/empty-state'

<div className="rounded-lg border bg-card text-card-foreground">
  <EmptyState
    size="compact"
    icon={Users}
    title="No teams yet"
    description="Create a team to organize people and grant project access."
    action={<Button onClick={openCreateTeam}>Create team</Button>}
  />
</div>
```

- The page header's create action may remain visible; the empty-state action
  invokes the same flow. Do not show a disabled administrative action to a
  user who cannot perform it.
- Prefer specific nouns: "No teams yet", not "Nothing here".
- Keep descriptions to one or two short sentences. Never use an error as
  onboarding copy.
- Do not add a second border, shadow, dashed inset, oversized illustration,
  or `min-h-[400px]` to a resource empty state.
- The component's existing `size="default"` is a legacy large variant, not
  the resource-list standard. Do not omit `size="compact"`.
- Do not add new uses of `EmptyPlaceholder` or recreate empty-state markup
  inline. Migrate existing uses when working on that state.

## 4. Populated tables and lists

Use [Table](web/src/components/ui/table.tsx) for collections whose records
share comparable fields: users, teams, keys, routes, providers, and similar
administrative resources. Do not invent a different row component per page.

- Use `TableHeader`, `TableBody`, `TableRow`, `TableHead`, and
  `TableCell`. Preserve their shared padding and typography.
- The first meaningful column identifies the resource. When a detail page
  exists, make its name a real [RecordLink](web/packages/ds/src/record-link.tsx)
  inside a `RecordRow`: the name reads as plain text (no underline, no arrow)
  and the whole row opens the record. Secondary metadata is muted.
- Show only the columns needed to scan and act: the name, its state, and one
  time. Identifiers, serials, keys, certificates, full timestamps and
  instance-wide settings belong in the record's detail view, not the table.
- Times are compact: relative within a day ("3 hours ago"), then the date
  alone, with the exact time in a tooltip and on the detail view.
- Put status in a text-labeled badge; color alone never carries the meaning.
- Right-align row actions in the last column. A row shows at most one inline
  action (or a state such as a switch); everything else goes in one "…" row
  menu with labelled items, destructive items last after a separator, and
  disabled items saying why. Give icon-only actions an accessible name that
  identifies the resource.
- Keep links, menus, and selection independently operable. A row navigates
  only through `RecordRow`, which follows its `RecordLink`; never a hand-written
  row `onClick`, link overlay, or `role="button"`.
- Use monospace only for identifiers, hashes, commands, and code. Truncate
  long values intentionally, with a way to inspect or copy the full value.
- Sorting uses a real button in the header and exposes its sort state.
- Selection uses the shared Checkbox, including indeterminate select-all.
  Bulk actions must state their scope.
- Keep column alignment stable during loading. Do not use fake records as
  skeleton content.


### Shared breadcrumbs

Use the application's general breadcrumbs in the dashboard `Header`, populated
through `useBreadcrumbs` from `@/contexts/BreadcrumbContext`. Do not render a
second breadcrumb trail inside a page or assemble local links with slash or
chevron separators. The design system's breadcrumb primitives are for the shared
renderer, not a separate page-level navigation pattern.

The route/layout owning a trail must include linked ancestors and a non-linked
current page, with human-readable resource names. Nested routes extend the trail
(e.g. Projects → project → Environment variables → GITHUB_TOKEN → Check
configuration). Keep one owner per trail to avoid parent/child effects overwriting
each other. Update it on direct entry, refresh, back/forward, resource renames,
and return to the list; loading, unavailable, and missing records need safe labels.
Never include secret values. Keep full-width page content below the shared header.

### Resource-detail navigation decision

Use **one `RecordLink` in the identity column, inside a `RecordRow`**, for a
record's primary detail route. The name is styled as the record's name, not as
a link: no underline, no arrow, not even on hover. The row is the affordance:
it shows the pointer and the shared row hover, and clicking anywhere on it
opens the record. This is the canonical detail affordance; do not alternate
between visible text links, a separate "View" button, and hand-made clickable
rows. The record name is the link text; use `aria-label` when context is needed
(for example, "View GITHUB_TOKEN details").

The name stays a real router link, so Tab, Enter, copy link and the browser's
link menu work, and screen readers announce it. `RecordRow` follows that link:
a click opens it, Cmd/Ctrl-click and middle-click open a new tab, and selecting
text never navigates. The row itself gets no `tabIndex` or role, so it keeps
its table semantics. Checkboxes, copy/reveal, status popovers, menus, Edit, and
Delete remain separate controls; a click on them, or in a menu or dialog they
open, never opens details. A row holds exactly one `RecordLink`: links to other
places (counts, related resources) are ordinary router links styled
`text-primary`, and a row with two record links does not navigate at all. A
`<ul role="list">` of records uses `RecordListItem`, which behaves the same. Do not add a second primary-detail link in the
Actions column. Links to related resources in their own columns are real
controls and keep their own destination. Rows without a detail route render
plain identity text and do not respond to clicks.

Details and their configuration have stable URLs, not modal-only entry points.
Their facts, checks, forms, and history fill the parent content width. A detail
layout reserves an aside column only when an aside is actually present; never
cap the whole page with `max-w-*`. Paragraphs may have a reading-width limit.

Enforcement: `@temps-sdk/ds` exports `RecordLink` and `RecordRow`; `DataTable`
and `Ledger` render every row as a `RecordRow`, so a `RecordLink` in a column is
all a row needs, and they expose no other row-click navigation. The sandbox `/ledger` and the environment
variables table are reference implementations. Existing screens are migrated
when their tables are touched; this decision does not claim all legacy tables
have already been converted. Preserve row expansion/selection as explicit,
separately labeled controls during migration.

Cards are appropriate for discovery surfaces such as the plugin catalog, where
logos, descriptions, and categories help people choose. They are not a second
default for administrative lists. Use a responsive grid with consistent card
anatomy and the same state rules above. Cards need room: where fewer than three
fit side by side (under about 56rem of content, measured with a container
query), show the same entries as a list of rows (logo, name, one line of
description, then category or host as width allows) rather than one or two
cramped cards per row.

### No horizontal scrolling

Nothing scrolls sideways: not the page, not a table, not a tab strip. A layout
that needs it is a bug at that width, fixed by changing the layout.

- A table gives each column a priority and shows it by the width the table has,
  with container queries (`hidden @xl:table-cell`), so the sidebar and side
  panels count. The viewport is the wrong measure: the same table is narrower
  with the sidebar open. `DataTable` is a query container already; wrap a
  hand-built shared `Table` in `<div className="@container">` directly around
  it, since without a container the `@` classes never match.
- A narrow table keeps the record's name, its state and its actions. What a
  hidden column says that is needed to act moves under the name as muted text
  (a bundle's "no services" warning, a rule's credential); the rest stays on
  the detail view.
- Long identifiers, hosts and commands break (`overflow-wrap: anywhere`)
  rather than widening their column. Truncate only with a way to see the full
  value.
- Cells pad less in a narrow table; header actions keep their width and the
  description wraps beside or under them.
- A strip of page tabs (`PageTabStrip`) stays one row at any width: it keeps
  the tabs that fit, always including the one shown, and lists the rest under
  "More". It measures the width it has, so the sidebar counts. In-page `Tabs`
  wrap to a second line.
- Check every changed screen from 320px up, in the content area after the
  sidebar. The overflow wrappers around the shared Table and tab strips are a
  safety net, never the layout.

Existing tables and `ScrollableTabsList` still scroll where they were built to;
convert a table to column priorities when touching it, and do not add new
scrolling surfaces.

### Pagination

Use [ResponsivePagination](web/src/components/ui/responsive-pagination.tsx),
not page-local previous/next markup. Pass the actual `page`, `pageSize`,
`total`, `totalPages`, and `onPageChange`; supply `onPageSizeChange`
when page size is configurable.

Mobile uses the shared stable Previous / current page / Next row. Desktop
shows the fuller summary and controls. Reset or clamp the page when filters,
page size, or record deletion make the current page invalid. Never show a
negative range or an empty later page as "No records yet".

## 5. Controls and forms

Use existing components from `web/src/components/ui`. Do not replace them
with native lookalikes or locally styled forks.

- **Buttons:** primary for the main action, outline for secondary actions,
  ghost for low-emphasis tools, destructive for destructive actions. Prefer
  shared sizes; do not give each page different control heights.
- **Checkboxes:** use [Checkbox](web/src/components/ui/checkbox.tsx) for
  selection and explicit consent. Never hand-author `input type="checkbox"`
  or pass that type to `Input`. Radix's internal hidden form input is expected.
  For a simple boolean, use `onCheckedChange={(value) => setValue(value === true)}`.
  Preserve disabled states, labels, and form names.
- **Switches:** use the shared Switch for an on/off setting that takes effect
  immediately, not for consent or selecting table rows.
- **Selects:** never use a native `<select>` in console UI. Use the shared
  [Select](web/src/components/ui/select.tsx) primitives so option menus,
  keyboard behavior, focus, and light/dark styling stay consistent. Use a
  non-empty internal value for an "inherit" or "none" option, then map it
  back to the form's empty value when the selection changes.
- **Labels:** associate every control with visible text using `id` and
  `htmlFor`, or a correctly wrapping label. A placeholder is not a label.
- **Forms:** use existing React Hook Form, Zod, and shared form patterns.
  Put validation next to the field; retain user input after failures.
  A form beyond a few fields (several steps, a catalogue then configuration
  then a secret) is a routed page with its own URL, never a modal or a chain of
  modals. A form that stays in a modal is one column: no side-by-side fields,
  one choice card per row.
- **Predictable failures:** catch them before Save. Check what the client can
  know (a name already used in the same scope, a missing dependency) next to
  the field, suggest a value that works ("GitHub 2"), and hold Save until it is
  fixed. Never show a raw database or constraint error; a server conflict is a
  sentence naming the record and its scope. Show a save error next to the
  buttons, where the user is when they press Save.
- **Async actions:** show progress and prevent duplicate submission. Keep
  readable contrast while pending; communicate the result and recovery action.
- **Destructive actions:** require confirmation that identifies the target
  and consequence. Never style unrelated actions as destructive.
- **Dialogs and menus:** use the shared primitives for focus management,
  keyboard behavior, escape, and focus restoration. Avoid custom overlays.
- **Shortcuts:** use shared create-action conventions where applicable.
  A shortcut is an accelerator, never the only way to reach a feature.

## 6. Typography, color, and surfaces

Use the fonts and tokens defined in [globals.css](web/src/globals.css).
Do not load a different font for an individual console page.

- Page title: `text-2xl font-semibold tracking-tight`.
- Section title: `text-lg font-semibold`.
- Resource labels and table content: `text-sm`; use medium weight for identity.
- Supporting copy: `text-sm text-muted-foreground`.
- Small metadata: `text-xs text-muted-foreground`, never the only place for
  information needed to complete an action.
- Links never gain an underline on hover. Standalone links and `variant="link"`
  buttons use `text-primary` and darken on hover; a link inside a sentence keeps
  a permanent underline, since that is its only cue. Record names in tables are
  not styled as links at all (see section 4).
- Use semantic pairs: `bg-background text-foreground`,
  `bg-card text-card-foreground`, `bg-primary text-primary-foreground`,
  and `border-border`.
- No page-local hardcoded white/black backgrounds, arbitrary gray palettes,
  gradients, or decorative status colors.
- Reuse existing status variants. Combine a label and, where useful, an icon
  with the color. Healthy, pending, warning, and failure remain distinguishable
  without color.
- Use Lucide for interface icons. Official product/provider logos are the
  exception; do not substitute random emoji for them.
- Resource surfaces have a solid border and no large shadow. Elevation belongs
  to overlays such as dialogs and menus, not every settings section.

Hover, selected, focus, disabled, and pending are different states. Define
foreground and background together: an outlined control must not retain white
selected text after its hover background becomes light.

## 7. Responsive, accessible, and functional

- Check at 320px, 390px, 768px, and a wide desktop width. Widths are measured in the
  content area after the sidebar, not the entire viewport; on a wide screen a
  `form` page is a capped column (inside an entity only its body is capped,
  from the left edge its tabs start at), and a `full` page fills it.
- Verify both light and dark mode, including hover, selected, pending, and
  disabled controls.
- No horizontal scrolling at any width, in the document or in any surface
  (see "No horizontal scrolling" in section 4), no clipped actions, and no
  fixed-width forms. Let toolbars wrap and long labels break sensibly.
- Pages say when something is wrong or needs the user: a banner at the top
  naming the problem, its consequence and the fix (a button or the exact
  command), and a signal visible from elsewhere, such as a dot on the sidebar
  item. Status stays current by polling or live updates; it never freezes at
  page load.
- Keep visible focus indicators and a logical keyboard order. Test checkbox
  labels and Space, menus, dialogs, and table links.
- Preserve heading hierarchy: one page `h1`, then section headings.
- Honor reduced motion. Use subtle shared transitions, not decorative entrance
  animations for every row.
- Every rendered control must work. Links go to real destinations; search and
  filters change results; retries perform the failed operation again.
- Use query/mutation state for server interactions. Do not duplicate it with
  manual loading flags or conditionally remount stateful dialogs on every update.
- Errors identify what failed and offer a concrete next step. Do not expose
  raw secrets or credentials in error details, previews, or examples.

## 8. Review checklist

Before handing off a changed screen:

- [ ] The route's width (`form` or `full`), one padding owner, shared page header;
      the header and tabs do not move between the pages of one entity.
- [ ] At most one row of tabs, at every width; no strip under another.
- [ ] Primary content appears promptly below the heading: no paragraph
      explaining the page or a section under its title.
- [ ] One collection surface; no nested dashed empty panel or decorative shadow.
- [ ] Compact EmptyState explicitly selected; loading, empty, filtered, error,
      and unconfigured states are distinguished.
- [ ] Shared table and pagination, or a justified discovery-card layout.
- [ ] Shared Checkbox/Switch and properly associated labels; no native lookalikes.
- [ ] Permission-aware actions, useful failures, and working retry/setup links.
- [ ] Keyboard, mobile, wide-screen, light, and dark behavior checked; nothing
      scrolls sideways from 320px up.
- [ ] Regression tests cover the changed behavior and important failure states.
- [ ] Documentation and shared components agree, or the remaining legacy gap
      is explicitly identified rather than presented as complete.

Run relevant tests from `web/`: `bun run test`, `bunx tsc --noEmit`,
and the affected Playwright specs via `bun run e2e`. A documentation-only
change needs reference and consistency checks; it does not prove that old
screens have been migrated.

Exceptions require an explicit product decision. Update this document alongside
the shared implementation rather than creating a competing design guide.

## 9. Embedded plugin workspaces

Plugins inherit the resolved Temps light/dark theme and follow live changes. They do not expose an independent theme toggle or persist a separate theme preference. Standalone previews may follow the OS preference.

The host owns plugin identity. Inside the plugin, use a compact view title rather than repeating the plugin name and description. Multi-view plugins use an internal sidebar with Lucide icons and text labels; on narrow screens it becomes a navigation strip that wraps.

Separate history lists from record details using addressable routes. Paginate history and result collections with shared responsive pagination, clamp pages after filtering or deletion, and preserve keyboard navigation. Starting a job opens its detail view; returning to history must not cancel it.

Plugin workspaces fill the available iframe height. Navigation and the view toolbar remain visible while the content region scrolls. Do not stack the creation form, entire history, and expanded report on one page. Bound expanded diagnostics so long referrer lists do not push every other control out of reach.


### Detail pages with ongoing activity

Keep compact resource facts above URL-backed Checks and History tabs. Current
health is the default view; a growing audit log must not extend that view.
Use aligned tables, explicit status labels with icons, and expandable diagnostic
findings. Sort checks needing attention first. Paginate checks and history using
`ResponsivePagination`; preserve the selected view and page in URL parameters.
Fetch history when its tab is opened. Use the shared page header, breadcrumbs,
and full content width. Environment-variable details are the reference example.


### Canonical tabs: underline navigation

Use the shared `Tabs`, `TabsList`, `TabsTrigger`, and `TabsContent` exported by
`@temps-sdk/ds` (and `@temps-sdk/ui`) for peer page views. The default is a
transparent, full-width strip with a bottom divider and an underline on the
active tab. No pill container, selected-card background, shadow, or page-local
styling overrides. Labels keep a constant font weight. Lead each label with a
Lucide icon through `TabsTrigger icon={Icon}` (`size-4`, hidden from assistive
technology), so a strip can be scanned by shape as well as by word. The icon
never replaces the label, on any screen size; below `sm` the trigger drops the
icon and keeps the label, so a phone fits more of the strip (a strip of page
tabs, `PageTabStrip`, keeps its icons at every width and lists what does not
fit under "More"). Give every tab an icon, always; keep icons distinct within
a strip, and let a section's landing
tab share the icon its section has in the menu. Add icons to a strip when
touching it.

Use `TabsTrigger count={number}` for optional counts, including zero. Omit a
count until it is known; never invent totals or show the current page's item
count as the total. Counts stay visible on inactive tabs. Keep Radix keyboard
navigation, focus indicators, disabled states, and panel semantics; long
strips wrap to a second line rather than scroll (the shared scrolling strip is a
legacy gap, see section 4). Meaningful detail views keep their selection in
the URL. Use a segmented toggle only for a local value choice (such as chart
interval or list/grid display), not for navigating content sections.

The shared primitive applies this decision to its existing consumers. Remove
legacy style overrides when touching a screen. The design-system Components
page and environment-variable detail page are reference implementations.

### Credential provider logos

Use `CredentialProviderMark` from `@temps-sdk/ds` for credential identity in
check rows, per-variable check summaries, and provider template choices. The
shared registry covers every provider returned by the credential preset API.
The searchable per-variable catalog displays the provider name, logo, automatic
versus manual setup, verification limits, endpoint, and documentation link.
Search matches names, descriptions, and endpoints; paginate results to keep the
page compact. Selecting a template never sends a credential or creates a check.

- Accept only a canonical provider ID from backend `automatic_provider` or an
  explicit provider preset. Never infer a brand from variable names, check names,
  arbitrary URLs, or ambiguous detection suggestions. Custom checks without
  confirmed identity use the neutral key icon, even when named after a company.
- Use original official company assets, never generated artwork, traced paths,
  Lucide approximations, or another product's mark (Claude is not Anthropic).
  Preserve geometry, aspect ratio, clear space, and original colors. Do not
  recolor logos to indicate success or failure; retain separate status icons/text.
- Bundle assets locally. Do not request logos from third-party services at runtime.
  Use transparent SVGs in both themes, never raster favicons or opaque backing
  chips. Use the supplied white SVG in dark mode for monochrome marks; a
  currentColor monochrome SVG may invert to white. Keep full-color marks unchanged.
  Use a fixed 24px square slot and contain the symbol without cropping.
  Anthropic uses the compact A-and-slash company symbol, never its full wordmark. Keep a text name nearby
  and expose the provider name as image alt text.
- Add a provider only with an official source URL, retrieval date, original-byte
  SHA-256, and light/dark visual verification. Provenance lives beside the shared
  assets in `web/packages/ds/src/credential-provider-assets.ts`. Logos identify
  providers; they do not assert credential validity or company endorsement.

Official sources: [GitHub brand toolkit](https://brand.github.com/foundations/logo),
[GitLab press kit](https://about.gitlab.com/press/press-kit/),
[OpenAI design guidelines](https://openai.com/brand/) and its
[official SVG archive](https://cdn.openai.com/brand/OpenAI-Logos-2025.zip), and
[Anthropic's company site](https://www.anthropic.com/) (compact company symbol;
vector pinned to [Simple Icons 13.0.0](https://github.com/simple-icons/simple-icons/blob/13.0.0/icons/anthropic.svg)).
The company marks remain the property of their respective owners.


The left/right heading-and-controls layout is reserved for full settings forms.
Never use `SettingsSection` or `SettingsGroup` as a wrapper for a read-only
record, resource list, grant table, or operational panel. Detail and collection
pages keep one consistent full-width content layout; link to a dedicated
settings route for extensive editing. Small inline forms use `Field` and
`FormErrors` in the surrounding layout without introducing settings columns.
Vault owns Services, Access bundles, and Sessions. Services hold provider
configuration and credentials; bundles define reusable service selections and
access limits; sessions authorize identified consumers for a bounded lifetime.
Session details expose the allowed consumers, effective restrictions, expiry,
and revocation state. Sandbox detail pages show only that sandbox's access and
link to the owning Vault sessions; a sandbox picker is not a Vault navigation tab.
Keep session records distinct from individual grants and internal proxy tokens.
Creation and editing use dedicated form pages; operational details use the
full-width record layout.
