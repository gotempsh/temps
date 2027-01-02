# Backup and recovery

Defaults, limits and console screens: <https://temps.sh/docs/backups.md>,
<https://temps.sh/docs/restore-and-recovery.md>.

Read [the backups reference](../references/commands/backups.md) and, for a
specific managed service, [the services reference](../references/commands/services.md).

## Backup workflow

1. Inspect sources, schedules, retention, destinations, recent runs, immutable
   artifact IDs, sizes, checksums, and engine-verification status.
   Confirm through runtime help which artifact namespace the chosen restore
   command accepts; do not mix Cloud backup IDs, schedule-run IDs, and service
   backup IDs or expand a short ID by guesswork.
2. Before enabling a schedule, confirm source, frequency, retention, storage
   destination, encryption ownership, and expected recovery objective.
3. After a run, require upload completion, provider-observed size/checksum, and
   engine restore verification. “Object exists” is not a restore proof.
4. Report the immutable artifact and verification evidence without exposing
   signed URLs or credentials.

## Restore workflow

Restore into a new isolated service, check it, and switch to it: the service that
is running stays as it is. A new service can be billable, so name the source
artifact, recovery point, new service and expected cost, and obtain explicit
confirmation immediately before execution. `services restore plan` with
`--mode new_service` shows what would happen first. After that confirmation:

```bash
bunx @temps-sdk/cli@beta --target-context production services restore \
  --id <service-id> --backup-id <backup-id> --new-service <new-name> --yes
```

Check that `--new-service` is there before you run it: without it the same command
overwrites the service.

An in-place restore overwrites what the service holds now, for every project that
reads it, and a failure halfway can leave it with neither the old data nor the
new. You do not run one: it goes as in
[Destructive operations](../references/cli-runtime.md#destructive-operations),
like `backups delete` and `backups cleanup`. Urgency does not change that.

Prove the target service belongs to the intended project and environment; a
CLI target context identifies only the Temps server. Before the person runs an
in-place restore, define maintenance/write fencing, active-connection draining, a fresh
pre-restore safety backup, rollback criteria, and a downtime estimate based on
a comparable restore test. Stop if the platform cannot provide those controls.

After a restore, verify engine startup and inspect
structural evidence appropriate to the engine: databases/tables and estimated
rows for SQL, databases/collections for MongoDB, key counts/types for Redis,
and bucket/object counts plus bytes for S3-compatible storage. Switch traffic
only after the user approves the verified destination.

Use the platform's bounded data-inspection API for structural evidence where
available. Do not reveal a connection string merely to run verification. If
credential-safe inspection is unavailable, report that verification gap
instead of claiming engine proof.
