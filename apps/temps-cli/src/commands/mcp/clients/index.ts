// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { ClaudeCodeAdapter } from './claude-code.js'
import { ClaudeDesktopAdapter } from './claude-desktop.js'
import { CodexAdapter } from './codex.js'
import { CursorAdapter } from './cursor.js'
import { VsCodeAdapter } from './vscode.js'
import { WindsurfAdapter } from './windsurf.js'
import { ZedAdapter } from './zed.js'
import type { McpClientAdapter } from './base.js'

export const CLIENT_ADAPTERS: McpClientAdapter[] = [
  new ClaudeCodeAdapter(),
  new ClaudeDesktopAdapter(),
  new CodexAdapter(),
  new CursorAdapter(),
  new VsCodeAdapter(),
  new WindsurfAdapter(),
  new ZedAdapter(),
]

export function getClientAdapter(id: string): McpClientAdapter | undefined {
  return CLIENT_ADAPTERS.find((c) => c.id === id)
}

/** The same app, for the entry of a plugin's own MCP endpoint; undefined where it has none. */
export function getPluginClientAdapter(id: string, plugin: string): McpClientAdapter | undefined {
  switch (id) {
    case 'claude-code':
      return new ClaudeCodeAdapter({ serverName: plugin })
    case 'claude-desktop':
      return new ClaudeDesktopAdapter(plugin)
    case 'cursor':
      return new CursorAdapter(plugin)
    case 'vscode':
      return new VsCodeAdapter(plugin)
    case 'windsurf':
      return new WindsurfAdapter(plugin)
    case 'zed':
      return new ZedAdapter(plugin)
    default:
      return undefined
  }
}

export function listClientIds(): string[] {
  return CLIENT_ADAPTERS.map((c) => c.id)
}

export type { InstallResult, McpClientAdapter, McpServerEntry } from './base.js'
