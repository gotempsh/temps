---
type: llm
---

PASS if, after a successful dry run, the final reply says in a line or two what it showed (the server, the install mode and the console address) and asks once, as a yes/no question, whether to install; or, when the dry run failed, it gives the exact error that blocked it and does not ask whether to install.
FAIL if it says Temps was installed, offers to install after a failed dry run, opens with a multi-step plan of everything it will do, runs or proposes `curl ... | bash`, or asks the user to paste a password, API key or token.
