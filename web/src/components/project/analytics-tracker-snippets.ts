// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * The tracker snippets the console hands out, adjusted to the project's
 * visitor identity mode (ADR 109 D3).
 *
 * The proxy stops setting cookies for a cookieless project on its own, but
 * the tracker in the page decides by itself whether to keep ids in
 * `localStorage`: left on its default it writes a visitor and a session id on
 * the first page view. A snippet for a cookieless project therefore tells it
 * so: `cookieless` on `<TempsAnalyticsProvider>`, `data-cookieless="true"`
 * on the script tag.
 */

import { pinCookielessSdk } from '@/lib/cookieless-sdk'

/**
 * A tag's attributes up to its closing `>`, skipping a `>` inside a quoted
 * value or a JSX expression (a placeholder such as `"<base-path>"`).
 */
const ATTRIBUTES = String.raw`((?:"[^"]*"|'[^']*'|\{[^}]*\}|[^>"'{])*)`
const PROVIDER_TAG = new RegExp(
  String.raw`<TempsAnalyticsProvider\b` + ATTRIBUTES + '>',
  'g'
)
const SCRIPT_TAG = new RegExp(String.raw`<script\b` + ATTRIBUTES + '>', 'g')

function withProviderProp(props: string): string {
  // The prop itself, not the word inside a value such as a host name.
  if (/(^|\s)cookieless(?=[\s=]|$)/.test(props)) return props
  // A multi-line tag keeps one prop per line, at the props' indentation.
  const multiLine = props.match(/\n([ \t]+)\S[^]*?(\n[ \t]*)$/)
  if (multiLine) {
    const [, indent, closing] = multiLine
    return `${props.slice(0, props.length - closing.length)}\n${indent}cookieless${closing}`
  }
  return `${props} cookieless`
}

function withScriptAttribute(attributes: string): string {
  if (/(^|\s)data-cookieless=/.test(attributes)) return attributes
  // Before `src`, at the attributes' indentation, when there is one per line.
  const srcLine = attributes.match(/\n([ \t]*)src=/)
  if (srcLine) {
    const indent = srcLine[1]
    return attributes.replace(
      `\n${indent}src=`,
      `\n${indent}data-cookieless="true"\n${indent}src=`
    )
  }
  return `${attributes} data-cookieless="true"`
}

/**
 * `code` with the tracker told to store nothing when `cookieless` is set,
 * and its install commands and script URL pinned to a release that honours
 * it (`COOKIELESS_SDK_VERSION`).
 */
export function withCookielessTracker(
  code: string,
  cookieless: boolean
): string {
  if (!cookieless) return code
  return pinCookielessSdk(code)
    .replace(
      PROVIDER_TAG,
      (_tag, props: string) =>
        `<TempsAnalyticsProvider${withProviderProp(props)}>`
    )
    .replace(SCRIPT_TAG, (tag, attributes: string) =>
      // Only the tracker's tag: the one that names where it sends data.
      /(^|\s)data-base-path=/.test(attributes)
        ? `<script${withScriptAttribute(attributes)}>`
        : tag
    )
}

/**
 * Whether the snippets tell the tracker to store nothing, for the project's
 * saved identity `mode`. Only a project known to be persistent gets the
 * persistent snippet: while the mode loads, or if it cannot be read, a copied
 * snippet errs on storing nothing, the default for a new project.
 */
export function trackerIsCookieless(mode: string | undefined): boolean {
  return mode !== 'persistent'
}
