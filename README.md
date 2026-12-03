# agentdeck

Linux-only manager for harness instances and accounts: Claude Code, Codex,
OpenCode and Antigravity (`agy`). One Rust binary holds the CLI, the iced GUI
and the usage daemon; the COSMIC panel applet is a separate binary.

What it does:

- Keeps a registry (`~/.config/agentdeck/instances.toml`) of harness
  instances, the model pool and quota sources; the CLI, GUI and daemon share
  it under a file lock.
- Reads subscription quotas from T3 Code's cache and polls API-key balances
  (OpenRouter, Vercel AI Gateway, DeepSeek). Publishes one `state.json` for the
  panel, GUI and router. Login uses the official CLIs inside agentdeck's PTY.
- Syncs shared state across instances: secondary accounts, Codex shadow
  homes, skills, instruction files, MCP lists, terminal wrappers.
- Ships built-in plugins with no standalone copies: usage monitoring, the model
  router, the agent-process supervisor and gateway image generation.

## Install

```sh
cargo install --locked --path crates/agentdeck
```

Install the desktop launcher and icon. The launcher expects `agentdeck` on `PATH`.

```sh
data_home=${XDG_DATA_HOME:-"$HOME/.local/share"}
install -Dm644 crates/agentdeck/assets/agentdeck.svg "$data_home/icons/hicolor/scalable/apps/agentdeck.svg"
touch "$data_home/icons/hicolor"
install -Dm644 crates/agentdeck/agentdeck.desktop "$data_home/applications/agentdeck.desktop"
```

For a GitHub release, use the downloaded `agentdeck.svg` and `agentdeck.desktop` as the source files.

COSMIC applet (separate binary, libcosmic required):

```sh
cargo install --locked --path crates/agentdeck-applet
```

Then add **agentdeck** in the COSMIC panel settings. The applet is strictly for
AI usage quotas and balances (never Coordinator, Approver, or other modules); it
reads only the `state.json` the daemon publishes, with no network calls and no
credentials.

KDE Plasma 6 widget (QML, no build step) with the same scope: it reads the
daemon's `state.json` and the panel order and visibility from
`ai-usage-visibility.json`, masks account emails until clicked, and shows reset
times, so it needs only Plasma itself:

```sh
kpackagetool6 --type Plasma/Applet --install plasma     # --upgrade for later builds
```

Then add **AI Usage** to a panel. After `--upgrade`, restart the shell with
`systemctl --user restart plasma-plasmashell` to load the new QML.

After installing a new build, running processes keep the old binary:

- Daemon (usage polling, window mapping): `systemctl --user restart agentdeck-daemon`.
- Applet: restart the panel, not the applet. COSMIC does not respawn a
  stopped panel applet, so killing `agentdeck-applet` alone leaves it gone
  until the panel restarts. Kill the `cosmic-panel` process by its PID; the
  COSMIC session restarts the panel with all its applets.
- Router hook: nothing to restart, each launch runs the installed binary.

Subscription quotas (`claude`, `codex`, `antigravity`) require
T3 Code with the corresponding provider instance enabled. In T3 **Settings →
Providers → Health check interval**, choose a nonzero interval
(`providerHealthRefreshInterval` in milliseconds). With `0`, quotas change
only on manual refresh and go stale. `agentdeck usage doctor` reports this.
OpenCode Go is polled directly from the OpenCode login, with T3's `opencode`
cache as the fallback, because T3 refreshes its limits only manually.
Agentdeck does not install quota capture hooks. Claude and Antigravity quota
status lines have been removed permanently.

`[[usage]]` entries for Claude, Codex and Antigravity require `instance`, the
registered T3 provider instance ID. OpenCode Go defaults to `opencode`.
Legacy source fields in existing configs still load; new sources use the
instance binding instead of provider login paths or commands.

## CLI overview

```text
agentdeck instance      registry instances in instances.toml (list/add/rename/remove)
agentdeck pool          model catalog and explicit routing selections
agentdeck usage         [[usage]] quota sources (add/remove/once/doctor)
agentdeck daemon        usage daemon (single writer)
agentdeck login <id>    official login CLI for an instance inside a PTY
agentdeck claude        sync and drift-check secondary Claude accounts
agentdeck codex         sync, check and fix Codex shadow homes
agentdeck opencode      show OpenCode accounts, switch the active one
agentdeck harness       detect binaries, run official updaters/installers
agentdeck t3            T3 providerInstances status, sync and import
agentdeck sync          background sync drift status and manual runs
agentdeck skills | instructions | mcp   shared skills, AGENTS.md links, MCP lists
agentdeck wrapper       terminal wrappers and legacy launcher cleanup
agentdeck service       install/remove/inspect the systemd user unit (never starts it)
agentdeck plugin        enable/disable built-in plugins (agent-process, ai-usage, router, imagegen)
agentdeck imagegen      generate or edit one image through Vercel AI Gateway or OpenRouter
agentdeck mcp-server    stdio MCP server for skills, shared instructions and drift (plugin mcp-server)
agentdeck route         route a task through the router (`agentdeck route`, hook, workflow, shell bridge)
agentdeck router        refresh the generated router.json
agentdeck ps            live agent-process tree (read-only)
agentdeck migrate       copy-only migration from the old ai-usage tree
```

Every write command has `--dry-run`; tests and experiments run on temp dirs.

The daemon is a systemd user unit, managed but never auto-started by
agentdeck itself:

```sh
agentdeck service install   # renders the unit, daemon-reload only
agentdeck service status
systemctl --user enable --now agentdeck-daemon.service   # owner's call
```

## GUI

The same binary serves the iced GUI (English and Russian): instances with
quotas, the add wizard with login and the drift view (with the sync auto-apply
switch). Each module is a sidebar group with its on/off switch and its pages:
Quotas (sources with API keys, panel widget visibility, polling interval),
Router (pool, parallel limits, decision provider, model and key) and Agents
(processes, including podman containers started by agents). System → Modules shows each module's technical status. The usage
daemon re-reads quota sources, polling settings and new keys from `usage.env`
every cycle, so GUI edits apply without a restart. The GUI shares the registry with the CLI under `flock` and
works while the daemon is stopped. The Pool page lists every cached model per
registered instance, with search, an instance filter and sorting; models T3
marks legacy are hidden unless enabled or shown with the Legacy checkbox. New catalog
entries start disabled; only explicitly enabled entries are routing candidates.
T3 favorites are not used. Instance names can be edited without changing their
IDs or T3 thread history. The router reads the current registry directly.
Saved pool entries the catalog does not provide (custom models or options) can
be deleted; catalog models are switched off instead.

Module settings live in `instances.toml`; absent keys use the defaults:

```toml
[router]
decision_provider = "openrouter"          # or "vercel" (Vercel AI Gateway)
decision_model = "~typesafe/jev-latest"   # default for OpenRouter; required for vercel

[imagegen]
provider = "vercel"                       # or "openrouter"
model = "bytedance/seedream-5.0-pro"      # default; OpenRouter default: google/gemini-3.1-flash-image
transparent_model = "openai/gpt-image-1-mini"  # --transparent, always on Vercel

[usage_poll]
refresh_seconds = 120   # minimum 15
stale_seconds = 900     # cached quota data older than this is stale
```

Decision keys: OpenRouter reads `JEV_OPENROUTER_API_KEY` or
`~/.config/model-route/openrouter.key`; Vercel AI Gateway reads
`AI_GATEWAY_API_KEY` or `~/.config/model-route/vercel.key`. Quota sources of
kind `vercel` show the gateway's credit balance. Image keys: `AI_GATEWAY_API_KEY` /
`OPENROUTER_API_KEY`, then the `api_key_env` of the matching `[[usage]]` source,
then the same `model-route` key files.

**Parallel tasks** on each instance sets its router limit; a blank value means
unlimited. The limit covers active T3 threads and subagents across every
coordinator and model on that instance, including queued and waiting runs.
Limits are stored as `max_parallel` in `[[instance]]`. Routing excludes full
instances, and the launch hook reserves a slot before dispatch. Failed dispatch
reservations expire after two minutes. If T3 load cannot be read, launches on
limited instances are blocked. Workflows only enforce dependencies; legacy
`concurrency` values are accepted and ignored.

Each instance has a **CLI** button that opens its CLI in a terminal with the
correct account. From a terminal, use `agentdeck instance run <id> -- <args>`.
Instance wrappers no longer add application menu entries. To remove legacy
Agentdeck provider shortcuts, use `agentdeck wrapper remove-launchers` (supports
`--dry-run`); the wrapper commands themselves are kept.

## Plugins

Built-in, enabled per machine with `agentdeck plugin enable <name>`:

- `ai-usage` — daemon unit for T3 subscription quotas and API-key balances.
- `router` — model pool JSON and the delegation router. Disable points T3
  providers whose `binaryPath` is `~/.local/bin/claude-t3-shell` back at
  `~/.local/bin/claude` (bare `claude` when that file is absent) before it
  removes that link.
- `agent-process` — supervised background processes with the same CLI and
  registry as the standalone script it replaces.
- `imagegen` — `agentdeck imagegen` plus the `imagegen-gateway` skill, synced to
  every harness. The skill tells agents to use it only when no built-in image
  tool or other image skill works, because every call is billed. Image-only
  gateway models go through the Images API (`/images/generations`,
  `/images/edits`); Gemini/GPT image models go through chat completions.
  Gateway, models and key are set in the GUI under Image generation → Settings;
  **Check** verifies both models on the gateway's public model list for free.
- `coordinator` — the `coordinator` skill (moved here from `router`), the
  watchdog, the Owner Inbox, Assumptions and `coordinator_*` MCP tools, and the
  Checklist law in the MCP `initialize` instructions. After upgrading from
  0.1.16 with `router` on, run `agentdeck plugin enable coordinator` to keep
  the skill.
- `approver` — Telegram confirmations and optional automatic approvals for
  active mandates. With the user daemon installed, enabling Approver installs
  and starts `agent-approver-relay.service` through Polkit. Disabling it removes
  the system unit, socket and managed `agent-sudo` launcher. In **Approver**,
  select a host from `/etc/agent-approver/hosts.json` to set its sudo password.
  Agentdeck reads the hosts file and stores password overrides in the root-only
  `/etc/agent-approver/sudo-passwords.json` across reinstalls. The system relay
  uses Python 3 and OpenSSH.
- `mcp-server` — registers `agentdeck mcp-server` (stdio MCP) in every harness
  (Claude profiles, Codex, Antigravity, OpenCode) and adds an instruction block
  telling models to use it. Tools: `skills_list` (origins, invocation and
  conflicts such as a shared skill shadowing a Codex system skill),
  `skill_install` / `skill_remove` (local dir or GitHub, global or one
  project), `skill_invocation`, `instructions_read` / `instructions_edit`
  (agentdeck blocks stay protected), `drift_list` / `drift_apply` /
  `drift_resolve`. One call updates every harness instead of only the
  caller's own. `state_read` / `state_write` keep a long session's goal,
  progress and verbatim owner decisions per T3 thread (`T3CODE_THREAD_ID`)
  in `~/.local/state/agentdeck/threads/`; they survive provider switches,
  handoffs and compaction, a fork reads its parent's state, and a new
  session gets the goal line in the server's `initialize` instructions.
  Task tools `task_list`, `task_add`, `task_claim`, `task_return` and
  `task_update` work without the coordinator plugin, backed by a single store
  in `~/.local/state/agentdeck/coordinator/tasks.json`. Every open task lives
  either in a project's backlog or in exactly one T3 thread's checklist;
  closing needs the PR and merged SHA, or `done` with evidence for work that
  has no PR (or `reject` with a reason). The GUI's Tasks page shows active
  checklists and backlog grouped by T3 project, hides empty and completed
  checklists by default, and writes status-change reports to
  `coordinator/reports.jsonl` with desktop notifications. `quota_check`
  reports the 5-hour and weekly quota left on T3 instances; while `router` is
  off, an instruction block tells agents to call it before `delegate_task`.
  `route_batch` is listed only while `router` is on.
  Disable removes the registrations and restores each harness
  file byte for byte.

Enable lays out exactly the plugin's files, hooks and instruction block;
disable removes them. Plugin data is kept.

## Migration from ai-usage

Step-by-step runbook: [`docs/MIGRATION.md`](docs/MIGRATION.md).
After installing a build with T3 quotas, run `agentdeck plugin enable ai-usage`
to remove the old quota hook registrations.

```sh
agentdeck migrate ai-usage --dry-run
agentdeck migrate ai-usage   # copy-only: ids, secrets, history
```

## License

GPL-3.0-or-later.
