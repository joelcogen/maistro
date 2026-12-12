# Maistro

Maistro turns stories into tested, committed code using Codex, Claude Code, or
Antigravity CLI. It reads stories from AppFlowy, Shortcut, or Vaultite and runs
one story per project at a time. Projects can run in parallel.

See [How Maistro works](HOW_IT_WORKS.md) for scheduling, delivery, and recovery.

## Install and configure

You need Linux, Git, Rust 1.89+, and an authenticated CLI for each provider you
use. Check the [provider requirements](#providers-models-and-effort) and set up
the [MCP connections](#story-sources) for your story sources. PR projects also
need `gh` (GitHub CLI).

```sh
./install.sh
```

The installer builds the binary, installs the user service, and copies example
configuration while preserving an existing `config.toml`. Edit
`~/.config/maistro/config.toml` using [config.example.toml](config.example.toml),
then [validate the configuration and start the service](#start-stop-and-logs).

Each project needs a stable ID, a dedicated local Git checkout, one
[story source](#story-sources), a `mode`, and a `base_branch`. All sources support
[custom status labels](#story-statuses).

Relative configuration paths resolve from the TOML file's directory. `~/`
expands from the home directory of the user running Maistro. Restart Maistro to
apply TOML changes.

Each repository and its linked worktrees must belong to a single project. Maistro
locks each repository for the daemon's lifetime. Reserve these checkouts for
Maistro and preserve interrupted work when restarting.

### GitHub token

Only enabled projects with a named remote require a GitHub token. For a
token-free installation, create `~/.config/maistro/config.toml` before running
`./install.sh` and set `remote = false` and `mode = "master"` on every enabled
project.

For remote-backed projects, create a [fine-grained GitHub personal access token](https://github.com/settings/personal-access-tokens/new)
for the appropriate resource owner and **only the repositories Maistro manages**.
Set an expiration and get organization approval if required. Grant these
permissions as needed.

- **Contents: Read and write** to push commits.
- **Workflows: Read and write** to push workflow edits.
- **Pull requests: Read and write** for PR mode.

The token owner needs permission to push directly to `base_branch` in master
mode. Use PR mode when the repository requires a PR. See
[GitHub's token guide](https://docs.github.com/en/authentication/keeping-your-account-and-data-secure/managing-your-personal-access-tokens).

Paste the token at the installer's hidden prompt. For unattended installation,
supply `MAISTRO_GITHUB_TOKEN` through your secret manager. The installer stores it
in `~/.config/maistro/github-token` with mode `0600` in a `0700` directory.
A reinstall keeps the existing token unless you supply `MAISTRO_GITHUB_TOKEN`,
which replaces it atomically.
To renew it, rerun the installer with a replacement token or remove the old file
and rerun the installer to enter one at the prompt. Keep tokens out of prompts and
Git. To use a different file, set `agents.github_token_file` and create that
private file yourself.

### Custom agent prompts

Copy either or both examples to the root of a project's configured repository
(`repo`), keeping the filenames. Edit the UTF-8 Markdown to fit the project.
Maistro appends each file to its corresponding agent prompt.

- [maistro-coordinator.md](examples/maistro-coordinator.md) shows how to gather
  project-specific requirements for the worker's assignment.
- [maistro-worker.md](examples/maistro-worker.md) shows how to specify local
  checks and repository conventions.

### Providers, models and effort

Set the default provider in `[agents]`. Use `coordinator_provider` to select the
coordinator independently, and `provider` inside a project to select its worker.
Each accepts `codex`, `claude`, or `agy`.

```toml
[agents]
provider = "codex" # Default worker provider and fallback for the coordinator
coordinator_provider = "codex"
coordinator = "gpt-6-luna" # Coordinator
worker = "gpt-6-astra" # Implementation workers
# Optional; omit to preserve inherited configuration/provider defaults.
# coordinator_effort = "low"
# worker_effort = "high"
```

Codex defaults to `gpt-6-luna` for coordination and `gpt-6-astra` for workers.
Claude Code defaults to `haiku` and `opus`, respectively. Antigravity uses the
CLI's configured model when Maistro leaves it unset. Maistro validates model names
against the provider for that role. The CLI checks model and alias availability.

`coordinator_effort` and `worker_effort` are optional. Use the lowercase values
for the selected provider.

| Provider | Effort values | CLI override |
| --- | --- | --- |
| Codex | `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`, `ultra` | `-c 'model_reasoning_effort="VALUE"'` |
| Claude | `low`, `medium`, `high`, `xhigh`, `max` | `--effort VALUE` |
| Antigravity | `low`, `medium`, `high`, `xhigh`, `max` | `--effort VALUE` |

Maistro rejects other values, including empty strings, during validation. Claude
and Antigravity must advertise `--effort` when a role using that CLI sets effort.
Available effort levels also depend on the selected CLI and model. See the
[Codex configuration reference](https://learn.chatgpt.com/docs/config-file/config-reference)
and [Claude effort documentation](https://code.claude.com/docs/en/model-config#adjust-effort-level).

Set `worker` and `worker_effort` independently in `[[projects]]`. Projects using
the default provider inherit either omitted value from `[agents]`. Projects on
another provider start from that provider's model and effort defaults. Dreams
follow their project's worker settings. Managers follow the coordinator provider.

```toml
[[projects]]
id = "backend"
repo = "/work/backend"
appflowy_page = "Backend Stories"
mode = "pr"
base_branch = "main"
provider = "claude"
worker = "sonnet"
worker_effort = "high"

[[projects]]
id = "frontend"
repo = "/work/frontend"
appflowy_page = "Frontend Stories"
mode = "pr"
base_branch = "main"
provider = "agy" # Use the model selected in the Antigravity CLI
```

#### Codex CLI

Use a Codex CLI that supports `exec` with `--json`, `--output-schema`,
`--ephemeral`, and `--ignore-user-config`.

#### Claude Code CLI

Claude Code uses these optional settings in `[agents]`.

```toml
[agents]
# claude = "/absolute/path/to/claude" # Defaults to claude on PATH
# claude_mcp_config = "~/.claude.json"
```

Use an authenticated Claude Code CLI supporting print mode, streaming JSON, JSON
Schema output, session-persistence control, strict MCP configuration, tool and
setting-source controls, and noninteractive permissions. `validate` checks required
flags and `claude auth status` locally. Authenticate with `claude auth login`
before starting the service. Claude mode uses Claude's credentials and
authentication environment.

Configure story servers with **user scope**, for example:

```sh
claude mcp add --scope user --transport http shortcut https://mcp.shortcut.com/mcp
```

Complete OAuth authorization in Claude before unattended use. See
[story sources](#story-sources) for which MCP configuration Maistro reads.

See the [Claude CLI reference](https://code.claude.com/docs/en/cli-reference),
[structured output guide](https://code.claude.com/docs/en/headless), and
[MCP configuration guide](https://code.claude.com/docs/en/mcp).

#### Antigravity CLI

Antigravity uses `agy` on PATH. Set `agents.agy` to use a specific executable.
Use a CLI that supports streaming JSON input and output, JSON Schema, custom
agent profiles, and per-session `--settings`. Sign in with `agy` before starting
Maistro. Validation checks the enabled CLI's flags and runs `agy models` to check
access. See the [Antigravity headless documentation](https://antigravity.google/docs/cli/headless/).

## Project modes

| Mode | Worker responsibility | Successful story status |
| --- | --- | --- |
| `pr` | Create/reuse a story branch, implement, test, commit, push, and open/update a PR against `base_branch`. | Review, with PR link |
| `master` | Implement, test, and commit directly on `base_branch`. Push when a remote is configured. | Done, with commit SHA or link |

`base_branch` can be `main`, `master`, or another branch. You handle CI, merge PRs,
and move reviewed stories to Done.

Projects use `origin` by default. Set `remote` to the name of another Git remote
if needed. For local-only story and dream delivery, use these project settings
and make sure `base_branch` already exists locally.

```toml
mode = "master"
remote = false
```

Maistro tests and commits changes on the local base branch without fetching or
pushing. See [delivery overrides](HOW_IT_WORKS.md#project-modes-and-delivery) for
how to request a PR for an individual story and when Maistro can honor it.

## Story sources

Choose exactly one selector per project. You can mix sources in one daemon.

| Source | Project selector | Default MCP entry |
| --- | --- | --- |
| [AppFlowy](#appflowy-projects) | `appflowy_page` or `appflowy_url` | `agents.mcp_server` (normally `appflowy`) |
| [Shortcut](#shortcut-projects) | `shortcut_workflow`, `shortcut_workflow_id`, or `shortcut_url` | `shortcut` |
| [Vaultite](#vaultite-projects) | `vaultite_base` | `vaultite` |

Set `projects.mcp_server` to use another named entry. Configure each project's
connection for the coordinator provider. AppFlowy and Shortcut dreams also need
the connection in their worker provider's configuration.

| Provider | Where to configure the MCP entry |
| --- | --- |
| Codex | `[mcp_servers]` in `config.toml` under `agents.codex_home` |
| Claude Code | Top-level `mcpServers` in `agents.claude_mcp_config` (defaults to `~/.claude.json`) |
| Antigravity | Top-level `mcpServers` in `agents.agy_mcp_config` (defaults to `~/.gemini/config/mcp_config.json`) |

Changing `agents.claude_mcp_config` keeps Claude's login home in place.
Use separate entries for different source types and dedicate each board,
workflow, or Base to one project.

### AppFlowy projects

Set `appflowy_url` to the board URL or `appflowy_page` to the view's unique name
or ID. Use the URL or ID if the name is ambiguous.

To create a board with Maistro's default states, paste the
[AppFlowy board prompt](prompts/create-board-appflowy.md) into a chat with
AppFlowy tools and supply the parent page when asked.

#### AppFlowy MCP connection

Use AppFlowy MCP's default compact profile (`APPFLOWY_TOOL_PROFILE=compact`).
Polling needs `appflowy_fetch`, `appflowy_database`, and `appflowy_rows`.
The coordinator also needs `appflowy_update` to post results.

Use stdio or streamable HTTP. For HTTP polling, configure authentication in the
MCP entry because the poller connects directly.

| Provider | Stdio keys | HTTP keys |
| --- | --- | --- |
| Codex | `command`, `args`, `cwd`, `env` | `url`, `http_headers`, `env_http_headers`, `bearer_token_env_var` |
| Claude Code | `command`, `args`, `env` | `"type": "http"`, `url`, `headers` |
| Antigravity | `command`, `args`, `cwd`, `env` | `serverUrl` (or `url`), `headers` |

Codex stdio inherits the process environment. Maistro expands `${VAR}` and
`${VAR:-default}` in Claude MCP settings.

See [AppFlowy polling](HOW_IT_WORKS.md#appflowy-polling) for which changes trigger
a coordinator pass.

### Shortcut projects

Select one workflow with `shortcut_workflow` (exact, case-sensitive name),
`shortcut_workflow_id` (positive integer), or `shortcut_url` (an existing workflow
link). Use an ID if the name isn't unique in the MCP connection's workspace.
Use `shortcut_workflow` for names made up of digits.

#### Shortcut MCP connection

Configure the hosted MCP server at `https://mcp.shortcut.com/mcp` and complete
OAuth before starting Maistro. Use the same workspace as your workflow. For Codex,
configure the server in `agents.codex_home`. For Claude Code, use a user-scoped
entry. Maistro uses this connection for story details and updates with either
polling setup. Follow [Shortcut's MCP setup](https://www.shortcut.com/help/integrations/mcp-server/).

#### Read-only API polling (recommended)

Create a **v4 API token** in Shortcut's
[Settings → API tokens](https://app.shortcut.com/settings/account/api-tokens).
Select the intended workspace and grant only **read** access. The token starts
with `sct_r_` (older read-only v4 tokens use `sct_ro_`). A v3 token or a
write-enabled token is not accepted for polling. The
[v4 API](https://developer.shortcut.com/api/rest/v4) is currently beta.

Save the token as the only line of a private file, for example
`~/.config/maistro/shortcut-deecide-token`. Create it with owner-only permissions
before pasting the token; do not put the token in TOML or repository files:

```sh
install -d -m 700 ~/.config/maistro
(umask 077; touch ~/.config/maistro/shortcut-deecide-token)
chmod 600 ~/.config/maistro/shortcut-deecide-token
# Open the file in your editor and paste the read-only token on one line.
```

Add both `shortcut_workspace` (the workspace slug from its app URL) and
`shortcut_token_file` to the project's configuration. Projects in the same
workspace can share a token file. Maistro reopens the file each read cycle, so
you can replace the token while it runs. `maistro validate` checks the local file
and token format. Maistro checks authorization when it reads the workflow.

```toml
[[projects]]
id = "shortcut-service"
repo = "/absolute/path/to/service"
shortcut_workflow = "Agents"
shortcut_workspace = "deecide" # Your workspace slug
shortcut_token_file = "~/.config/maistro/shortcut-deecide-token"
# Or replace the name selector with one of these:
# shortcut_workflow_id = 500005096
# shortcut_url = "https://app.shortcut.com/your-workspace/settings/workflows/123"
mcp_server = "shortcut" # Optional; name of this workspace's entry in the selected CLI.
mode = "pr"
base_branch = "main"
```

If your workflow uses different labels, set [story statuses](#story-statuses).
See [Shortcut polling](HOW_IT_WORKS.md#shortcut-polling) for how Maistro reads
the workflow with either setup.

### Vaultite projects

Enable Vaultite database views. Maistro supports a Vaultite streamable HTTP MCP
endpoint or the local `vau` command. For HTTP, set `url` in the MCP entry and
configure any required authentication there. For local stdio, verify that
`vau query` sees the intended vault from the account that runs Maistro. If the
local command needs an explicit address, set `VAULTITE_URL` in the MCP entry's
environment or Maistro's user-service environment. Vaultite must be available
while Maistro polls.

For Codex with local stdio, add this entry to `agents.codex_home/config.toml`.

```toml
[mcp_servers.vaultite]
command = "vau"
args = ["mcp"]
```

For Claude Code, add this entry to the `mcpServers` object in
`agents.claude_mcp_config`.

```json
{
  "mcpServers": {
    "vaultite": { "type": "stdio", "command": "vau", "args": ["mcp"] }
  }
}
```

Use an absolute path to the `vau` executable if it is outside the service's PATH.
Set `vaultite_base` to a vault-relative `.base` path, such as
`"Projects/Service/Stories.base"`. Create a same-named story folder alongside
the Base, `Projects/Service/Stories` in this example, and filter the story views
with `file.inFolder("Projects/Service/Stories")`. The board view groups notes by
`note.status` and uses `groupOrder` to keep empty lanes visible. Match custom
labels in [story statuses](#story-statuses). To create a Base with the default
workflow, use the [Vaultite Base setup prompt](prompts/create-base-vaultite.md).

#### Vaultite story template

From the Base's Backlog lane, create a note and use **Insert template** to add the
story outline. The **Story template** view links to the shared template. Give the
note a descriptive filename and move it to Ready when it is authorized for work.
Vaultite assigns typed notes an `id`. Keep that ID when moving or renaming a story.

A story is a regular `type: note` with a `status` property and a Markdown body:

```markdown
---
type: note
kind: note
status: Backlog
---

## Description

Quote cells containing commas or double quotes.

## Acceptance criteria

The exported CSV opens in a spreadsheet with the correct cell values.

## Comments
```

Use a story's ID to reference a dependency in the same Base. See
[Vaultite polling and consistency](HOW_IT_WORKS.md#vaultite-polling-and-consistency)
for how Maistro orders stories and records results.

## Story statuses

In `[projects.statuses]`, use the exact labels from the AppFlowy board, Shortcut
workflow, or Vaultite Base. For example, set `in_progress = "In progress"` if
that's how your source spells it. Use a distinct, nonempty name for each enabled
status.
Omitted entries keep the defaults shown in [config.example.toml](config.example.toml).

Set `cancelled = false` to disable Cancelled. In master mode, you can also set
`review = false` to disable Review.

```toml
[projects.statuses]
review = false
cancelled = false
```

See [story behavior and recovery](HOW_IT_WORKS.md#story-behavior-and-recovery)
for what triggers work or stops it, and
[delivery overrides](HOW_IT_WORKS.md#project-modes-and-delivery) for how disabling
Review affects PR requests.

## Manager prompt

Put a UTF-8 Markdown prompt in `maistro-manager.md` at the root of the project's
checkout. If you have a `manager_prompt` TOML entry, move its text into the file
and remove the entry. See [manager runs](HOW_IT_WORKS.md#manager-runs) for when
Maistro runs it.

Set either of these overrides in the existing `[[projects]]` entry:

```toml
# manager_model = "gpt-6-luna"
# manager_effort = "medium"
```

Omit either override to inherit the corresponding coordinator setting from
`[agents]`. The manager uses the coordinator's provider. Keep secrets out of the
prompt.

## Dreams

Put UTF-8 Markdown instructions in `dreams/` at the root of a project's checkout.
Maistro runs the `.md` files in alphabetical filename order, one worker invocation
per file. For symlinks to regular files, Maistro uses the link name for ordering
and reads the target for instructions. Use prefixes such as `01-` and `02-` to set
the order.

By default, Maistro checks during the `03:00` minute in the daemon's local
timezone. Set `orchestrator.dream_time` to change that minute.

```toml
[orchestrator]
dream_time = "03:00" # HH:MM in the daemon's local timezone
```

See [daily dream phases](HOW_IT_WORKS.md#daily-dream-phases) for eligibility and
delivery.

To enable the [test pruning](examples/dreams/prune_tests.md),
[documentation review](examples/dreams/documentation_style.md), and
[deployment](examples/dreams/deploy.md) examples in a Maistro checkout, create
these links. Git ignores the local `dreams/` directory.

```sh
mkdir -p dreams
ln -s ../examples/dreams/prune_tests.md dreams/01-prune-tests.md
ln -s ../examples/dreams/documentation_style.md dreams/02-documentation-style.md
ln -s ../examples/dreams/deploy.md dreams/03-deploy.md
```

## Start, stop and logs

```sh
maistro --config ~/.config/maistro/config.toml validate
systemctl --user daemon-reload
systemctl --user start maistro
systemctl --user stop maistro
systemctl --user restart maistro
systemctl --user status maistro
journalctl --user -u maistro -f
```

Use `systemctl --user enable maistro` to start with the user service manager.
Configure user lingering for operation after logout. `validate` checks local
configuration, repository identities, configured remotes or local base branches,
the active providers' CLI logins, and enabled projects' MCP configuration. It checks
the private GitHub token file when an enabled project uses a named remote. It also
checks the required AppFlowy and Vaultite tools without reading boards.
Remote authentication, board access and push permissions are checked during
operation.

The service runs as your user with `~/.local/bin` and `~/.cargo/bin` in PATH. It
optionally reads `~/.config/maistro/environment` in systemd environment-file syntax.
Configure a user service environment/drop-in for tools installed elsewhere or SSH
agent access; interactive shell startup files apply only to your shell. Maistro
reads the GitHub token file directly.

For foreground diagnostics:

```sh
maistro --config ~/.config/maistro/config.toml run
```

SIGINT/SIGTERM stops the coordinator and worker process groups. Use systemd for
unattended operation: `KillMode=control-group` also cleans up descendants after a
daemon crash. After SIGKILL of a foreground daemon, check and stop surviving
child processes before restarting.

Private event and stderr logs live in `~/.local/state/maistro/logs` by default.
They may contain story, code, and tool content. Keep `runtime_dir` outside
managed repositories. It holds logs, OS locks, dream checkpoints, and temporary
invocation files. Maistro deletes result and schema files when an invocation
finishes. You can remove temporary files left by a crash while the service is
stopped. See [story recovery](HOW_IT_WORKS.md#story-behavior-and-recovery).

## Dashboard

The dashboard is off by default. Enable it in `~/.config/maistro/config.toml`,
then restart Maistro.

```toml
[status]
enabled = true
port = 8044
```

Open `http://127.0.0.1:8044/` with the default port. The server listens only on
`127.0.0.1`. If it can't bind at startup, Maistro stops and reports the address
and OS error.

Workers show **Dreaming** during a dream phase. Use **Dream now** on an enabled
project with dream files to request a phase outside the schedule. The dashboard
shows whether it started or why Maistro declined the request. The button also
works through a private reverse proxy. See
[dream eligibility](HOW_IT_WORKS.md#daily-dream-phases).

Use **Run manager** on a project with a [manager prompt](#manager-prompt).
See [manager runs](HOW_IT_WORKS.md#manager-runs) for when the action can start.

See [dashboard data and counts](HOW_IT_WORKS.md#status-page-and-counts) for how
Maistro updates the dashboard and what stale counts mean.

## Migrating the previous version

Stop the old service, then replace the TOML using the new example. Remove obsolete
`state_db`, worktree settings, reviewer settings, worker limits, retry budgets,
Rust `test_commands`, GitHub/CI settings and path/sandbox policies. Set `mode`
and `base_branch` explicitly. Unknown legacy settings produce a migration error.

Remove the obsolete `prompt_file` key and copy the old prompt into
`maistro-worker.md` at the repository root. Put repository-specific test
requirements there too. See [custom agent prompts](#custom-agent-prompts).

Reconcile old story statuses and preserve unfinished worktrees and branches before
starting. Point the project at the checkout containing unfinished work, or bring
that work into its dedicated checkout. Existing PRs in Review remain yours to
handle. Manage stories in their configured source, configuration in a text editor,
and the service through systemd. Rerun the installer to save a fine-grained GitHub
token in the private file used by workers.

## Development

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
python3 -m unittest discover -s tests -p 'test_install.py'
node --test tests/status_ui.test.cjs
cargo build --release --locked
```

UI tests use Node.js 20+ and its built-in test runner. Tests use simulated Codex,
Claude Code, and Antigravity agents, stdio/HTTP MCP fixtures, and local Git remotes.

The dashboard uses [Tabler 1.7.5](https://www.npmjs.com/package/@tabler/core/v/1.7.5).
Cargo embeds the precompiled CSS and MIT license from `src/vendor/tabler-1.7.5`
in the Maistro executable.
