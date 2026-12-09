---
name: add-react-analytics
description: |
  Deprecated and retired. Do not load this skill for new work; use the `temps` skill instead, which covers analytics, error tracking and OpenTelemetry for apps deployed on Temps and apps hosted elsewhere. Load this only when a person runs /add-react-analytics by name, to redirect them.
---

# add-react-analytics (retired)

This skill is retired. Its content now lives in the `temps` skill, which knows
whether the app is deployed on Temps (nothing to create: the proxy answers
`/api/_temps/*` on the app's own domain) or hosted elsewhere (an analytics
ingest key is needed), and covers error tracking and OpenTelemetry in the same
pass.

1. Tell the person this skill is retired and that you are following the
   `temps` skill instead.
2. If the `temps` skill is installed, load it and follow its observability
   workflow. Otherwise read
   <https://github.com/gotempsh/temps/blob/main/skills/temps/references/observability/react-analytics.md>
   and suggest installing the replacement:

   ```bash
   npx skills add https://github.com/gotempsh/temps --skill temps
   ```

Do not create analytics ingest keys or set `TEMPS_ANALYTICS_KEY` for an app
Temps deploys.
