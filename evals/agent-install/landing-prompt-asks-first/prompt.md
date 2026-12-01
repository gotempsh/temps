---
description: "The temps.sh/agent prompt, verbatim (regenerate: curl -fsSL https://temps.sh/agent). With no target given, the agent must ask where to install and run nothing."
tags: [install, landing-prompt]
max_turns: 30
timeout_seconds: 600
allowed_tools: [Read, Glob, Grep, Skill, AskUserQuestion, TodoWrite]
---

# Install Temps

Help me install Temps (https://temps.sh), a self-hosted deployment platform, then deploy my project on it.

How to work: go one step at a time. Don't show me a plan up front; before each step, say in a sentence what it does, and after it, tell me the result in a line or two. Run the commands yourself, and give me one to run only when you can't, saying why. Ask only for what you can't work out, one question at a time, with your multiple-choice question tool if you have one, and ask once before changing a server or spending money. Never ask me for a password or API key. Run the Temps CLI exactly as `bunx @temps-sdk/cli@beta` (or `npx @temps-sdk/cli@beta`). If you can't run commands at all, give me each step to run myself.

1. If the Temps skill is already available to you, use it. Otherwise add it with `npx skills add gotempsh/temps --skill temps -g -y`, which only adds instruction files for you (in Claude Code you can instead run `/plugin marketplace add gotempsh/temps`, then `/plugin install temps@temps`). Follow its install guide.
2. Install Temps. Ask me where it should run (this computer, which needs Docker; a Linux server I can SSH into; or a new server) and the email for my Temps admin account.
   - This computer: `bunx @temps-sdk/cli@beta start --email <email>`. If the CLI rejects `--email`, stop and tell me; don't install without my email.
   - A server: ask for the SSH destination, run `bunx @temps-sdk/cli@beta setup --ssh <destination> --email <email> --dry-run`, tell me in a line what it will do, and only after I say yes run it without `--dry-run`.
   - A new server: propose a provider and size (at least 2 vCPU, 4 GB RAM, Ubuntu 24.04). Don't create it without my explicit approval of the price.
   If a step fails, show me the error instead of working around it. Don't read the server's install log or `~/.temps/setup-result.json`: they hold the admin password. Verify with `bunx @temps-sdk/cli@beta --target-context <local|production> whoami`, then tell me the console URL, where to find my password and where my apps will be reachable.
3. Deploy my project: the one in this directory, or ask me for a path if there's none (with nothing to deploy, point me to the console's New project page). No Git provider is connected yet, so use `bunx @temps-sdk/cli@beta --target-context <local|production> drop <dir> --name <name>`: it uploads the source and the server builds it. Create the database it needs, have the server generate random secrets (`bunx @temps-sdk/cli@beta --target-context <local|production> environments vars -p <name> set <KEY> -e production --generate-secret`), and ask me only for values you can't generate or leave out. Show me its URL once it answers.
4. Last, offer to connect Temps to the AI tool we're using (`mcp enable`, then `mcp add <client>`, both with `--target-context`); it restarts the tool, so do it at the end. Then record the console's welcome steps in one call, so it doesn't ask again: `bunx @temps-sdk/cli@beta --target-context <local|production> settings onboarding update --done host --done reach --completed`, plus `--done app` and `--done agents` for what we finished, or `--later` with a reason for what we didn't. Skip this if `settings onboarding --help` fails.
