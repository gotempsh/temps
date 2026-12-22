// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * The Temps SDK release a cookieless snippet installs.
 *
 * The releases npm tags `latest` predate cookieless mode: their React
 * provider has no `cookieless` prop (a TypeScript error) and their script tag
 * ignores `data-cookieless`, so the tracker writes a visitor and a session id
 * on the first page view. The jsDelivr `@latest` URL serves the same build. A
 * snippet that tells the tracker to store nothing therefore names the first
 * release that honours it, exactly, for every `@temps-sdk` package.
 *
 * Stopgap until a release with cookieless support is tagged `latest`: then
 * this is the one line to change (or the pin to drop). Persistent snippets
 * keep the unpinned package, except the ones that call `identify`: it sends
 * nothing in the `latest` release, so they name this one too.
 */
export const COOKIELESS_SDK_VERSION = '0.1.0-beta.68'

const SDK_PACKAGE =
  /@temps-sdk\/(react-analytics|analytics-browser|analytics-core)(?:@[^\s'"`/]+)?/g
const INSTALL_COMMAND =
  /\b(?:npm (?:install|i|add)|yarn add|pnpm add|bun add)\b/
const CDN_TRACKER =
  /(cdn\.jsdelivr\.net\/npm\/@temps-sdk\/analytics-browser)(?:@[^\s'"`/]+)?\//g

/**
 * `text` with every `@temps-sdk` package an install command names, and the
 * tracker's jsDelivr URL, pinned to [`COOKIELESS_SDK_VERSION`]. Imports
 * (`from '@temps-sdk/react-analytics'`) stay as they are.
 */
export function pinCookielessSdk(text: string): string {
  return text
    .split('\n')
    .map((line) =>
      INSTALL_COMMAND.test(line)
        ? line.replace(
            SDK_PACKAGE,
            (_match, name: string) =>
              `@temps-sdk/${name}@${COOKIELESS_SDK_VERSION}`
          )
        : line
    )
    .join('\n')
    .replace(CDN_TRACKER, `$1@${COOKIELESS_SDK_VERSION}/`)
}

/** The command that installs `pkg` with `packageManager`. */
export function sdkInstallCommand(
  packageManager: string,
  pkg: string,
  cookieless: boolean
): string {
  const verb =
    packageManager === 'yarn'
      ? 'yarn add'
      : packageManager === 'pnpm'
        ? 'pnpm add'
        : packageManager === 'bun'
          ? 'bun add'
          : 'npm install'
  const command = `${verb} ${pkg}`
  return cookieless ? pinCookielessSdk(command) : command
}
