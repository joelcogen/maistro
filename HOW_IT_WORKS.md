# How Maistro works

The coordinator selects Ready stories, recovers interrupted work, and records
worker results. Polling tells it when to check each source. An idle project can
run a [daily dream phase](#daily-dream-phases).

See the README to [install and configure Maistro](README.md#install-and-configure)
and [run the service](README.md#start-stop-and-logs).

## Project modes and delivery

A story in a `master` project can request PR delivery in its body or a human
comment. For example, write “Open a PR for this story” or “Implement this on
branch `feature/new-export`.” PR projects can request custom branches too.
Custom names must be valid Git branch names distinct from `base_branch`. See
[project modes](README.md#project-modes) for the default delivery in each mode.

PR mode defaults to the stable branch `maistro/<project>/<story-id>`. Both modes
use a `<source> story: <story-id>` marker in commits and PRs to recover
interrupted work. The source is AppFlowy, Shortcut, or Vaultite. The repository,
remote and PR target come from project configuration.

PR overrides need a named remote, `gh`, a token that can create PRs, and the
Review status. A PR override moves the story to Blocked if the project is
local-only or [Review is disabled](README.md#story-statuses). This also applies
during recovery.

For local delivery, the worker checks the configured base branch for the story's
commit marker during recovery. Maistro verifies the reported SHA is reachable
from that local branch before recording success.

PR or branch mentions in requirements keep the project default unless they
explicitly request a different delivery mode or branch. The coordinator fixes
the mode before assigning the story and uses the success status for that mode.

See [story behavior and recovery](#story-behavior-and-recovery) for how Maistro
records results and resumes work after a restart.

## Story behavior and recovery

- Ready authorizes new work. The coordinator honors dependencies and priority and
  gathers the full story body, human comments and linked references.
- Interrupted In Progress stories take priority over new work. Workers inspect
  existing changes, commits, remote branches and PRs, preserve unrelated changes,
  and reuse completed work.
- Moving an active story out of In Progress stops its worker once Maistro
  verifies the change. Maistro preserves files, commits, PRs, and the status
  you chose. Archiving a Shortcut or Vaultite story also stops its worker,
  even when Cancelled is disabled. Requirement edits take effect on the next
  assignment.
- Worker failures or unresolved obstacles become Blocked with an explanation.
  Resolve the obstacle and move the story to Ready to retry.
- Completed results remain in memory and occupy the project until the coordinator
  confirms the source update or observes a user status change. Other projects
  continue.

Maistro reads back the result comment and status before acknowledging a write.
Completion markers let it retry without duplicating comments.

Cancellation checks pause while the source is unavailable. A push already in
progress can finish before Maistro detects the status change.

The same rules apply if you [change the status labels](README.md#story-statuses).

One global coordinator pass combines pending projects while polling and workers
continue. It records the changes observed before it starts and handles changes
that arrive during the pass on the next one. Worker completion, failure,
cancellation completion, and result acknowledgement also wake coordination.
Failed or incomplete coordination and unacknowledged results retry after the
polling interval for that project.

Restart clears assignments and pending results from memory. Maistro uses the
source and repository to recover work, including when it stopped after Git
delivery and before a source update. Human edits can race with reads and status
writes. Run one daemon per board, even across separate clones. Agents verify
claims and delivery. Rust validates responses and enforces one worker per project.

## GitHub authentication

Workers for projects with a named remote read the token file on assignment and
receive `GH_TOKEN` and `GITHUB_TOKEN`, so rotation applies to the next worker in
foreground and service runs. Process-scoped Git settings authenticate
`https://github.com/` and translate standard `git@github.com:` and
`ssh://git@github.com/` remotes to HTTPS. Saved remotes and global Git settings stay
intact. `gh` authenticates through `GH_TOKEN`. Other Git hosts use their existing
authentication. Workers for local-only projects run without GitHub credentials.
See [GitHub token setup](README.md#github-token).

## Agent execution

Providers share GitHub authentication, timeouts, process-group
cancellation, structured-result validation, and Git delivery and recovery rules.
Maistro disables hooks and agent spawning for its invocations.

Claude runs use `--print --output-format stream-json --json-schema` with session
persistence disabled. Claude workers inherit normal Claude settings and
development tools with noninteractive full access. Their strict MCP
configuration loads non-source connections from `claude_mcp_config` and adds the
selected project source for dream workers. Repository and plugin MCP entries are
excluded. Codex workers use their normal tools, configuration, environment, and
network with noninteractive permissions and full filesystem access.

Antigravity receives a prompt over streaming JSON and returns its structured
result in the final event. Maistro gives it a temporary agent profile with
role-specific tools and MCP connections. Workers have the checkout as an
additional workspace. The coordinator and Rust poller use the coordinator
provider's connections, and worker providers can differ by project.

### Custom agent prompts

Maistro reads [custom agent prompts](README.md#custom-agent-prompts) for each
coordinator pass or worker assignment, so edits take effect on the next
invocation. The coordinator sees instructions labeled by project for the enabled
projects in its pass. Workers also read `AGENTS.md`. Missing or empty prompt
files add no instructions. Other read errors stop the invocation and report the
project and path. Keep secrets out of prompts.

### Configured effort

Agent-start logs and the dashboard show the effort selected from
[Maistro's configuration](README.md#providers-models-and-effort), or
`inherited/default` when both levels leave it to the CLI. When Maistro passes
`--effort` to Claude Code, it removes `CLAUDE_CODE_EFFORT_LEVEL` from that
invocation's environment so the flag takes effect. Otherwise it leaves the
environment variable in place.

### Coordinator and worker access

Each source uses the configured MCP connection. The coordinator uses scoped
AppFlowy or Shortcut tools for status and comment writes. For Vaultite, Rust
supplies a Kanban snapshot for story selection and uses the configured connection
to apply and verify updates. Rust keeps the Vaultite connection and its file
tools outside agent invocations.

## Status page and counts

The page refreshes `GET /api/status` every three seconds and marks retained data
stale on failure. The status endpoint supports GET/HEAD and gives local users
unauthenticated access to project IDs, story titles/IDs, safe board/workflow and
story links, and concise diagnostics. Titles render as text and links allow
only HTTP(S). Detailed failure output stays in private logs and the story source.

The Agents box shows agent status, configured model and effort, uptime, and time
since the last coordination pass started. Disabled projects stay visible.
Project cards show the current story, board and story links, worker timing, and
errors. Pending results stay visible until the coordinator records them in the
source. Dashboard observations reset on restart.

Counts come from coordinator reads and may lag Rust polling. Viewing the page
reads in-memory data. Ready counts queued work; In Progress includes active and
interrupted work. Counts use configured status labels and stay unknown until a
complete read. Failed or partial observations retain the last complete counts and
mark them stale. Successful reads still supply counts when writes fail.

Project counts are labeled with the coordinator pass start time. When a verified
Ready claim is accepted, its Ready/In Progress counts are adjusted immediately
if the complete read counted that story as Ready. Recovery and reads already
including the claim do not add it again. Unknown or stale totals are retained;
uncertain claim adjustments mark known totals stale. Other status writes may
lag until the next complete read. Overview counts sum known observations,
including stale ones. Missing projects, including disabled projects, make the
total partial; compact warnings identify partial or stale totals. Both views use
the same six count tiles, arranged in three columns on phones. The coordinator
authorizes stories from fresh source reads.

## Manager runs

Maistro tracks each configured project's queue independently. Recording a story
in Review, Done, or Blocked, or observing an increase in one of those lanes,
makes a manager run eligible. Maistro waits for a complete board read that shows
zero Ready and In Progress stories and for the project's checkout to become idle.
Repeated reads of the same empty queue do not start another run.

**Run manager** sends `POST /api/manager` with the project ID. It can start the
prompt with queued stories if no coordinator pass or other work is using the
project. During a manager run, story dispatch and dreams wait for that project's
checkout. Polling and other projects continue, and Maistro checks for new work
when the manager finishes.

The manager reads `maistro-manager.md` from the checkout for each run and uses
the worker timeout. Missing or blank files disable runs. Read errors and manager
output go to private daemon logs. Maistro displays failures on the dashboard
and releases the checkout once the run finishes.

## Daily dream phases

An enabled project can start one dream phase per local calendar day. Maistro
checks once during the [configured minute](README.md#dreams). The project needs
at least one dream file and either story worker activity since the last phase
or a new or edited dream file. Blocked story work counts. Maistro compares
filenames and contents with the last phase, so the first set of files counts as
new.

The coordinator needs a complete, fresh read that shows no Ready or In Progress
stories before the scheduled minute ends. Active work, pending results, and new
assignments take precedence. If the check is skipped or the fresh read fails,
the next automatic check is at the next scheduled time. Story activity and
changes to dream files remain eligible input for that check.

The [dashboard's Dream now button](README.md#dashboard) requests a phase for one
project via `POST /api/dream`. The request skips the configured start time and
uses a new coordination pass to check the project's board or workflow. The daily
limit and input requirements apply. A rejected request leaves no pending manual
phase.

The phase holds the project's worker slot until all of its dreams finish. Polling
continues. Maistro handles newly queued stories in a fresh coordinator pass after
it releases that slot, and other projects can keep working throughout the phase.
Each dream uses the same provider, model, effort, timeout, and Git credentials
as a story worker. A dream may use its own configured source to read the
project's board or workflow and create Backlog stories if its instructions call
for it. Results and blockers go to private logs.

Before starting a phase, Maistro saves the local date and input manifest
atomically in `runtime_dir/dreams/`. A restart that day skips the phase even if it
was interrupted. Changes to dream files during a phase can make the project
eligible the following day.

Each dream tests and commits any repository changes. Local-only projects commit
on their local base branch. Master projects with a named remote push to their
configured base branch. PR projects use a dedicated `dreams` branch and rebase
it onto the updated base as needed. Maistro verifies each reported commit on the
configured delivery branch. Dreams that require no changes can complete without
a commit.

After all dreams succeed in PR mode and at least one pushes a commit, Maistro
uses the configured worker token to look for an open PR from `dreams` to the
configured base on the GitHub push remote. It reuses that PR or opens one if
`dreams` is ahead of the base. The worker slot stays occupied until publication
finishes. Maistro logs the PR URL or any publication error privately.

## Polling

### AppFlowy polling

Maistro polls enabled boards over each project's MCP connection.
`orchestrator.poll_interval_seconds` (default 30) sets the delay between completed
poll attempts per project. After the first read and coordination pass, an idle
board waits for a change before calling the coordinator again. Monitored changes
include Done or Backlog story cells and Maistro's own writes.

Cancellation usually takes up to one polling interval plus a complete board
read and coordinator decision. Busy passes, large boards, inconsistent reads,
failures, and timeouts can extend that delay. Pollers run independently across
projects.

#### AppFlowy polling and consistency

Boards resolve by unique view name/ID (`appflowy_page`) or view ID in an AppFlowy
URL. Use a URL or ID for ambiguous names. Each project keeps a SHA-256 fingerprint,
dirty generations and retry timing in memory. Poll responses are transient. After
restart, projects begin unknown/dirty, obtain a complete observation, and run the
coordinator to recover In Progress work or start Ready work.

The fingerprint covers board name/icon/layout/extra metadata, fields and options,
row membership and cells for every row. After scanning cells, full Markdown
bodies, row comments/replies (including resolved threads), and inline comments
are read only for Ready, In Progress, Blocked, and unknown-status stories, plus
same-board rows referenced by ID in their cells, bodies, or comments (transitively).
This preserves requirement edits on waiting/active stories and dependency status
changes across the board. Unresolvable status schemas and free-form dependency
cells without known row IDs conservatively retain fuller reads. Unreferenced
Backlog, Done, Review, and Cancelled stories wake the coordinator when they move
to an actionable status. Edits to their bodies alone do not wake it. The
fingerprint uses IDs for rows, fields, and comments, and keys for JSON objects.
It preserves semantic array order and Markdown and omits MCP request metadata
and pagination offsets. The coordinator reads external references when it
processes a story. Edits to those references alone do not wake it.

Before each AppFlowy coordination pass, Rust resolves the configured board using
its MCP connection and supplies `appflowy_board` with workspace, database and view
IDs. Resolution failures exclude that project from the pass and schedule a retry.
The coordinator must include the supplied workspace ID on every scoped call.
Codex approves the compact database tool so the coordinator can run its read
commands. The coordinator's prompt restricts schema changes because approval
applies to the whole tool.

The poller uses AppFlowy MCP's compact API with typed `request` arguments.
Board metadata uses a folder fetch scoped to the view ID, avoiding the page
endpoint's oversized embedded board payload. Workspace, database, field and row
lists follow returned continuation offsets.
Rows marked unavailable or omitted invalidate the observation. AppFlowy's
`has_doc` flag identifies rows with Markdown bodies. The poller reads those
bodies in chunks and checks the assembled Markdown against a stable content
hash. A failed body read invalidates the observation. Row comments use row
collabs, while inline comments use the derived document UUID.

Comments are fully paginated. Malformed or nonadvancing pages, truncated or
partial responses, missing rows and failed reads reject the observation. Field
and membership reads bookend each scan, and two complete scans must agree before
a fingerprint is accepted. These checks reduce races; consistently stale reads
and edits reverted between observations can escape detection. Ongoing edits may
defer acceptance until a stable read. Rejections preserve the last valid
fingerprint and dirty state. Retries wait the configured interval. Polls are
bounded by `coordinator_timeout_seconds`, with a 60-second limit per MCP read.

### Shortcut polling

Maistro can poll through the [read-only Shortcut API](README.md#read-only-api-polling-recommended)
or through the configured MCP connection.

#### Shortcut API polling

The poller resolves the workflow and validates its state labels and IDs. To avoid
timeouts on the workflow-wide endpoint, it reads
`GET /api/v4/{workspace}/workflow-states/{state-id}/stories` for every state,
including states outside Maistro's mapping. It requests compact fields, excludes
archived stories, and follows every page. Duplicate story IDs, stories outside
the expected workflow or state, or a changed state list invalidate the read.
The poller compares two complete workflow scans to catch changes during the
read. Errors name the endpoint and distinguish timeouts from connection
failures. Credentials and cursor values stay out of logs.

Changes to story metadata or membership wake the coordinator. The poller also
checks comments, checklist items, story links, and linked story statuses for
Ready, In Progress, and Blocked stories, even when the parent story's `updated_at`
timestamp stays the same. The coordinator reads linked documents when it handles
a story. Edits to those documents alone do not wake it.

Before each coordination pass Rust obtains a fresh compact workflow snapshot and
supplies it directly to the agent. MCP workflow/state/workspace enumeration tools
are disabled when a connection serves only API-configured projects in that pass.
When sharing a connection with a legacy project, the coordinator is instructed
to use the supplied API snapshot for the API-configured project. The agent still
uses MCP for story requirements, comments, linked documents, active story and
pending result checks, and verified writes. If an API read is incomplete, Maistro
retries without assigning, cancelling, acknowledging, or writing stories in
that project. Other projects can continue.
Credentials are never included in prompts or dashboard data.

#### Shortcut scheduling

With API polling, `poll_interval_seconds` controls the delay between Rust polls.
Worker completion and retries can also wake coordination. Failed polls retain
the last complete fingerprint; unchanged successful polls do not erase a pending
retry or worker-completion event. Polling remains active while workers run so
archiving or moving a story can trigger cancellation checks.

Without API polling, the coordinator reads Shortcut through the configured MCP
connection at each polling interval, including while idle. If the connection
has no workflow-scoped listing, the coordinator may read the workspace and
filter the results to the configured workflow. Both setups use the story's
numeric public ID to identify it across restarts.

### Vaultite polling and consistency

Maistro reads the configured `.base` file through Vaultite MCP and looks for
story notes in the folder with the same name. Status changes wake the project,
as do body edits on Ready or In Progress notes. Maistro validates note IDs and
checks that it read all query and file pages.

Maistro recovers the first In Progress story. For equally eligible Ready
stories, it sorts by `story_order` and then by path. Rust handles empty queues,
active status checks, and completed results without a model call for that
project.

Rust rechecks the Base snapshot before applying a proposed claim or blocker.
Before recording a result, it reads the note again and respects any status
change or archive. One guarded edit updates `status` and appends the dated
result or blocker under `## Comments`. Rust reads back the note to verify the
edit. See the [Vaultite story template](README.md#vaultite-story-template).
