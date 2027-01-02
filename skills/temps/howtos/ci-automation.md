# CI automation

Defaults, limits and console screens: <https://temps.sh/docs/ci-cd-setup.md>.

Use `@temps-sdk/cli@beta` and the runtime preflight from [the CLI runtime](../references/cli-runtime.md).

- Store `TEMPS_TOKEN` and `TEMPS_API_URL` in the CI provider's secret store.
- Use a dedicated least-privilege identity and named `ci` context; never copy a
  developer's local `~/.temps` directory into CI.
- Run `whoami` and a read-only project query against the explicit context before
  mutation.
- Record the CLI version and pin the runner version, source revision, project,
  environment, and context. Do not rely on ambient “current” state.
- Keep destructive recovery/cleanup commands out of jobs you write. If the team
  needs one, they add it themselves as a manual workflow with a required
  reviewer and the exact target as an input.
- Keep debug output off around auth and credential operations. Redact logs and
  retain non-secret deployment IDs/status as evidence.
- After deployment, poll a bounded status endpoint and test the deployed health
  URL. Fail CI if the deployment never becomes healthy.
