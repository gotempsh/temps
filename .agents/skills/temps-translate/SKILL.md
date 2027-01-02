---
name: temps-translate
description: Add, change or translate text in the Temps console (web/) - move hard-coded English into web/src/i18n/locales, read it with useText, useNavLabel or useFormat, write all 10 languages from the glossary with the right plural forms, and pass bun run i18n:check. Use whenever a console change adds or edits text a person reads, when i18n:check fails, when converting a page that is still English, or when adding a language.
---
<!--
SPDX-FileCopyrightText: 2024-2026 Temps Contributors
SPDX-License-Identifier: MIT OR Apache-2.0
-->

# Put console text in every language

Every text the console shows is in 10 languages, and a PR that adds or changes
one carries all 10. You write the translations; the contributor need not speak
the languages. Run commands from `web/`.

| Piece | File |
|---|---|
| Texts, one file per language and area | `web/src/i18n/locales/<tag>/<area>.json` |
| The areas | `Areas` in `web/src/i18n/catalogs.ts` |
| The languages | `web/src/i18n/locales.ts` |
| Fixed words, names that stay, how each language addresses the reader | `web/src/i18n/glossary.json` |
| The checks | `web/scripts/i18n/` |
| A converted page, its schema and its loading screen | `web/src/pages/Setup.tsx`, `web/src/lib/password-policy.ts`, `web/src/components/layout/InitialLoadScreen.tsx` |

## 1. Move the text out of the code

Add the English to `locales/en/<area>.json`. Keys are flat and say where and
what for: `login.submit`, never the English words and never assembled from
pieces a reader cannot search for.

```tsx
const t = useText('setup')
<h1>{t('title')}</h1>
<p>{t('progress', { done, total })}</p>
```

- **A whole sentence is one text.** Word order differs between languages, so
  never join translated pieces. Values go in braces, `{name}`; a link or bold
  part goes in tags, `Read <link>the guide</link>`, filled with `t.rich`.
- **Counts are plurals**, never `n === 1 ? … : …`:
  `{count, plural, one {# domain} other {# domains}}`. `\{` writes a brace.
- **Names of pages and menu entries** stay English in the navigation lists,
  which search and the command palette read. Add the name to `nav.json` and show
  it with `useNavLabel()`.
- **Dates and numbers**: `useFormat()` (`date`, `dateTime`, `relative`,
  `number`, `percent`).
- **Helpers and Zod schemas** take `t` (`passwordSchemaFor(t)`) or return a key.
- **A new area** is an English file plus a line in `Areas`. Keep a file under
  25 KB gzipped; split a larger one. Load it with its lazy page:
  `withText(import('./pages/Setup'), 'setup')`.
- **Loading screens** and other `Suspense` fallbacks never call `useText`.
- **Long tables and logs**: get `t` once above the rows.

Leave in the code what nobody translates: logs, commands, code, identifiers,
hostnames, product names. Where the check mistakes one for text, say why with
`// i18n-ignore: <reason>` on that line or the one above.

## 2. Write the other nine

Read `glossary.json` first. Then, for each language:

- Translate the meaning in the place it appears: open the component. A button is
  a short verb or noun; a heading is not a sentence.
- Use the glossary's word for its terms and the form of address under `voice`.
  Keep the names under `keep`, every `{value}`, every `<tag>` and everything in
  backticks exactly as they are.
- Write exactly the plural forms the language has (Russian and Arabic need more
  than English, Chinese and Japanese one); the check names the missing ones.
- Write destructive confirmations literally: what is deleted, and that it cannot
  be undone.
- Translate from the English text only. Take no text from another product.

Adding a term that will come up again? Add it to the glossary in all languages.

## 3. Check

```bash
bun run i18n:check                     # everything CI checks
bun run i18n:accept                    # record new and removed texts
bun run i18n:accept setup:title        # a changed English text, once its nine translations are right
bun run i18n:check --list pages/Setup  # what is still written in the code
bun run i18n:check --update-baseline   # after a conversion: the count may only go down
```

`i18n:accept` for a changed text is a statement that you read all nine
translations again. Never use it to silence the check.

Then look at the page. In development, `localStorage['temps.pseudo'] = '1'` shows
every text accented and longer: text that looks normal was missed, and a layout
that breaks would break in German. Check it at phone width too.

Tests keep asserting English; `web/src/test/setup-text.ts` loads it for every
test. Use `englishText('setup')` from `web/src/test/text.ts` where a helper
needs `t`.

## Add a language

Add its line to `LOCALES` in `web/src/i18n/locales.ts`, marked as not complete,
and a folder with every area; add its words to the glossary. `i18n:check` lists
what is missing. It stays "Preview", and is never selected automatically, until
a native speaker has reviewed it.
