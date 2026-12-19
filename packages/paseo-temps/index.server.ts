// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Paseo plugin: run selected agents in a Temps sandbox.
 *
 * Opt an agent in by picking a provider whose id ends in `-temps` (add one
 * to `~/.paseo/config.json`, e.g. `"codex-temps": {"extends": "codex",
 * "label": "Codex (Temps sandbox)"}`) or by labelling it `temps=sandbox`.
 * Everything else runs locally as before.
 *
 * Requires the `temps` CLI on the daemon's PATH, logged in (`temps login`),
 * and the agent's credential in the daemon's environment
 * (`CLAUDE_CODE_OAUTH_TOKEN`, `OPENAI_API_KEY`, …) or a login made inside
 * the sandbox.
 */

import type { PluginServerContext } from '@getpaseo/plugin/server'

import { findTemps, launchWrap, wantsSandbox } from './server/wrap'

export default function contribute(server: PluginServerContext) {
  return server.addHook('agent.open.before', async ({ request }) => {
    if (!wantsSandbox(request.provider, request.labels)) return
    const temps = findTemps(process.env.PATH)
    if (!temps) {
      throw new Error(
        `Agent ${request.agentId} asked for a Temps sandbox, but no \`temps\` CLI is on the ` +
          "Paseo daemon's PATH. Install it and run `temps login`, then restart the daemon.",
      )
    }
    return { ...request, wrap: launchWrap(temps, request.cwd) }
  })
}
