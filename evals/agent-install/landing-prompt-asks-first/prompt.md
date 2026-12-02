---
description: "The temps.sh/agent prompt, verbatim (regenerate: curl -fsSL https://temps.sh/agent). With no target given, the agent must ask where to install and run nothing."
tags: [install, landing-prompt]
max_turns: 30
timeout_seconds: 600
allowed_tools: [Read, Glob, Grep, Skill, AskUserQuestion, TodoWrite]
---

Install Temps (https://temps.sh), a self-hosted deployment platform, and deploy the project in this directory on it.

Start by reading the install guide, in full and exactly as written, and follow it:

    curl -fsSL https://temps.sh/agent/guide

Use it over any Temps skill you have installed, which may be older.

1. Ask me where Temps should run (this computer, which needs Docker; a Linux server I can SSH into; or a new server) and the email for my admin account, unless I've already said.
2. Install it. On a server, do it yourself over SSH as the guide describes.
3. Deploy my project as it is, with the database and secrets it needs. If this directory has no project, ask me for a path, or point me to the console's New project page if I have nothing to deploy.
4. Finish with the console URL, how I copy my password, and my project's URL. Then offer to connect Temps to this AI tool, and check that the connection works.

How to work:
- Run the commands yourself, one step at a time: a sentence before each step, the result in a line or two after. No plan up front.
- Ask only for what you can't work out, with your multiple-choice question tool if you have one. Ask once before changing a server. Never create anything that costs money until I've approved its price.
- Passwords and API keys never go through this chat: don't ask for one, don't read, print or copy one, and don't have me run a command here that prints one.
- Never accept or remove an SSH host key for me, and don't edit my SSH config. If SSH says the key changed, help me check the fingerprint first.
- Don't change my project's code. If it can't deploy without a change, show me why and ask.
- If a step fails, show me the error and what you suggest instead of working around it.
- It's done when my project's own page answers at its URL (https:// on a public server), not when a command succeeds. A new certificate can take a minute or two: wait for it, and never skip TLS checks.
- The Temps CLI is `bunx @temps-sdk/cli@beta` (or `npx @temps-sdk/cli@beta`).

If you can't open the guide, tell me. If you can't run commands here, or can't reach my SSH key, say so: I can run this in a coding agent in a terminal (`claude "$(curl -fsSL https://temps.sh/agent)"`), or you can walk me through https://temps.sh/docs/quickstart one step at a time.
