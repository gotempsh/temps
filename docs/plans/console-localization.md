# Console localization

Status: phase 1 is implemented on this branch, not yet reviewed or merged.
Phases 2–5 are not started. Decisions in §6 are settled.

## 1. Goal

The whole Temps console works in 10 languages, a user can switch at any time,
and a new feature cannot quietly ship English-only text. Adding an 11th language
is one registry line plus a folder of JSON.

### Languages

The list is the one a comparable open-source console ships. We use region tags for
Portuguese and Chinese, matching our existing `README.pt-BR.md` and
`README.zh-CN.md`.

| Tag | Language | Shown in the menu as | Plural forms | Needs |
|---|---|---|---|---|
| `en` | English (source) | English | 2 | |
| `zh-CN` | Chinese, Simplified | 简体中文 | 1 | CJK font fallback |
| `es` | Spanish | Español | 3 | |
| `fr` | French | Français | 3 | |
| `de` | German | Deutsch | 2 | long words |
| `pt-BR` | Portuguese, Brazil | Português (Brasil) | 3 | |
| `ru` | Russian | Русский | 4 | Cyrillic check |
| `tr` | Turkish | Türkçe | 2 | dotted/dotless i |
| `ja` | Japanese | 日本語 | 1 | CJK font fallback |
| `ar` | Arabic | العربية | 6 | right-to-left layout |

Korean, Italian, Polish, Ukrainian and Traditional Chinese are natural next
additions. They need no new code.

### Out of scope

CLI output, documentation, server logs, API error text, and pages the proxy
serves to visitors of deployed apps. The API stays in English because the CLI,
scripts and MCP clients read it too.

## 2. Where we are

Before phase 1 there was no localization code in `web/`. Measured by parsing the
source:

| | |
|---|---|
| Hard-coded strings | about 21,600 uses, 15,000 distinct, 93,000 words (first count) |
| Files containing them | 1,034 of 1,671 |
| Sentences broken up by links, `<strong>` or values | about 2,960 |
| `toLocaleString`-style calls / files importing `date-fns` | 396 / 89 |
| Hand-written English plurals (`n === 1 ? …`) | about 240 |
| Left/right CSS classes that break in Arabic | about 2,100 |
| Commits touching `web/src`, 1–19 November | 311 |

The check that phase 1 adds also counts text in helper files, and stands at
about 30,300 uses. That is the number phase 3 brings to 0.

The largest areas are project pages (3,550 uses), settings (1,700), AI (860),
analytics (760) and nodes (640).

Two of these drive the design. The commit rate rules out one giant PR: it would
conflict all the time. The broken-up sentences rule out word-by-word replacement,
because word order differs between languages.

### What two other consoles taught us

**One is in English and Chinese only.** We reuse neither part of it:

- *Text*: we translate Chinese from scratch, like every other language (§6).
- *Engine*: it handles only "one" and "other" plurals, which is wrong for Russian
  and Arabic, and loads each language as a single 1.2 MB file.

**The other covers all 10 languages**: 33 JSON files per language, English as
fallback, and a test that fails on missing keys or on text left in English. We
copy that structure and those checks, but not its text, which describes a
different product. Its plain `{name}` substitution has no plural support.

## 3. Design

### Messages

- **Our own message engine**, in `web/src/i18n`, with no new dependency. It reads
  the parts of the ICU format the console needs: values, plurals with every
  language's own forms, choices, and sentences with embedded links. Keys are
  type-checked. Dates, numbers and plural rules come from the browser.
- **Files**: `web/src/i18n/locales/<tag>/<area>.json`, one per console area.
- **Keys** describe the place and purpose: `domains.add.submit`. Never the
  English text.

```tsx
const t = useText('domains')

<Button>{t('add.submit')}</Button>
<p>{t('count', { count })}</p>
<p>{t.rich('verify.hint', { host, code: (c) => <code>{c}</code> })}</p>
```

```json
{
  "add.submit": "Add domain",
  "count": "{count, plural, one {# domain} other {# domains}}",
  "verify.hint": "Point <code>{host}</code> to this server."
}
```

**Changed from the first version: no `use-intl`.** `AGENTS.md` allows a new
library only when we cannot reasonably write the part we need, and this part is
small. It also saves that library's 12.7 KB on the first page.

**Alternative rejected: Lingui.** It keeps English in the code and would make
extraction easier. But it needs a compiler plugin in Rsbuild, in `bun test`, and
in every downstream edition, because `@temps-sdk/console` ships as source.

### Loading

Each page loads only its own area in the active language, as separate files
behind the existing skeletons. English loads the same way: its text moves out of
the page's code into a file beside it. Every language has every entry, or the
check fails. If a file cannot be downloaded, its page is shown in English.

The 522 texts of phase 1 take 334 KB in all 10 languages. At that rate the whole
console adds about 10 MB to the binary, which reads the files only when they are
requested. If that is too much, we embed them gzipped, at roughly a quarter of
the size.

### Performance

Measured in Chromium with the CPU slowed 4×, and for the pages a 40 ms, 10 Mbit/s
connection. Median of 5 loads, before and after phase 1:

| Time until the content shows | Before | After |
|---|---|---|
| Sign-in | 1,877 ms | 1,914 ms |
| Sign-in, in Russian | – | 1,916 ms |
| Project list, 300 services | 2,923 ms | 2,967 ms |
| Setup checklist | 2,773 ms | 2,784 ms |
| 1,000 table rows with 4 texts each | 21.6 ms | 25.2 ms |

Those pages download 8 to 10 KB more, once per Temps version. The log viewer is
not converted yet, so it was not measured; it must be when phase 3 reaches it.

The real risks are extra downloads and needless re-rendering. These rules prevent
them:

1. **No extra wait per page.** A page's text starts downloading together with its
   code, not after it. Files have hashed names and are cached permanently, so each
   is downloaded once per Temps version.
2. **Loading one area does not re-render the others.** Each component waits only
   for the area it reads. Polling (about 250 places use it) does not touch the
   text layer.
3. **Switching language** loads the new files first, then swaps in one low-priority
   update, so the screen neither blanks nor freezes.
4. **Dates and numbers reuse formatters.** Today 396 calls build a new one each
   time: 19 µs per date, against 0.4 µs reused. Converting them makes long tables
   faster than now. The check counts the remaining ones, and the count may only
   go down.
5. **Log viewers do no lookup per line.** Log text is not translated; labels are
   looked up once, outside the row.

The web tests enforce at most 25 KB gzipped per area file (larger areas, such as
projects, are split) and count renders for rules 2 and 3. Timings and the size of
the first page vary too much on CI machines, so they are measured by hand, as
above, when a large area is converted.

The server does no translation work per request. It only serves static files.

### Choosing the language

1. The signed-in user's saved choice: a new nullable `users.preferred_locale`
   column, set through `PATCH /users/me` and audit-logged.
2. Otherwise this browser's last choice, which also covers the login page.
3. Otherwise the browser's language, **only for languages marked complete**.
4. Otherwise English.

The switcher is a **Language** submenu beside Appearance in the account menu,
plus a control on the login and first-run setup pages. Languages are listed in
their own names, without flags. Incomplete ones are labelled "Preview" and never
selected automatically. Switching does not reload the page or lose form input.

### Text that is not in a component

| Case | Approach |
|---|---|
| Helpers in `web/src/lib` that return sentences | Take `t`, or return a key and values |
| Form validation (Zod) | Build the schema with `t` |
| "Failed to create project" titles derived from code names | Replace with written titles |
| Server errors | Translate by stable `error_code` where known. Otherwise a translated title with the server's English detail under it |
| Dates, numbers, "3 hours ago" | One formatter that follows the chosen language, not the browser's |
| `@temps-sdk/ds` (published separately) | Its own small message provider with English defaults |
| Downstream editions (`console-kit`) | Plain `label` strings keep working; editions may register their own messages |
| Command palette | Shows translated names, still matches English terms |
| Verification and password-reset emails | Use the recipient's saved language |

Never translated: logs, commands, code, identifiers, hostnames, environment
variable names and product names.

### Arabic

Convert left/right classes to start/end (`ml-2` to `ms-2`) with a script, then
block new ones with a lint rule. This changes nothing visually in the other
languages. Directional arrows flip. Terminals, logs, code, charts and identifiers
stay left-to-right.

### Translation quality

- **Glossary first**: `web/src/i18n/glossary.json` fixes each language's word for
  about 80 terms (deployment, environment, worker node, vault…) and lists those
  that stay in English. It follows `web/src/lib/terminology.ts`, where an API
  "project group" is shown as a "Project".
- AI writes the translations from the glossary, the English text and the
  component where it appears.
- A native speaker reviews the glossary and the main flows: sign-in, first
  deploy, domains, and destructive confirmations. Until then the language stays
  in Preview.

### Checks

These run with the web tests in the existing CI job, with no extra runner:

1. Every message parses, and its values and tags match the English.
2. Each language has exactly the plural forms it needs.
3. No missing or unknown keys in any of the 10 languages. Either fails the PR.
4. No sentences left in English, except allow-listed names.
5. Changing an English text fails the PR until its nine translations are updated
   or confirmed as still correct.
6. **No new hard-coded text.** A per-area count may only go down, the same model
   as `scripts/rule-baseline.json`.

Since every PR that adds text must include all 10 languages, phase 1 also has
what makes that cheap: `bun run i18n:check`, which lists exactly what is missing
or stale, and a repository skill, `temps-translate`, that has a coding agent fill
the gaps using the glossary. Contributors need not speak the languages.

A development-only pseudo-language (`[!! Àdd dömàin !!]`, about 35% longer)
exposes missed strings and layouts that overflow.

## 4. Delivery

Each row is one or more normal-sized PRs, and the console stays shippable
throughout.

| Phase | Contents | Done when |
|---|---|---|
| **1. Foundation** (implemented) | Engine, loading, formatters, checks, size limits, pseudo-language, glossary, switcher. Sidebar, login and setup converted | Those screens work in all 10 languages, labelled Preview, and the before/after timings show no visible slowdown |
| **2. Saved preference** | Column and migration, API, both API clients, the two emails | The choice follows the user to another browser |
| **3. Convert and translate** | One area per PR, each with all 10 languages: the welcome flow and shared components, with `@temps-sdk/ds` → projects and deployments → domains and environments → storage and backups → nodes and monitoring → settings and access → analytics and observability → AI, sandboxes, email and the rest. Large areas split into several PRs | The hard-coded text count is 0 |
| **4. Release nine languages** | Native review, drop the Preview label, turn on automatic detection, update `web/AGENTS.md` | Per language, as each passes |
| **5. Arabic** | Class conversion, arrows, mixed-direction text, native review. Its text already exists from phase 3; it stays in Preview until here | Main flows pass in Arabic, phone and desktop |

Phase 2 can run alongside phase 3. In phase 3, areas under heavy development go
last.

**Volume.** Translation is about 15,000 strings × 9 languages, roughly 5 million
tokens of output. That is about 10 hours of continuous generation for one agent,
or a little over an hour split by language across nine. Converting the code is a
few more hours of generation. Both figures exclude CI, code review and native
review.

### Testing

- Unit: language choice order, English fallback, plurals in Russian and Arabic,
  formatters, and no lost form input when switching.
- API: saving a valid language, rejecting an unknown one, 401, and the audit entry.
- Existing tests keep asserting English, with the language pinned.
- End to end: sign-in, first deploy and add-domain in English, German (length),
  Chinese (fonts) and Arabic (direction), at phone and desktop widths.

## 5. Risks

| Risk | Response |
|---|---|
| Conflicts with ongoing console work | Small per-area PRs, busiest areas last |
| English and translated text mixed for weeks | Opt-in Preview; no automatic detection until complete |
| Wrong wording on a destructive action | Native review is required for those messages |
| Translations rot after release | Missing or stale entries fail the PR |
| Every text change touches 10 files | `temps-translate` fills them; small per-area files limit conflicts |
| Slower pages from runtime text | Per-page files, shared formatters, size limits and render-count tests (§3, Performance) |
| Server error details stay in English | Accepted for v1; extend `error_code` coverage by frequency |

## 6. Decisions

Settled on 2027-01-02:

1. **New text ships in all 10 languages in the same PR.** Nothing falls behind, at
   the cost of nine more language files in each PR that changes text.
2. **Chinese is translated from scratch.** No text is taken from another project.
3. **The first release does not wait for Arabic.** English and the other eight
   languages ship first; Arabic follows its layout work.

Implementation started on 2027-01-02.
