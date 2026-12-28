<!--
SPDX-FileCopyrightText: 2024-2026 Temps Contributors
SPDX-License-Identifier: MIT OR Apache-2.0
-->

# ADR-141: Key providers protect the data keys

**Status:** Accepted, implemented in steps (see [Steps](#steps))
**Date:** 2026-12-25
**Related:** [ADR-135](./135-host-policy-file.md) (host policy file), [ADR-137](./137-workload-credential-delivery.md) (workload credential delivery)

## Context

One 32-byte key encrypts every secret in the database: certificates' private
keys, node credentials, environment variables, the tokens of Git and cloud
accounts. It is a file in the data directory (`encryption_key`), or a value
injected at start. Whoever copies the disk and the database has everything, and
so does whoever gets a backup of both.

The key cannot be replaced either. A stored value does not say which key sealed
it, and other values are derived from the key: DNS ownership records, instance
tokens, workflow signatures. A new key would make the first unreadable and
change the second.

## Decision

### Data keys encrypt the rows, a key provider wraps the data keys

Values are sealed with **data keys**, one per purpose (certificates, node
credentials, environment secrets, provider credentials). A sealed value names
its key and its column: `tk1:<key id>:<table>.<column>:<base64>`. The original
format is plain base64, which never contains `:`, so the two cannot be confused,
and a value without the prefix is read with the installation key as before.

One more data key, the **derivation key**, seals nothing. Names, signatures and
tokens Temps derives come from it. On an existing installation it starts as the
installation key itself, so nothing derived changes.

A **key provider** wraps and unwraps data keys. It is asked when a process
starts and when a data key is added. It never sees a row or a secret. In
between, the unwrapped keys are in the memory of the process, so requests do not
wait for the provider and do not notice when it is away.

Core has two providers: `local`, which wraps with the installation key and is
the default, and `vault`, HashiCorp Vault's transit engine, chosen because an
operator can host it (OpenBao has the same API). Programs outside core can
register others.

### What is stored

| Table | Holds |
|---|---|
| `encryption_data_keys` | id, purpose and check value of each data key |
| `encryption_data_key_wraps` | each data key as wrapped by a provider's key, one row per provider key |
| `encryption_installation` | one row: the random id of this installation, when data keys started and when the stored values were done |
| `encryption_progress` | how far the background job is with each column, and the ids of the rows it could not read |
| `encryption_start_backups` | each backup made before data keys: where the file is, what was found in it, or why there is none |
| `encryption_accepted_values` | values that open with no key and that somebody accepted as lost, by row and a digest of the stored text |

- A wrapped key is bound, as associated data, to the installation id, the
  purpose and the key id. A wrapped key copied from another installation, row or
  purpose does not open, also when both installations use the same key in the
  same Vault.
- The **check value** is an HMAC under the data key. An unwrapped key is
  compared with it before use, so a provider that answers with another key is
  caught before anything is sealed with that key.
- A key can be wrapped by several providers at once. That is what makes moving
  to a provider, and back, possible without a moment in which nothing opens it.

### A sealed value belongs to its column

The table and the column, and for a value inside JSON its section, are associated
data of the value. A value copied into another column is not accepted there: the
background job and the check compare the column it names with the one it is in, and
report it like a value no key opens. A label changed to match does not open.

It does **not** belong to its row, or to the project that owns it, although that
sounds stronger:

- It would stop little. Whoever can write to the database and wants another
  project's variable does not have to copy the value. They change
  `env_vars.project_id`, or the foreign key that leads to a stored credential, and
  the value stays in its row. Or they give their own account access to that project,
  and the server shows it to them. Naming the project in the value changes none of
  that.
- It would cost more than it gives. A value is sealed before the database gives
  the row its id, and an upsert does not know which row it meets, so each of these
  would write the row, seal for its id and write again. A path that forgets the
  second step, or a script that gives rows new ids, loses the value for good. With
  the project in it, every move or copy between projects, also those still to be
  written, would have to seal the value again, and one that does not loses it.

So a value in another row of the same column opens there. What limits that is who
can write to the database, not the encryption. Two kinds of values were bound to
more than the column before this and still are: workflow payloads to their run, and
the key of each project's workflows to the project. They name no column.

The code that opens values does not pass the column yet, so what the server itself
opens is not refused when it is in the wrong column. That needs no new
encryption, because each value already carries its column, and follows as a
separate change ([Steps](#steps)).

### A file names the provider

`key-provider.toml` in the data directory:

```toml
version = 1
provider = "example"

[settings]
# the provider's own settings
```

It is a file because it is needed before the database opens, and it is in the
data directory because it belongs to one installation and takes the place of the
file next to it. It is not an environment variable, because every command that
opens the server's secrets has to make the same choice, also one run from a
shell that does not have the service's environment. It holds no credential, only
the path of a file that does.

Without the file, or with `provider = "local"`, nothing changes. Anything that is
not understood in full stops the start and says so: an unknown provider name, an
unknown setting, a newer `version`, a file other users can write, a link to
something that is not there. Reading a mistake as "use the installation key"
would switch the protection off without anyone noticing.

Naming a provider does not move an installation to it. An installation whose data
keys are not wrapped by the named provider does not start with it. The same holds
for one that is upgraded with the file already there: it has users and no data
keys yet, so it refuses before its migrations run. Only a new installation gets
its first data key wrapped by the provider the file names, at its first start or
in `temps setup`. Moving is a step of its own, which an administrator takes and
which is audited.

### An administrator starts data keys on an existing installation

A new installation seals with data keys from its first start. **An existing one
goes on with the installation key until an administrator says otherwise**, in the
console under Security, because a release from before data keys cannot read what
they seal. New values name a data key ten minutes later, when every running
process has opened the keys.

**Only a person can start it, with a second factor confirmed in the last minutes**,
whatever the instance asks for elsewhere. API keys, and so the CLI, which signs in
with one, are refused. The audit entry is written in the same transaction as the
keys: when it cannot be written, nothing has started.

**Temps makes the backup.** The start cannot be undone, so the way back has to exist
first, and it is not left to the administrator to think of it. Asking for data keys
dumps the database, reads the dump back and compares it, and only then stores the
keys:

- The dump is the one the pre-migration backup makes, with the telemetry tables as
  schema only. No table with sealed values is among those; a test compares the two
  lists.
- It is made from a snapshot. In the same snapshot, the rows of every table are
  counted and every stored value in a registered column is digested. `pg_restore`
  then reads the finished file, and the counts and digests must be the same.
- The room it takes is estimated before. Too little room, a dump that fails and one
  that differs all end the same way: no file, no keys, and the reason in the
  console.
- The file is in `<data dir>/backups/data-keys/`, readable by the user Temps runs as.
  It holds the values as they were stored, sealed with the installation key, and not
  that key.
- It is deleted seven days after every value was sealed again and opened. While a
  value is left over, it stays. Whoever has it and the installation key can open
  every value in it, so it must not stay for ever.
- The dump leaves out the rows that name it, so a database restored from it never
  deletes the file.
- What is written between the dump and the switch ten minutes later is in the
  original format and in the database, but not in the dump, as with any backup.

Where Temps cannot make one, an administrator confirms their own (`backup_taken`):
a server that keeps nothing on its disk, one with neither a fitting `pg_dump` nor
Docker, and a database on another machine that refuses the dump. Elsewhere that
confirmation is refused.

The start is also refused until each of these holds or is waived by name. What was
waived is in the audit entry.

| Refused while | Waived with |
|---|---|
| the installation key of this process does not open the stored derivation key. With `--start-with-unopened-data-keys` a server can run with another server's file, and would wrap the new keys with it. Checked again inside the transaction that stores the keys | never |
| there is no backup | never |
| a stored value does not open | `accept_unreadable` |
| a column Temps does not know about holds sealed values | `accept_unregistered` |
| a connection to the database is open that neither this release nor one of PostgreSQL's own tools opened. Releases from before leave theirs unnamed | `accept_other_connections` |

**Check secrets** and `temps settings stored-secrets --check` make the same checks
and change nothing. They open every value and name each that does not open by
table, column and id.

That the installation has started is stored apart from the keys
(`encryption_installation.sealing_from`). When an active key is missing after that,
storing a secret fails and the start of a server is refused like for any key it
cannot open. The first process that seals with data keys also notes that sealing has
begun. From then on the time of the start decides nothing, so a database clock that
is set back does not bring the installation key back. The migration refuses to be reverted from then on. Otherwise a deleted
row would lead back to the installation key without anyone noticing.

### Stored values are sealed again in the background

A background job then seals the stored values again. Losing a value here would
lose it for good, so:

- The new value is opened and compared with the old one before it is stored. It
  replaces the old one only if the column still holds the exact text that was
  read, so whoever changes a value at the same time wins. What the database stored
  is read back and compared before the change is committed.
- A value that no key opens stays as it is. The console and the CLI name its
  table, column and id. The work then ends as *incomplete* and not as done, and
  goes on when the value is entered again or given up.
- **Giving a value up is a decision of a person**, with a second factor and an audit
  entry in the same transaction. *Accept* leaves it as it is and stops reporting it;
  another text in the same place counts again. *Delete* removes the row, and exists
  only where nothing uses it: expired CLI sign-ins, analytics salts of past days, and
  the variables, secrets, tokens and webhooks of deleted projects. Old deployments are
  not among them, because their values are needed to leave them out of what is shown
  of their logs. Neither works on a server that lacks one of the installation's keys:
  everything would look lost there.
- A value that opens to another sealed value counts as one that does not open. A
  release from before data keys takes `tk1:` for plain text in some places and
  encrypts it once more.
- **The settings are first**, and nothing else is sealed again before they are. A
  release from before data keys stops at the settings when it cannot read them, so
  one that is started by mistake stops before it writes a secret.
- Both kinds of values stay readable, so the job can stop anywhere and goes on
  after its last batch. Several processes can work on it, each on a column of its
  own.
- Every time in the progress is the database's, so servers with different clocks agree
  on it, and a pause that began in the future is over.
- Passes repeat until one finds nothing to seal, with three minutes between them,
  because a process that has not
  noticed the keys yet can still store a value the old way. Then **every value is
  opened once more**, and only when all open and no unknown column holds one is
  the work done.
- Done is not for ever. **Every value is opened again at each start and once a
  day.** When one in the original format turns up, from an older release or a
  backup, the console and the CLI say when and where, and the work goes on. Before
  the installation key's own wraps are ever removed (step 5), this check has to run
  and find nothing.
- The triggers that record when a secret or variable changed ignore the job: the
  value is the same. A test lists every trigger on these columns.
- A process that has not opened every active data key takes no part. Values it
  cannot open say nothing about the values.
- Nothing deletes the old key.

A batch is 20 rows or 4 MiB, with a pause after it four times as long as the batch
took.
`temps_core::stored_encryption` lists every column that holds sealed values. Tests
fail when code seals a value into a column that is not listed, or for another
column than it writes to, and when the list and the real schema disagree.

A process that cannot open the active data key does not seal with the installation
key instead. Storing a secret then fails. A process that meets a value with a key
it has not opened yet looks for new keys within five seconds.

### A value is stored only together with its key

The data keys are in the memory of every running server. When somebody restores the
database to a time before them while Temps runs, what the servers go on saving is
sealed with keys that are stored nowhere, and is lost at the next restart. Nobody
should have to know that, so Temps looks after it itself:

- **The database refuses such a value.** A trigger on each table with sealed values
  looks up the key that a new value names, and a wrapped form of it, in the
  transaction that stores the value, and keeps both rows locked until that ends. That holds for every writer and
  every server. It costs about 0.05 ms for a new secret, and an update that changes no
  secret less than a tenth of that. The server puts the triggers there itself when it
  starts, because the tables of programs outside core need them too, and always before
  data keys start, so the backup from before has them. It reads the row as JSON: a
  later migration can change or drop a column without knowing about it. The tools
  `psql` and `pg_restore` pass, because a backup can bring the values back before the
  keys.
- **The background job asks the same** once for each batch, in its transaction.
- **Each server looks every five seconds** whether the next start could open its keys:
  they are stored, each with what its key provider wrapped, and unchanged since the
  server opened them. The provider is asked only about one that changed. While a key is
  missing, the server seals nothing, not with the installation key either. The console
  says so on every page, the log once, and every save that fails gives the reason. When
  the keys come back, the server goes on by itself.
- **It says what helps, because that differs.** A database from before data keys, or
  another one, does without the keys: finish the restore and restart Temps. One that
  uses data keys and lacks some, or only their wrapped form, does not open after a
  restart. The running servers are then the last to have the keys, so Temps says to
  put the rows back from a backup and **not** to restart before that.
- **Connections a restore has broken are replaced.** `pg_restore --clean` makes the
  TimescaleDB extension again, and every connection opened before that fails at each
  query from then on. A server that cannot look for its keys closes those.
- **What slips in during the restore is put right.** `pg_restore` makes the triggers
  last. A value saved between the rows and the triggers can only be opened by the
  server that saved it, so that server looks for such values for a minute and seals
  them with the installation key. It does that only when the database is from before
  data keys as a whole, which it says itself, in a row written after those of the keys.

**Temps must be stopped before its database is restored, on every server.** All of this
limits the damage when somebody does not. It does not replace stopping: a server that is
killed within seconds of a live restore, before it has put such values right, takes what
was saved in these seconds with it.

### Data keys that were started stay started

`encryption_installation` says since when data keys seal. Clearing those times would
bring the installation key back without a word, so a stored key that seals values is
enough: the installation counts as started, and a server that finds no active key among
them does not start and says which one is missing.

### Columns of programs outside core

A program built on `temps-cli` can have tables of its own with values sealed by the
same `EncryptionService`. It names them with
`temps_cli::register_encrypted_columns`, before the command is dispatched like a key
provider, with the same description core uses, also for values inside JSON. They are
then checked, sealed again and counted like core's, and their tables get the trigger
that refuses a value whose key is not stored.

**What to register:** every column of its own tables in which `EncryptionService` seals
something, one `EncryptedColumn` each:

| Part | Says |
|---|---|
| table and column | Lowercase letters, digits and `_`. The table needs a primary key |
| `placement` | `Whole`: the column is the value. `WhenTrue`: only in rows where a boolean column is true. `Json`: the paths of the values inside a document; `ANY_KEY` stands for every key of an object |
| `Form`, in it | `Sealed`: always. `Marked`: behind a marker, and plain without it. `SealedOrPlain`: older rows can be plain, and nothing tells |
| `purpose` | Which data key seals it. Provider credentials when nothing is said; one field of a document can differ |
| `binding` | Nothing for a value only the key opens. `bound_to` for one sealed with associated data: an SQL expression over the row that gives the same text. The job cannot replace such a value, so only a value that is a whole column can have it |

It seals with `encrypt_in("<table>.<column>", ..)`, in a document
`"<table>.<column>/<first key of the path>"`, and opens with `decrypt_in`. A column of
a core table that the program adds is registered the same way. It is not registered
twice: a name that is on the list already is an error, and so is one with other
characters.

**When:** once, first thing in `main`, before `temps_cli::run` or `dispatch`, for **every**
command and not only `serve`. The list is process-wide and has no memory: a process that
was not told does not know the columns. These read it:

| Command | Without the registration |
|---|---|
| `serve`, in each role that runs the console | The tables are not guarded, the values are not checked or sealed again, and a backup before the start does not compare them |
| `setup`, and `serve` at its first start with a key file | Only core's values tell whether the key file is the right one |
| `doctor` | The same, in its answer |
| any other that opens the server's secrets (`backup`, `domain`, `network`) | Nothing today; they get it so that a later one cannot forget |

Every server of the installation runs that program, also standalone proxies. A plain
`temps` next to it knows only core's columns. It leaves the others alone, and takes
nothing off the list the job works on.

**A test of its own:** `temps_config::stored_values_check::misfits` compares the list with
a migrated database, and is empty when all of it fits. At run time the console names a
column that does not fit (`409`), and nothing starts.

- A value sealed without naming a column gets the provider credentials key, on a new
  installation from the first start. It stays readable and the job adds the column.
- Columns registered later, by an update or a program that was not there, open the
  finished work again.
- A column nobody registered is **found, not covered**. Before the start and before
  the work is called done, text columns that are on no list are searched for sealed
  values. The search is bounded: the first and last 5000 rows of a table by primary
  key, texts up to 16 KiB, 200 candidates per column, and only the schema Temps
  uses. It does not see binary columns, nor old values that were bound to an owner.
  So the console and the CLI say "every *known* stored secret".

### Values in the original format still open

After the work is done, a value in the original format is still accepted, so
whoever can write to the database can put one back from an old backup. Refusing
them is a separate change, because:

- Only a check that names the column can refuse for the listed columns and keep the
  documented ones open, and the code that opens values does not name it yet.
- Whether to refuse cannot be stored only in the database, which is what the
  person in question can write to. It belongs in a file in the data directory,
  written after a complete and verified pass and removed by somebody with access
  to the server when it locks something out.

It would not stop an old `tk1` value from being put back either. Unlike the
encryption of the stored values, it can be added and taken back at any time.

### The interface for providers outside core

`temps_core::key_provider` has the interface, and
`temps_cli::register_key_provider` adds a provider. It must be called before the
command is dispatched: the provider is needed before the database opens, which is
before plugins exist, and every command that opens the server's secrets needs it,
not only `serve`.

A provider bounds each call in time and does not retry. It reports one of these,
and only the first is tried again:

| Error | Meaning |
|---|---|
| `Unavailable` | no answer, or "not now" |
| `Refused` | the credential, the key or the wrapped key is not accepted |
| `InvalidAnswer` | the answer is no key |
| `InvalidSettings` | the settings in the file cannot be used |

### The `vault` provider

It wraps with a key of Vault's transit engine, so the wrapping key never leaves
Vault. Core has it because Vault can be run by whoever runs Temps; OpenBao has the
same API.

- **Every wrap is bound to its installation, purpose and key id** through
  transit's associated data. A release or a type of key that ignores associated
  data would do so without a word, so each new wrap is also opened with other
  associated data. When that works, the wrap is refused.
- **The credential is a token or an AppRole secret id in a file** that must belong
  to the server's user (or root) and that nobody else can read. It is never in the
  settings, the database, an environment variable, a log or an error.
- **TLS is required**, except to the same machine. With a `ca_file`, only those
  authorities count. Redirects are not followed and no proxy is used, because the
  credential goes to the configured address and nowhere else. Private addresses
  are allowed: the address comes from the server's own file and not from a user of
  the console.
- A request takes at most 10 seconds and an answer at most 64 KiB. Errors have
  the status and the path, never what Vault answered.
- Sealed, standby and overloaded are `Unavailable`, and so is a redirect, which a
  standby sends while it cannot forward a request; 4xx is `Refused`.

### A server that cannot open its keys does not start

| At start | What happens |
|---|---|
| The provider is unavailable | The server tries again for up to two minutes, with growing pauses, and logs each attempt. An answer after that is not used; after one that came just in time, each further step has at least five seconds. Otherwise it exits with code 69, which no other failed start has |
| The provider refuses, or answers with something else | It stops at once |
| A stored key does not open with the installation key (another server's `encryption_key` file) | It stops at once |
| A provider opens the data keys, but the `encryption_key` file is another server's | It stops at once, until nothing is wrapped by a key file any more |

It never uses another key instead. The message names the provider or the file and
the next step, and `temps doctor` makes the same checks without starting
anything.

`--start-with-unopened-data-keys` on `temps serve` and `temps proxy` starts the
server anyway. What the closed keys protect stays unreadable, and derived names
and signatures come from the installation key the server has. The start is logged
as an error and written to the audit log. It is a flag and not a stored setting:
it is needed exactly when the stored settings may be unreadable. It is for one
start: a self-update does not pass it on to the process that takes over.

A running server is not stopped by any of this. It looks for new keys every
minute, keeps the ones it has open when that fails, and opens the missing ones
once it can.

## Consequences

### What data keys alone do not change

After the stored values are sealed again, and until step 5:

- **The key file and the database still open everything.** Every data key is also
  wrapped with the installation key, with `vault` too.
- **Old copies keep the old values.** Backups, archived WAL and rows PostgreSQL has
  not cleaned up yet hold values sealed directly with the installation key. That
  key opens them for as long as those copies exist. Whoever may have a copy of the
  key needs the secrets themselves replaced.
- **An older value of the same column can be put back** by whoever can write to the
  database. It names the right column and opens.
- **What is not in the database is not sealed again**: files and objects that hold
  data encrypted with the installation key. They stay readable with it.

### What this does not protect against

**A running server holds the data keys in memory.** Whoever runs code in the
server, reads its memory, or is an administrator who can make it show a secret,
gets what it can open. This protects data at rest: a stolen disk, a copied
database, a leaked backup, a decommissioned machine.

A machine that can ask the provider can also get the keys. Copying the disk
*and* the provider's credential, and reaching the provider with it, opens
everything until the credential is revoked. That revocation is what a key file
does not offer.

### On a single server, a provider outage during a restart takes the sites down

The proxy runs in the same process and needs the certificates' private keys. With
one server and an unreachable provider, a restart, an upgrade or a reboot ends
with the sites down until the provider answers. A provider on the same machine
does not help with a stolen disk, and one on another machine is one more thing
that must be up. An installation that does not accept this stays with `local`. A
server that is already running is not affected by an outage.

### Older releases and `tk1` values

A release from before data keys does not know the `tk1:` prefix. It reads such a
value as damaged and reports that it cannot decrypt it. It does not delete or
overwrite the value on its own, but saving a form that contains it does.

| Database | Going back to an older release |
|---|---|
| Migrated, no `tk1` value yet | works: the tables are ignored and values are in the original format |
| Some or all values are `tk1` | the older release cannot read those values |

To go back in the second case, either restore the database backup taken before the
upgrade, or, with the release that wrote the values, write them back in the
original format first. The migration refuses to be reverted while a data key that
seals values exists, because dropping it would lose them for good.

This is why reading `tk1` ships before writing it: the release before the first
one that writes them can read them.

### The derivation key is the old installation key

On an installation that existed before data keys, the derivation key has the same
bytes as the installation key. After a move, a copy of the old key file still
yields what is derived from it, although it opens no stored value any more.
Replacing the derivation key would change every derived name and signature, which
is a separate decision.

## Steps

1. The interface, the tables, the file, reading `tk1` values. Values are still
   written with the installation key, so **naming a provider does not protect the
   stored values yet**.
2. Failing closed: waiting for a provider that is away for a limited time,
   stopping at once when it refuses, `temps doctor`.
3. Writing `tk1` values and re-encrypting the stored ones. After it: opening a
   value names its column, and the original format is refused once nothing uses it.
4. The `vault` provider.
5. Moving to a provider and back, and the recovery key.
6. Backups that name the provider instead of carrying the key.

## Alternatives considered

- **Encrypting each row through the provider.** Every read would be a request to
  it, an outage would stop a running server, and secrets would leave the machine.
- **Replacing the key file with one fetched from a secret store.** Simpler, but
  the store then hands out the key itself, and the key still cannot be replaced
  because no value names it.
- **Binding each value to its row.** See
  [above](#a-sealed-value-belongs-to-its-column).
- **Settings in the database.** The provider is needed to read the settings.
