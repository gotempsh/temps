// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * What the "Container exec" setting of an environment says for its saved
 * value and for the server it is on. A server whose host policy file denies
 * container exec refuses every session whatever the setting says (ADR-135),
 * so "allowed" alone would promise a shell nobody gets.
 */
export function containerExecLabel(enabled: boolean, refused: boolean): string {
  if (refused) {
    return enabled
      ? 'Allowed here, but refused by this server: no exec or terminal session opens'
      : 'Off. This server also refuses container exec, so turning it on changes nothing for now'
  }
  return enabled
    ? 'Allowed: anyone with containers:exec on this project can open a shell in its containers'
    : 'Off: exec and terminal requests are refused'
}
