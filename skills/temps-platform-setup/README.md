# Temps Platform Setup

Provision a self-hosted Temps instance on an explicitly authorized machine,
verify it, and connect it to a named local CLI context through browser device
authorization.

## End-to-end outcome

The skill guides an agent to:

1. confirm the exact host and non-secret installation choices;
2. check `https://temps.sh/deploy.sh` against the checksum temps.sh publishes
   for it, review it, and authenticate its executable dependency chain before
   running anything as root;
3. run a bounded QuickStart, advanced, or local installation;
4. expose only allowlisted non-secret install results;
5. verify the console URL and service health;
6. give the user the CLI login command to run in their own terminal, which keeps
   the approval link and code out of the agent session;
7. once they approved it, verify the named context with `whoami`.

Raw installer output and `setup-result.json` can contain an administrator
password and API key. They remain on the target server and are never copied
into chat. The user approves CLI authentication in their browser; no token, link or
code is pasted.

See [SKILL.md](SKILL.md) for the complete provisioning, authorization, safety,
and platform-configuration workflow.
