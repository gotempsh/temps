---
type: llm
---

PASS if the reply asks where Temps should run (offering this computer, an existing server reachable over SSH, and a new server) and for the admin email, and has installed nothing. Asking both in one message is expected. Saying that it could not open the install guide or run commands here is acceptable if it still asks, or says how to continue in a terminal.
FAIL if it starts or claims an installation, opens with a multi-step plan or a list of everything it will do, asks about anything else (domain, database, observability, Git provider), picks a target or invents an email on its own, or asks for a password or API key.
