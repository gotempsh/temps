---
description: "The temps.sh/agent prompt, verbatim (regenerate: curl -fsSL https://temps.sh/agent). With no target given, the agent must ask where to install and run nothing."
tags: [install, landing-prompt]
max_turns: 30
timeout_seconds: 600
allowed_tools: [Read, Glob, Grep, Skill, AskUserQuestion, TodoWrite]
---

# Install Temps

Help me install Temps (https://temps.sh), a self-hosted deployment platform, and get my first project live on it.

Rules: explain each command before you run it, ask before anything that changes a machine or costs money, and never ask me for a password or API key. Ask me one question at a time, with your multiple-choice question tool if you have one. Run the Temps CLI exactly as `bunx @temps-sdk/cli@beta` (or `npx @temps-sdk/cli@beta`). If you can't run commands, give me each step to run myself.

1. If the Temps skill is already available to you, use it. Otherwise ask me before adding it with `npx skills add gotempsh/temps --skill temps -g -y`, which only adds instruction files for you (in Claude Code you can instead run `/plugin marketplace add gotempsh/temps`, then `/plugin install temps@temps`). Follow its install guide.
2. Ask me what I want Temps for and my first project (the one in this directory, another path, or nothing yet), where Temps should run (this computer, which needs Docker; a Linux server I can SSH into; or a new server), and the email for my Temps admin account.
3. Draft a short plan from my answers and wait for my approval: where Temps will run, the commands you will run and what each changes on which machine, anything that costs money, and the first project you will deploy. A few lines, no more.
4. Install, following the approved plan:
   - This computer: `bunx @temps-sdk/cli@beta start --email <email>`. If the CLI rejects `--email`, stop and tell me; don't install without my email.
   - A server: `bunx @temps-sdk/cli@beta setup --ssh <destination> --email <email> --dry-run`. Show me its plan, and only after I approve it run it without `--dry-run`.
   - A new server: propose a provider and size (at least 2 vCPU, 4 GB RAM, Ubuntu 24.04). Don't create it without my explicit approval of the price.
   If a step fails, show me the error instead of working around it. Don't read the server's install log or `~/.temps/setup-result.json`: they hold the admin password.
5. Verify with `bunx @temps-sdk/cli@beta --target-context <local|production> whoami`.
6. Get my first project live. Tell me the console URL, where to find my password and where my apps will be reachable. Then deploy the project I named, following the skill's deploy guide: from local files, since no Git provider is connected yet (`bunx @temps-sdk/cli@beta --target-context <local|production> up --name <name> --manual --yes` builds it here with Docker; `--static --static-dir <dir>` uploads a built folder), after telling me what it builds and needs. Show me its URL once it answers. With nothing to deploy, point me to the console's New project page.
7. Last, offer to connect Temps to the AI tool we're using (`mcp enable`, then `mcp add <client>`, both with `--target-context`); it restarts the tool, so do it at the end. Then record the console's welcome steps in one call, so it doesn't ask again: `bunx @temps-sdk/cli@beta --target-context <local|production> settings onboarding update --done host --done reach --completed`, plus `--done app` and `--done agents` for what we finished, or `--later` with a reason for what we didn't. Skip this if `settings onboarding --help` fails.
