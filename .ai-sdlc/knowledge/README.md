# Knowledge store

Scored, dated facts that agents and people retrieve just in time (RFC-0053).
Entries live at `<trunk>/<topic>.md` under this folder, one fact per file with
YAML frontmatter. Client and data-room material (`scope: protected`) goes in the
gitignored `.ai-sdlc/knowledge-protected/` instead, never here.

Roots and retrieval settings are in `.ai-sdlc/context.yaml`. Check entries with
`cli-context validate`. The entry schema, ontology and checks are described in
the AI-SDLC docs: docs/operations/knowledge-store.md.
