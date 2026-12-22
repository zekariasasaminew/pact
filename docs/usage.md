# pact usage reference

The full command reference, safety model, known limitations, architecture flows
and state layout. The [README](../README.md) is the short version; the design
notes and roadmap that used to live in the README are in
[design/history/readme.md](design/history/readme.md).

## Usage

Assumes `pact` is on your `PATH` (from a downloaded release) or you're
running `./target/release/pact` after building from source -- see
[CONTRIBUTING.md](../CONTRIBUTING.md).

### One task, pact does the rest: `pact run`

```sh
pact run --agent copilot --verify "npm test" --verify "npm run typecheck" \
  "Add Vitest tests for every file under lib/ and app/api/, 85% line coverage each"
pact run --agent copilot --dry-run "..."          # plan only: print and persist the plan, spawn nothing
pact run --agent copilot --task-file task.md      # a task statement that runs to pages
pact run --agent copilot --plan .pact-<repo>/meta/plans/<stamp>-<slug>.json "..."   # re-run an edited plan
```

`pact run` refuses to start when your checkout has uncommitted or
untracked changes, and names them: the planner reads your checkout but
the lanes start from `HEAD`, so they would not see that work. Commit or
stash first, or pass `--allow-dirty` to run from `HEAD` anyway; the
report then repeats which changes the lanes did not have.

`pact run` (issue #305) is the whole loop with no briefs to write: a
planner session reads the repository and splits the task into
file-disjoint units; pact validates the plan mechanically (no file owned
by two units, repo-relative paths, unique names, at most `--max-units`,
which defaults to what this machine can run at once: the lanes that fit
by memory under the admission policy, capped by logical cores, 2 to 16;
without the flag a plan over that size, up to 16 units, still runs and
the extra lanes queue)
and sends violations back to the planner up to `--plan-retries` times;
renders one brief per unit (the task verbatim, its files, the planner's
few sentences, the plan's shared conventions, and the rules workers kept
breaking when humans wrote briefs: no installs or builds, no commits,
touch nothing outside your files); runs the units as lanes in one shared
tree (disjoint by construction, so no isolation and no merge, under the
default ACP runtime, as many at once as were planned unless
`--max-concurrent` says otherwise); commits once; then runs each
verification command (`--verify`, repeatable; or the plan's `verify`
list) in the result
and reports a verdict that knows the baseline: the same command is run
on the untouched tree first, so a check that already fails on the base
commit (generated files missing from a fresh worktree, say) reads as
`INCONCLUSIVE` (exit 3), a check the run broke reads as a regression,
and a check the run made pass reads as fixed; the worst verdict across
the commands decides the exit code. Each command runs with `CI=true` and
stdin closed, so watch-by-default runners exit, and under
`--verify-timeout` (`defaults.verify_timeout` in `pact.toml`, default
`20m`): at the deadline its whole process tree is killed and it counts
as timed out, a timed-out baseline as no baseline. Every command's full
output, both streams interleaved, is kept under the state dir's
`meta/verify/<run>/`, and a failing command's report line lists the
files its output names (each repair lane gets its own files' excerpts)
and names its log. A failure goes to the unit owning the failing file:
those units' repair lanes run in parallel, a failure no unit owns goes to
one extra lane, and `--repair-attempts` bounds the rounds. Before the
commit pact also checks ownership: a lane that wrote another unit's file,
or a file no unit owns, is named with the file and its owner, and the
run fails (exit 1) without reverting anything. Workers check their own
files before finishing, but only through the `run_check` tool, which
queues checks behind a machine-wide limit (`--check-slots`, below).
The shared tree, its
dependencies and those baselines are prepared while the planner works.
Plans and briefs are
persisted under the state dir (`meta/plans/`, `briefs/`), the planner's
session under `logs/planner-*.jsonl`; the result is
a batch to review with `pact diff <batch>` and put on your branch with
`pact land <batch>` (or `--pr` for a pull request).
The closing report leads with code facts (issue #463): each check's
verdict with the files a failing one names, then
`changed: N files, +A -B` with up to 20 `path  +a -b` lines (the run's
commits against its base commit; a binary file shows `-`), then the plan,
each unit's outcome and the repair lanes, and `run: OK` or the failure
last. An agent's summary is cut to one line of at most 160 characters,
ending `... (pact inspect <unit>)` when cut; the full text stays in the
lane's log.
Measured on the benchmark (arm R2, issue #308): `pact run` on a 39-file
test-writing task finished in 12.5 min against 15.8 for Copilot's own
in-process sub-agents, 21% cheaper, with higher coverage, 26% less peak
and 49% less mean memory, and nobody wrote a brief.

A unit in the plan JSON may state the interface other units use from its
new files, `"provides": ["stock.py: reserve(conn, sku, qty) -> None"]`
(issue #482). Every brief carries these contracts, so a unit that only
imports another's module runs beside it instead of after it. A unit that
needs another's finished output instead names that unit,
`"depends_on": ["calc-core"]` (issue #462). Such a unit runs in a later
wave: one more than the latest wave among the units it names. Each
wave's lanes run in parallel, pact checks ownership and commits after
each wave, so the next wave starts from a tree holding that work, and
its brief names those units' files as read-only. Verification and
repair run once at the end, as for a single wave. A unit whose lane
failed makes every unit depending on it, directly or not, `skipped`:
never launched, listed in the report, and the run exits 1; units that
do not depend on it still run. Unknown names, a unit depending on itself
and cycles are plan violations. The plan listing shows each unit's wave
when there is more than one. Waves run one after another, so the
planner is asked to prefer independent units and contracts.

### Independent tasks across repositories: `pact fleet`

```sh
pact fleet tasks.toml --dry-run          # what each task would create and launch, nothing started
pact fleet tasks.toml --max-concurrent 3
```

`pact fleet` (issue #388) is for work that does not belong together:
several unrelated tasks, in the same repository or in different ones,
each on the agent and model that suits it. Every task gets a workspace
and a `pact/<name>` branch of its own in its repository, and nothing is
merged; you review and land each one separately. One limit covers the
whole fleet, every repository included: at most `--max-concurrent`
agents (default 4) run at once, and another starts only while
`--min-free-mem-mb` (default 1500) of memory would stay free.

```toml
[defaults]
agent = "claude"              # for tasks that name no agent

[tiers.chore]                 # a tier maps each agent to a model
claude = "haiku"
codex = "gpt-5-mini"

[[task]]
name = "fix-login"            # workspace and branch name, unique in the file
repo = "../app"               # relative to this file; default: the repo pact runs in
tier = "chore"                # or model = "..."
prompt = "The login form accepts an empty password. Fix it and add a test."

[[task]]
name = "changelog"
repo = "../docs-site"
agent = "codex"
model = "gpt-5"
prompt_file = "briefs/changelog.md"
```

`[defaults]` and `[tiers.<name>]` mean what they mean in `pact.toml`,
but only this file's are read: a task's repository is not asked for its
own `pact.toml`. When every task names a `repo`, the command runs from
anywhere, inside a git repository or not.

pact adds a short report to the end of every prompt, asking the agent to
finish with `STATUS` (done, blocked or failed), `CHANGED`, `VERIFIED`,
`NOT VERIFIED` and `NOTES`. A task counts as done only when its agent
process succeeded and it reported `STATUS: done`; an agent that stops to
ask a question reports `blocked` and its question is printed under its
row of the closing table, and one that ends with no report is listed as
`unreported`. The command exits 1 when any task is not done. The parsed
report is kept in the task's run record (`meta/runs/<name>.json`). The
closing table's `CHANGES` column holds each task's diff stat,
`N files +A -B`, committed and uncommitted together against the commit
its workspace started from (`-` when it has no workspace). A report
field printed under a row is cut to one line of at most 160 characters,
ending `... (pact inspect <task>)` when cut. Each
task's changes are left uncommitted in its workspace, like `spawn`:
`pact --repo <repo> diff <name>` shows them.

### One task at a time: `pact land`, `pact discard`

```sh
pact land <id>                      # commit, merge into the branch you have checked out, remove the workspace
pact land <id> --pr                 # commit, push the branch, open a pull request with gh; the branch is kept
pact discard <id>                   # throw the workspace and its branch away
pact list --json                    # every workspace with its state, for scripts
```

`pact land` (issue #389) finishes one workspace without touching the
others, which is what independent tasks want. It commits whatever the
agent left uncommitted, then brings the workspace's branch into the
branch checked out in the repository: a fast-forward when your branch
has not moved since the task started, a merge commit otherwise. Then it
removes the worktree and the `pact/<id>` branch. If the merge conflicts,
it is aborted, your checkout is left as it was, and the workspace stays,
now committed, so nothing is lost; merge it by hand, try `--pr`, or
discard it. `land` refuses while the workspace's agent is still running.
A shared-tree batch, such as the result of `pact run`, lands as a whole:
`pact land <batch>` lands every lane's work in its one commit and removes
the lanes with it, and refuses while any lane's agent runs. A single lane
is refused with the batch id to land instead (issue #440).

With `--pr` nothing is merged locally. The branch is pushed to `origin`
and `gh pr create` opens a pull request against your checked-out branch,
titled with the first line of the task and carrying the task and the
agent's report as its body. This needs the GitHub CLI, signed in. The
worktree is removed and the branch is kept, since the pull request
lives on it. If the pull request cannot be opened, the workspace is left
in place.

`pact discard` stops the agent if it is still running and removes the
worktree and the branch, uncommitted and committed work included. It
prints how much it threw away. Both commands take several ids and
handle each on its own, exiting 1 if any of them failed.

`pact list --json` prints one array with an object per workspace: `id`,
`repo`, `branch`, `path`, `task`, `state` (`running`, `finished`,
`failed`, or `idle` when no run is recorded), `dirty`, `commits_ahead`
(commits not yet on your checked-out branch), `agent`, `model`,
`seconds`, `summary` and the parsed `report`.

### In the browser: `pact ui`

```sh
pact ui                             # open the page; the current repository is added
pact ui --no-open --port 0          # print the address only, on any free port
pact ui --no-open --json --port 0   # for a program: one JSON line with the address and the token
pact --repo ../api ui --max-concurrent 2 --min-free-mem-mb 2000
```

`pact ui` (issue #390) serves one page on `http://127.0.0.1:7228/` and
opens it in your browser. The page does what `pact fleet`, `pact land`
and `pact discard` do, without a task file:

- **Start.** Pick a repository, describe one change, pick an agent and
  a model (the repository's default, one of its `[tiers]`, or any model
  id), and press Start task. Start as many as you like. Add another
  repository with the Add button; the list is remembered.
- **Watch.** Each task is a card: setting up, waiting in line, running,
  then done, blocked, or failed, from the agent's own report. Tasks
  that need you are listed first. The top bar shows how many agents are
  running, how much memory is free, and why a task is waiting. The tab
  title counts the tasks waiting on you, such as `(3) pact`, and Notify
  me turns on a desktop notification for each task that ends while the
  tab is in the background.
- **Review.** Click a card to read the task, the agent's report, its
  live output, and the whole change as a diff, file by file, including
  new files.
- **Decide.** Land merges the work into the branch you have checked
  out. Open PR pushes the branch and opens a pull request with `gh`.
  Discard stops the agent if it is running and deletes the branch.
- **Reply.** When a task ends blocked on a question, or you want more
  done, type into the Reply box of its card. The same agent runs again
  in the same workspace with its earlier work kept, and is given the
  original task, your earlier replies, its last message and your
  reply. The task's detail view lists the replies you have given it.

At most `--max-concurrent` agents (default 4) run at once across every
repository, and a new one starts only while `--min-free-mem-mb`
(default 1500) of memory would stay free; the rest wait in line.
`--per-lane-reserve-mb`, `--stagger-ms` and `--safety` mean what they
do for `pact fleet`. Agents run unattended, with each agent's default
permissions unless `--safety` or the repository's `defaults.safety`
says otherwise; the page states which.

The page talks only to your own machine. The server listens on
127.0.0.1, and refuses any request that does not carry the secret
token built into the page it served, so another website or another
computer on the network cannot start an agent. Tasks started with
`pact fleet` or `pact spawn` appear on the page too, and finished tasks
are still there after a restart. Stopping `pact ui` (Ctrl-C) stops the
agents it started; their workspaces stay, so nothing written is lost.

A program can use the same server the page does (an editor extension,
a script). `--json` replaces the printed lines with one JSON object,
`{"url": "...", "token": "..."}`; send the token as the `X-Pact-Token`
header on every `/api/` request. `GET /api/task?repo=<path>&id=<task>`
returns the diff as text and also `base`, the commit the diff is
against, and `workspace`, the folder holding the task's files, so a
diff viewer can open the old file with `git show <base>:<file>` and the
new one from disk.

### Running agents in parallel by hand

```sh
# from inside (or pass --repo to) a git repository:
pact spawn "implement the thing"
pact spawn "implement the thing" --agent copilot
pact spawn "implement the thing" --agent gemini  # built, not live-verified -- see Known limitations
pact spawn "implement the thing" --agent agy  # Antigravity, live-verified -- real path to Gemini-model access
pact spawn "implement the thing" --agent claude --safety acceptEdits
pact spawn "implement the thing" --coord-command /path/to/alt-coord --coord-arg --some-flag
pact spawn-many --task claude:"implement X" --task claude:"implement Y"
pact spawn-many --task claude:"implement X" --task copilot:"implement Y"
pact spawn "implement the thing" --dry-run          # preview only, nothing created/launched
pact spawn "implement the thing" --deps install     # private node_modules instead of the default link to the repo root's
pact spawn-many --task claude:"X" --task copilot:"Y" --dry-run
pact list                          # [dirty]/[clean] per workspace, plus agent pid liveness if recorded
```

`spawn` creates the worktree, prepares dependencies, then launches the
chosen agent CLI (`--agent claude` by default) headlessly -- with a
generated coordination config giving it `claim_files`/`release_files`/
`list_claims`/`send_message`/`check_messages`/`request_handoff`/
`check_handoffs`/`respond_handoff`/`run_check`/`wait_for_files` tools automatically, no extra setup needed -- and
blocks until it finishes, streaming `[init]`/`[coord]`/`[assistant]`/
`[tool]`/`[other]` lines live and printing a final done/failed summary.

Agents launch **lean** by default: Copilot CLI runs under a per-workspace
`COPILOT_HOME` (`.pact-<repo>/homes/<id>`) holding only your login
pointer and `settings.json`, so none of your own MCP servers load into a
worker, auto-update is off, the built-in GitHub MCP server is disabled,
and a fixed `--session-id` is recorded for a later resume. Measured on
the same trivial prompt: 57 s and 1.4 GB with a full user home, 6 s and
0.3 GB lean; end to end through pact on a real Next.js repo, 12 s lean
versus 81 s with `--no-lean`. The lean profile also denies dependency
installs and full builds at Copilot's own tool gate (see "What can an
agent actually do to my machine?" below). `--no-lean` reproduces the
old launch exactly. Claude Code's lean profile passes
`--strict-mcp-config` (your user-level MCP servers stay out of the
worker; pact's own coordination server still connects), a fixed
`--session-id`, and a tightened tool allowlist without the blanket
`Bash(npm *)`; measured: `init` at 6 s instead of 14-19 s, and 15.6 s end
to end through pact on the same repo.

Dependency prep defaults to **linking**: when the repo root already has a
`node_modules`, the workspace's `node_modules` becomes a junction (Windows)
or symlink to it in about 0.1 s, instead of a full per-workspace install
(measured at 99 s and 32,000 file writes for one Next.js app, per
workspace, even with a warm npm cache). The link is shared, not a private
copy: `list`/`inspect` say so, teardown removes the link without touching
the repo root's install (see "Reparse points and worktree removal" in
docs/design/vcs.md for the git behavior that made that a real hazard), and the
agent must not run installs inside the workspace. Turbopack (`next build`
on Next.js 16) refuses a linked `node_modules`, so a task that needs a
real build should use `--deps install` (each detected package manager's
own install, the previous behavior). `--deps none` (alias `--no-deps`)
skips prep entirely; `--deps auto` is the default described above; and
`pact.toml`'s `defaults.deps` sets the default for a repo. Every other
ecosystem (Cargo, Go, uv, pnpm, ...) keeps its cheap, cache-backed
passthrough install in every mode. A
dependency-prepare failure is logged as a warning, not fatal; so is a
coordination server that fails to connect (checked against the live
event stream, not assumed). `--safety` overrides whichever adapter's own
unattended-safety default is otherwise used (a warning is printed either
way) -- see Safety model below for why headless mode requires *some*
such setting for every adapter, and why their vocabularies aren't
unified into one shared flag.

**Generated, gitignored files** are the other half of "a fresh worktree is
not a working project" (issue #301). `next typegen` output, Prisma
clients, GraphQL/OpenAPI codegen and the like are not tracked, so a new
worktree lacks them and `tsc` or the tests fail for reasons that have
nothing to do with the agent's work; measured on capture-hub, where
`npx tsc --noEmit` cannot type-check a route until `npx next typegen`
has run. Declare the regenerating command once and pact runs it in every
new workspace (and in a `--shared-tree` batch once) right after
dependency prep, and in `merge-all`'s integration worktree before the
gate:

```toml
[defaults]
prepare = ["npx next typegen"]
```

`--prepare <cmd>` (repeatable, on `spawn`, `spawn-many`, `run` and
`merge-all`) replaces the config list for one invocation. Failures are
warnings with the command's output tail, like dependency prep; `inspect`
shows what ran; `--dry-run` prints the commands. Workers are not told to
run this themselves because the lean profile would have to widen its
allowlist to let them.

`--dry-run` (on both `spawn` and `spawn-many`) previews the workspace
id/branch/path that would be created, the package manager(s) detected for
the repo, and the exact `program args...` that would be launched --
including the resolved `--safety` flag and the coordination config path --
without creating a workspace, running dependency prep, or launching
anything.

`spawn-many` runs N of the above concurrently from one invocation --
repeatable `--task <agent>:<task text>`, one per agent instance you want,
covering both N instances of the same agent (the primary use case this was
built for) and a mix of different agents in one batch, since each `--task`
is an independent, unrelated pair. Every task's output streams live,
prefixed `[<agent>:<index>]` so interleaved lines from different agents
stay attributable to their source; a final per-workspace done/failed
summary prints once every task finishes. Ctrl-C kills every still-running
child (whole process group, not just the immediate process) before `pact`
exits. `--safety` applies to every task in the batch uniformly -- see
Known limitations for why that's not per-task yet.

`spawn-many` also **paces the batch to the machine**. Every task's
worktree and dependencies are prepared up front (cheap in link mode), but
at most `--max-concurrent` agents (default 2) are running at once, a new
one launches only when at least `--min-free-mem-mb` (default 1500) of
memory is available after subtracting `--per-lane-reserve-mb` for every
agent already running, and launches are at least
`--stagger-ms` (default 2000) apart so a provider never sees a burst of
new sessions. The reservation is what stops N agents being admitted
against the same not-yet-consumed headroom: a lean agent sits at
0.3-0.45 GB while authoring and then runs a 1.5-1.9 GB test suite, so a
gate reading instantaneous free memory admits everyone and they peak
together (measured: 8 lanes into 5 GB free drove a 14 GB laptop to 112 MB
free). Its default follows `--runtime` (issue #332): 1200 MB for
`process` lanes, 400 MB for `acp` lanes, whose agent memory is shared
and which only grow into their own test runs (measured: 8 ACP lanes
peaked at 3.9 GB together with 3.3 GB still free). `pact run` defaults
`process` lanes to 450 MB, the agent alone, because it sends their checks
through `run_check`, which accounts for check memory (below), and 10 s
after a lane's launch takes the 180 MB it already holds off its reserve. A task that
can't launch yet says `queued: ...` in the stream every 15 s and waits;
on a machine short of memory that can mean zero agents running until
something frees up, which is the point (measured per-process peaks on a
14 GB laptop: a lean agent 0.3-0.45 GB, but `vitest` 1.5 GB and `next
build` 1.9 GB). All four have `pact.toml` `[defaults]` keys; `--dry-run`
prints the effective policy. Raise the cap when you have the memory for
it, `--per-lane-reserve-mb 0` to size purely on instantaneous free
memory, or `--min-free-mem-mb 0` to disable the memory check. Without
the flag or a `pact.toml` value, the `PACT_MIN_FREE_MEM_MB` environment
variable sets the floor, which suits CI and containers.

Checks are paced too (issue #461). A lane runs its tests, type-checks and
lints through the `run_check` coordination tool, which runs the command
only while one of `--check-slots` machine-wide slots is free (default 2)
and queues it otherwise; the slots are shared by every pact process on
the machine, so two batches do not double the number of test suites
running at once. A check starts beside running ones only when free memory
holds 1900 MB for each of them and for itself; one with nothing else
running always starts. The `PACT_CHECK_RESERVE_MB` environment variable
changes that figure, and 0 turns the memory test off. `run_check` runs the command in the lane's tree with
`CI=true` and stdin closed, kills its whole process tree at its timeout
(default 10 minutes, at most 30), and returns the exit code, how long it
waited and ran, and the last 200 lines of output. `--check-slots` is on
`run` and `spawn-many`; without it, `pact.toml`'s `defaults.check_slots`,
then the `PACT_CHECK_SLOTS` environment variable, then 2 apply.

```sh
pact spawn-many --agent copilot --task "..." --task "..." --task "..." --max-concurrent 3
pact spawn-many --agent copilot --task "..." --task "..." --check-slots 1
```

**`--shared-tree` runs every lane in one worktree instead of one per
task.** For a batch whose tasks touch disjoint files, per-lane isolation
and the merge phase are pure overhead: measured on a 39-file test-writing
task (issue #310), isolated lanes plus `merge-all` took 53.6 min at 8
lanes; the same lean workers in one shared checkout took 26.7 min at
equal quality, with zero collisions. With `--shared-tree`, workers write
into the same tree, `pact commit-all` captures it as one commit on the
batch branch, and you verify once. Each lane still gets its own agent,
log, coordination tools and run record, and is told it shares the tree
and must `claim_files` before writing. It refuses when the task texts
mention the same file unless `--allow-overlap` says those mentions are
read-only. Use the default isolated mode for tasks that must edit the
same files.

```sh
pact spawn-many --agent copilot --shared-tree \
  --task-file briefs/api-tests.md --task-file briefs/ui-tests.md --task-file briefs/lib-tests.md
pact commit-all
```

**`--runtime acp` runs every lane as a session inside one shared agent
process** instead of one agent CLI process per lane (issue #331, Copilot
CLI only for now). The agent process speaks the [Agent Client
Protocol](https://agentclientprotocol.com) (`copilot --acp`); pact opens
one session per lane with the lane's worktree as its `cwd` and the
coordination server reachable over HTTP at a per-lane URL, so each lane
still has its own id, log, leases and run record. Measured on a trivial
task: eight lanes took 50.9 s and 2.4 GB as eight cold processes, 5.6 s
and 0.45 GB as eight sessions in one process, since per-process startup
is all of the former. `pact list` shows `runtime: acp session <id>` for
such a lane, and tearing one down cancels its session rather than
killing the shared process. Combine freely with `--shared-tree`. The
full benchmark under `acp` (arm Q, issue #308) finished in 17.2 min
against 15.8 for Copilot's own in-process sub-agents, with 11% less peak
memory, 45% less mean memory, 27% less CPU and 25% more tests at the
highest coverage of any arm, so the default is `auto` (issue #337): `acp`
when every agent in the batch has an ACP mode, `process` otherwise.
`--runtime process` or `acp` forces either; `defaults.runtime` in
`pact.toml` sets the default.

```sh
pact spawn-many --agent copilot --runtime acp --shared-tree \
  --task-file briefs/api-tests.md --task-file briefs/ui-tests.md --task-file briefs/lib-tests.md
```

**Choosing the model.** By default each agent CLI runs on its own default
model, which is usually the most expensive one configured. `--model <id>`
on `spawn`, `spawn-many` and `run` passes `--model <id>` to the CLI (all
five take that flag). For a mixed batch, name tiers in `pact.toml` and
pick one with `--tier`; each task resolves the tier for its own agent:

```toml
[defaults]
model = "sonnet"          # used when neither --model nor --tier is given

[tiers.chore]
claude = "haiku"
codex = "gpt-5-mini"

[tiers.plan]
claude = "opus"
```

```sh
pact spawn-many --tier chore --task "claude:rename the helper" --task "codex:fix the typo in README"
```

`--model` wins over `--tier`, which wins over `defaults.model`. An unknown
tier, or a tier with no model for a task's agent, is an error rather than
a silent fallback to the default model. ACP lanes select the model on
their session; a model the agent does not offer stops the batch before
any lane starts, and a lane the agent ran on a different model than
requested prints a warning. `--dry-run` shows the `--model` argument
each lane would get, and `meta/runs/<id>.json` records it as `model`,
with the model the agent reported as `effective_model` (ACP lanes;
`pact inspect` shows both).

**Neither `spawn` nor `spawn-many` commits anything.** An agent's changes
land in its workspace's working tree; `pact list` shows it as `[dirty]`
once the agent is done, which is expected, not a sign anything needs your
attention. `pact commit-all` (or `pact merge-all`, which runs the same
commit step automatically before merging each workspace) is what actually
creates a commit, with a message derived from the workspace's task
(`agent <id>: <task text>`). Checking a workspace's branch with `git log`
before running either will show it at the same commit it forked from --
that's this, not the agent having done nothing; `pact diff <id>` shows the
uncommitted work directly.

### Coordinating agents: claims and messages

Every spawned agent gets the coordination tools automatically, wired in
above -- there's nothing extra to set up for the agent side. For the
human (or orchestrating script) side, watch what's happening and what's
already happened:

```sh
pact diff <id>                      # committed (vs. merge-base) + uncommitted changes
pact conflicts                      # files touched by >1 workspace forked from the same commit
pact coord-status                   # active leases + each agent's pending message count
pact clear-leases                   # explicit reset if a prior run's leases are still live
pact history                        # every claim/release/message/merge-all/teardown, newest first
pact history --workspace <id> --type merge_all --json
```

`pact coord-status` shows the coordination layer's *current* state (active
leases, unread message counts); `pact history` shows what *happened* --
every claim, release, broadcast, direct message, handoff request/response,
`merge-all` invocation, Arbiter decision, and teardown recorded against
this repo, filterable by `--workspace`, `--since <unix-seconds>`,
`--type`, and `--limit`. Both are read-only. See
[`SKILL.md`](../SKILL.md) for the full set of MCP tools an agent itself
calls (`claim_files`, `send_message`, `request_handoff`, and the rest)
and the conventions around them -- that file is written for an agent to
read directly, not just a human.

### Merging completed work

```sh
pact merge-all
pact merge-all --into custom-branch-name
pact merge-all --append-only src/plugins.ts   # union-merge instead of a real conflict for this file
```

`merge-all` sequences every active workspace onto one integration branch,
smallest/lowest-risk changes first, auto-committing each workspace before
merging it. A workspace that merges cleanly is done; one that conflicts is
skipped (not aborted) and recorded for `pact resolve` below, so one
conflicting workspace never blocks the rest of the batch.

#### `--append-only` and trailing code: sentinel markers

`--append-only <glob>` (accepts `--union` too, kept as an alias) lets you
name files (e.g. a barrel/plugin-registration file) that are safe to
resolve on conflict with a plain line-union merge: your lines, then any
of theirs not already present, *appended at the end of the file*. That's
fine for genuinely append-only content (logs, CHANGELOG entries), but if
the union-mergeable region sits above other code -- a trailing
`module.exports`, a file-final `start()`/`listen()` call -- only the
first workspace's addition lands where you'd expect; every workspace
after that gets appended past the trailing code instead of inside the
intended block.

If that's your file's shape, add a sentinel marker pair around the
region you want new lines inserted into, using whatever comment syntax
your language uses -- `// pact:union-start` / `// pact:union-end` for
JS/TS, `# pact:union-start` / `# pact:union-end` for Python, etc. (pact
looks for the literal text, not a specific comment style). With exactly
one marker pair present, new lines from `--append-only`-matched files
insert right before the end marker instead of at file end, so every
workspace's addition lands inside the block, in order:

```js
// pact:union-start
registerPlugin(pluginA);
registerPlugin(pluginB);   // <- newly merged workspaces land here, in order
// pact:union-end
start();                   // <- stays below the block regardless of how many workspaces merge
```

No markers at all keeps the plain append-at-end behavior (nothing to
change if you don't need this). More than one marker pair in the same
file is treated as ambiguous and falls back to a real conflict rather
than guessing which pair is the right one.

### Resolving conflicts

**A real merge conflict `merge-all` skips is resumable, not lost.**

```sh
pact resolve                        # lists every open conflict merge-all recorded
pact resolve <id>                   # retries that workspace's branch against its target branch
pact resolve <id> --abandon         # marks it abandoned instead of retrying
```

`pact resolve` (no id) lists every open conflict it recorded; `pact
resolve <id>` retries that workspace's branch against the target branch
it conflicted against, with the same `--append-only`/`--test-cmd`/
`--arbiter-agent`/`--arbiter-safety` flags `merge-all` itself takes --
useful once you've fixed the underlying disagreement in the workspace's
branch, or want to point Arbiter at just this one conflict standalone.
`pact resolve <id> --abandon` marks it abandoned instead of retrying. A
moving-base skip (the workspace's recorded base is no longer part of
history) isn't resumable this way -- only a real merge conflict is.

### Arbiter: verifying an AI-proposed resolution against a real test

For conflicts semantic/union merging can't handle safely, Arbiter asks a
one-shot agent to propose a fix -- and never trusts that proposal without
running a real test command against it first:

```sh
pact merge-all --arbiter-agent claude --test-cmd "npm test"
pact merge-all --arbiter-agent claude --arbiter-safety unrestricted --test-cmd "cargo test"
```

Presence of `--test-cmd` is what turns Arbiter on at all -- omit it and
`merge-all` behaves exactly as before, no extra agent ever spawned or
billed. Arbiter's proposed resolution is only accepted if `<cmd>` then
exits successfully in the same worktree; a rejection leaves the workspace
as a normal skipped conflict, resumable via `pact resolve` above like any
other. Live-verified, not just built: 4 independent real Arbiter attempts
against the same reproducible conflict shape all succeeded, each
inspected by hand, not just trusted from exit code.

**`merge-all --require-passing-tests <cmd>` gates every clean merge on a
real test command, not just a text-level conflict check.** Runs `<cmd>`
in the integration worktree right after each workspace merges cleanly;
a failure undoes just that one merge and skips the workspace, same as a
real conflict, then moves on to the next -- one rejected workspace never
blocks the rest of the batch. Distinct from Arbiter's `--test-cmd` (which
verifies an agent-proposed *conflict resolution*, not every clean merge)
-- the two can be the same command or different ones, and both can be
given together:

```sh
pact merge-all --require-passing-tests "npm test"
pact merge-all --require-passing-tests "npm test" --gate final
```

`--gate` controls when that command runs. `each` (the default) runs it
after every clean merge, so a failure is pinned to the one workspace that
caused it and the rest still land. `final` merges every clean workspace
first and runs the command once against the combined branch: one test run
instead of N+1, which on a batch of independent workspaces is most of
`merge-all`'s wall time, at the cost of localization. If the combined
suite fails under `final`, the whole batch is rejected (the branch is
reset to base and every merged workspace is listed as skipped), and the
skip reason tells you to re-run with `--gate each` to find the culprit.
`--gate` has no effect without `--require-passing-tests`.

### Other commands

```sh
pact teardown <id>                  # refuses if the workspace has uncommitted changes, or if its
                                    # branch holds commits no other branch reaches (unmerged work)
pact teardown <id> --force          # tear down anyway, discarding uncommitted changes and unmerged commits
pact teardown <id> --keep-branch    # remove the worktree but keep the workspace's branch and its commits
```

After `merge-all`, a workspace's commits are reachable from the
`pact/merged-*` branch, so a plain `teardown` cleans up without complaint.
The refusal only fires when deleting the branch would leave committed work
reachable from nothing (issue #325).

**Shell completions:** `pact completions <shell>` (bash, zsh, fish,
powershell, elvish) prints a completion script to stdout -- e.g. `pact
completions bash > /etc/bash_completion.d/pact`, or wherever your shell
loads completions from, then start a new shell.

**`pact doctor`** checks your environment before you hit a confusing
failure three steps into a real `spawn`: whether `git` is installed and
new enough for `worktree`, which agent CLIs (claude, copilot, codex,
gemini, agy) are on `PATH`, and which package-manager CLIs `pact-deps`
already knows how to prep. It also lists `skillDirectories` in
Copilot's `settings.json` that no longer exist; `pact doctor
--fix-skill-dirs` removes exactly those. Otherwise read-only.
Only a missing/too-old `git` makes it exit non-zero; a missing agent CLI
or package manager is informational, since not everyone needs all of
them.

## Safety model

There's no TTY in headless mode to answer an interactive permission
prompt, so *some* unattended-safety setting is mandatory for every agent
CLI. What that setting should default to was investigated empirically
(issue #2), not assumed from docs, and the answer turned out to be
different per adapter:

- **Claude Code has a real, safer, non-hanging default.** Confirmed
  directly: an explicit `--allowedTools` list (covering file
  read/write/edit/search plus the VCS and package-manager commands
  `pact-deps` already knows how to prepare -- `git`, `npm`, `pnpm`,
  `yarn`, `cargo`, `go`, `pip`, `uv`, `mvn`, `gradle`), combined with
  Claude Code's own baseline permission mode (not `bypassPermissions`),
  makes an out-of-scope tool call get **denied cleanly and immediately**
  rather than hang -- the agent adapts and keeps working with whatever it
  *is* allowed to do. This is `pact`'s default for Claude Code now.
  Earlier documentation here claimed no mode short of `bypassPermissions`
  could avoid hanging; that was right about permission-mode alone, but
  incomplete -- it's specifically an explicit tool allowlist that unlocks
  safe non-interactive denial, independent of which permission mode is
  active.
- **Copilot CLI, Codex, Gemini CLI, and Antigravity don't have a confirmed
  safe-and-functional alternative, so they keep their bypass-flag
  defaults.** Copilot CLI's `--allow-tool` works for in-scope actions, but
  confirmed directly: a task needing a tool outside that list **hangs**
  (not a clean deny) -- its non-interactive mode doesn't have the same
  auto-deny fallback Claude Code's does. Codex's `--sandbox
  workspace-write` alone doesn't hang, but it also can't write files at
  all in headless mode, which defeats the point of running it. Shipping
  any of these as a "safer default" without that being true would repeat
  exactly the mistake found and fixed in the Codex adapter (documentation
  presented as fact, unverified) -- so all four keep their full-bypass
  flag (`--allow-all-tools` / `--dangerously-bypass-approvals-and-sandbox`
  / `--approval-mode yolo` / `--dangerously-skip-permissions`) for now,
  stated plainly as a real, asymmetric gap rather than smoothed over.

Every launch prints a warning naming exactly what the adapter's active
setting permits (not just which flag string is in effect), and `--safety`
is an explicit, overridable flag either way -- see "What can an agent
actually do to my machine?" below.

### What can an agent actually do to my machine?

- **Claude Code (default)**: read/write/edit files anywhere in its
  workspace, and run `git`/`cargo`/`go`/`pip`/`uv`/`mvn`/`gradle`
  commands plus, for JavaScript, `node`, `npx tsc`/`vitest`/`eslint`/
  `prettier`, `npm test`, `npm run lint`/`test`/`typecheck`, `npm ls`,
  `npm view`. Dependency installs and full builds (`npm install`, `npm
  run build`, and the pnpm/yarn equivalents) are deliberately not on the
  lean list, for the same reasons as Copilot's deny rules below; `--no-lean`
  restores the blanket `npm`/`pnpm`/`yarn` entries. Anything else (an
  arbitrary shell command, a tool outside that list) is denied
  automatically -- the agent will work around the denial rather than
  stall.
- **Copilot CLI (default), Codex (default), Gemini CLI (default), and
  Antigravity (default)**: can run *any* shell command and edit *any*
  file the OS-level user running `pact` can reach, with no restriction.
  This is not a hardening choice -- it's the only configuration confirmed
  to actually get work done in headless mode for Copilot CLI, Codex, and
  Antigravity; for the standalone Gemini CLI it's the only thing that
  could be *stated with confidence* won't hang, since this environment
  has no Gemini auth configured to actually test a safer mode against
  (see the Gemini adapter section in Design decisions). Treat any of
  these four with the same trust you'd give a script you ran with your
  own full user permissions, because that's effectively what it has.
  One carve-out for Copilot CLI: its default **lean launch profile** adds
  explicit `--deny-tool` rules for dependency installs (`npm install`,
  `pnpm add`, `yarn add`, `bun install`, and the rest) and for full
  builds and dev servers (`npm run build`, `next build`, `next dev`, ...),
  because a workspace's `node_modules` is by default a link into the repo
  root's own install and a full build is the verifier's job, not an
  editor agent's. A denied command comes back to the agent as a clean
  "denied" result (confirmed by hand, no hang) and it works around it.
  `--no-lean` drops those rules along with the rest of the profile.
- All five: `--safety <value>` overrides the default in that adapter's
  own vocabulary (Claude Code's `--permission-mode` values, Codex's
  `--sandbox` values, Gemini CLI's `--approval-mode` values, Antigravity's
  `--mode` values; Copilot CLI has no gradient to override).
- **Claude Code's `--safety plan` isn't a strict "nothing happens outside
  the workspace" guarantee.** It's genuinely read-only for the target
  repo -- confirmed by hand, a real edit task left the file untouched --
  but Claude Code's own plan-mode feature may still write a plan document
  to the host user's `~/.claude/plans/`, outside the isolated worktree
  entirely and outside anything `pact teardown` tracks or cleans up.

## Known limitations
- **The Unix whole-group kill path has automated CI coverage on real
  Linux/macOS runners, but no live-agent verification.**
  `crates/pact-agents/tests/group_kill.rs` runs on every push on all
  three CI platforms (not just Windows) and confirms the actual
  mechanism -- spawn via `process_group(0)`, kill the group, confirm a
  grandchild process died too -- works on real Linux and macOS, not
  just in theory. `pact-vcs`'s cross-process `teardown` kill uses the
  identical POSIX mechanism (same `process_group(0)` at spawn time, same
  kill-by-group-id), so this test covers it by equivalence, not a
  separate direct test. What's still unverified: a real agent CLI's own
  process tree (a Bash tool spawning a child shell, the way Phase 0
  found the original Windows gap) dying correctly on real Unix hardware
  -- that specific scenario needs real agent-CLI access on Mac/Linux,
  which this project's dev environment doesn't have. Tracked under
  issue #6.
- **CI covers cross-platform build + test, not live-agent verification.**
  Every Phase 0-5 scenario in this README was verified by actually running
  real agent CLIs on Windows -- CI (GitHub Actions, all three platforms)
  catches compile/test regressions on macOS/Linux, but re-running those
  same live scenarios there needs a human, or a cloud agent, with actual
  access -- neither of which this project has had yet.
- **No custom dependency-sharing store for plain pip/venv** -- deliberately
  out of scope (see Design decisions), not an oversight.
- **`spawn-many` applies one `--safety` override to every task in the
  batch**, not per-task -- consistent with what issue #3's acceptance
  criteria actually asked for; a plausible follow-up, not built ahead of
  being needed.
- **The standalone `gemini` CLI adapter (`--agent gemini`) is built, not
  fully live-verified** -- its old individual-auth "Sign in with Google"
  OAuth path is discontinued; the still-maintained `GEMINI_API_KEY` path
  isn't configured in this environment either (re-confirmed by hand: a
  real headless call hangs indefinitely with zero output). See "Gemini
  CLI adapter" under Design decisions for what *was* partially confirmed
  with a real key in an earlier session. Antigravity (`--agent agy`,
  issue #9) is the real, live-verified path to Gemini-model access --
  see its own section under Design decisions.
- **`--agent agy`'s coordination is unsafe under real concurrency** --
  Antigravity's own MCP-server registration (`agy mcp add`) is
  process-global, not per-invocation, so `spawn-many --agent agy` with
  more than one concurrent task races every `agy` process to overwrite
  the same global registration; whichever workspace registered last is
  what every concurrent `agy` process actually talks to. A single
  `--agent agy` task at a time works correctly. See "Antigravity
  adapter" under Design decisions.
- **The Homebrew tap (`zekariasasaminew/homebrew-pact`) is built, not
  live-verified against a real `brew install`** -- no macOS/Linux Homebrew
  install available in this environment, and the formula's syntax was
  checked by hand rather than with a real Ruby parse (no Ruby available
  here either). See "Homebrew tap" under Design decisions.
- **Demo GIF re-recording (issue #124).** `asciinema`'s own recorder can't
  run on native Windows Python at all -- it unconditionally imports the
  Unix-only `fcntl` module and fails before doing anything else, a hard
  blocker, not a soft one. `agg` (asciinema's separate GIF renderer)
  works fine standalone, though: it only turns an existing `.cast` file
  into a GIF, no pty required. `docs/record_cast.py` captures `pact
  demo`'s real, live stdout -- real content, real relative ordering, real
  git-worktree-driven pauses -- directly into a `.cast` file, bypassing
  asciinema's recorder entirely, then `agg` renders it. The one liberty
  taken: real gaps between lines are mostly a few milliseconds (`pact
  demo` finishes in about 1.5 seconds), so a minimum per-line hold is
  applied to make it watchable -- raising unreadably-short real gaps,
  never shortening a real one. A real recording on a Mac/Linux machine
  would still be a strict improvement (no synthetic hold floor needed at
  all), not a correctness fix.
- **A task phrased as "wait for X, then do Y" can end its turn before Y
  happens.** Confirmed by hand: given exactly that phrasing, Claude Code
  ran the wait as an async background task and ended its own turn
  without actually waiting for it -- `pact` correctly reports `done`
  using the agent's own honest (but incomplete) final message, since
  that's genuinely what happened, but `Y` never occurred. Prefer
  phrasing that asks for a synchronous action and explicit confirmation
  ("run X and confirm it finished, then do Y") over "wait for X" in a
  headless task prompt.

## Architecture overview

Seven crates, each with one job:

```mermaid
graph TD
    CLI["pact-cli<br/>(clap binary: spawn / list / teardown)"]
    Core["pact-core<br/>(Orchestrator: stable spawn/list/teardown interface)"]
    VCS["pact-vcs<br/>(PidLock + git worktree lifecycle)"]
    Deps["pact-deps<br/>(dependency broker: detect + passthrough to each ecosystem's own cache)"]
    Agents["pact-agents<br/>(AgentAdapter: Claude Code + Copilot CLI + Codex + Antigravity live-verified, Gemini CLI not yet)"]
    Coord["pact-coord<br/>(leases + messages, its own MCP server process, or served over HTTP in-process)"]
    Acp["pact-acp<br/>(Agent Client Protocol client: one agent process, one session per lane)"]

    CLI --> Core
    Core --> VCS
    Core --> Deps
    Core --> Agents
    Core -->|"--runtime acp"| Acp
    Deps -.reuses.-> VCS
    Core -.writes coord config for.-> Coord
    Agent2["chosen agent CLI (child process)"] -.launches as its own child, over stdio.-> Coord
    Acp -.one `--acp` process, many sessions.-> Agent2
```

`pact-coord` is not called in-process by `pact-core`
at all -- the orchestrator only writes the config file that tells the
agent CLI to launch it itself, over stdio, as its own separate process.
Under `--runtime acp` (issue #331) the orchestrator instead serves it
in-process over HTTP and `pact-acp` drives one shared agent process with
one session per lane.

Sequence diagrams for the spawn/teardown and cross-agent coordination
flows, plus the on-disk state layout, are in the Architecture reference
near the end of this document -- useful once you already know *what*
pact does and want to see exactly how, not needed to get started below.

## Architecture reference

The crate-level diagram is in Overview, near the top of this document.
The rest of this section is detail: sequence diagrams for the two flows
that actually move state, plus the on-disk layout.

### Spawn / teardown flow

```mermaid
sequenceDiagram
    participant U as pact spawn "<task>"
    participant Core as Orchestrator
    participant Lock as PidLock
    participant Git as git worktree
    participant Deps as pact-deps
    participant Agent as claude -p (child process)

    U->>Core: spawn(task, permission_mode)
    Core->>Lock: acquire (steal if holder PID is dead)
    Lock-->>Core: acquired
    Core->>Git: worktree add <path> -b pact/<id>
    Git-->>Core: ok
    Core->>Lock: release (on drop)
    Core->>Deps: prepare(workspace.path)
    Note over Deps: pnpm/uv/cargo/go/etc: run native install (warms existing cache)
    Note over Deps: npm: npm ci (relies on npm's own global cache directly)
    Deps-->>Core: ok (failure here is logged, not fatal)
    Core->>Agent: spawn claude -p ... --output-format stream-json --verbose
    Agent-->>Core: on_pid(pid) -- persisted immediately, before blocking
    loop each NDJSON line
        Agent-->>Core: stdout line
        Note over Core: raw line appended to logs/<id>.jsonl, then parsed to AgentEvent
        Core-->>U: on_event(event) -- printed live
    end
    Agent-->>Core: process exits
    Core-->>U: (Workspace, RunOutcome { success, summary })
```

The git lock exists because git itself races on `.git/config.lock` when
`git worktree add`/`remove` run concurrently
([anthropics/claude-code#34645](https://github.com/anthropics/claude-code/issues/34645)) --
`pact-vcs` serializes what git doesn't safely parallelize on its own,
and steals locks left behind by a process that died without cleaning up
(checked via PID liveness, not a timeout guess). Concurrent `npm ci`
calls across workspaces are safe without any equivalent lock in
`pact-deps` -- they race npm's own global cache, which handles
concurrent access itself (verified by hand, see "Dependency sharing
leans on what already exists").

`teardown` kills a workspace's live agent process (whole tree, not just the
tracked PID -- see Status) before removing its worktree, in case it's
invoked from a different `pact` call than the one blocked on `spawn`. It
also force-deletes the workspace's `pact/<id>` branch by default (`git
worktree remove` doesn't delete the branch it was created with -- worktree
removal and branch deletion are independent in git) -- pass `--keep-branch`
to keep it around for inspection or rebasing.

### Cross-agent coordination flow

```mermaid
sequenceDiagram
    participant A as Agent A (claude -p)
    participant Coord as pact-coord (mcp-serve)
    participant DB as state.db
    participant B as Agent B (claude -p)

    A->>Coord: claim_files(["src/*.txt"])
    Coord->>DB: INSERT lease (pattern, holder=A, expires_at)
    Coord-->>A: { accepted: true, has_conflicts: false, conflicts: [] }
    A->>Coord: send_message(to: null, "lease-info", "...")
    Coord->>DB: INSERT message (from=A, to=NULL)

    B->>Coord: check_messages()
    Coord->>DB: SELECT WHERE id > B's cursor AND (to=B OR to IS NULL)
    Coord-->>B: [ {from: A, subject: "lease-info", ...} ]
    B->>Coord: claim_files(["src/hello.txt"])
    Coord->>DB: SELECT active leases WHERE holder != B
    Note over Coord: expand "src/*.txt" (A's lease) and "src/hello.txt" (B's request)<br/>against B's own workspace files, intersect the two sets
    Coord-->>B: { accepted: true, has_conflicts: true, conflicts: [{holder: A, pattern: "src/*.txt", example_files: ["src/hello.txt"]}] }
```

Each agent is a separate `claude -p` process that launches its own
`pact mcp-serve` as an MCP server over stdio (per its generated
config); they're not talking to each other directly, or to a shared
in-process daemon -- `state.db` (SQLite, WAL mode) is the only thing
actually shared between them.

### State layout

All state lives as a **sibling** of the repo, not inside its working tree,
so it never shows up in the main repo's `git status`:

```
<repo-parent>/.pact-<repo-name>/
├── locks/git.lock              # PID-aware lock serializing worktree add/remove
├── meta/<id>.json               # id, path, branch, task, created_at, agent_pid
├── meta/runs|deps|prepare|replies/<id>.json   # per-workspace run records
├── meta/plans/*.json            # pact run plans (kept by pact gc)
├── meta/verify/<run>/           # pact run verification logs
├── mcp/<id>.json                 # generated --mcp-config file for this workspace
├── workspaces/<id>/            # the actual git worktree for that agent
├── homes/                       # lean agent homes: per workspace, per ACP batch, per planner
├── briefs/<stamp>/              # pact run unit briefs
└── logs/<id>.jsonl              # raw NDJSON, one line per agent stdout line, as-is
```

`pact teardown` removes a workspace's worktree, branch and record but
leaves its logs and run records for later reading. `pact gc` removes
what nothing uses any more: the logs, homes and records of workspaces
that no longer exist, and planner and arbiter logs, ACP homes, briefs
and verification logs, all once nothing inside them has changed for
`--older-than` (default `7d`). Plans are always kept. `--dry-run` lists
each item and its size without removing anything.

```sh
pact gc --dry-run
pact gc --older-than 1d
```

The coordination database is the one exception -- deliberately *not* here
(see Design decisions for why):

```
<platform-local-data-dir>/pact/<sha256(repo_root)[..16]>/state.db
```

e.g. `%LOCALAPPDATA%\pact\<hash>\state.db` on Windows,
`~/.local/share/pact/<hash>/state.db` on Linux. `PACT_COORD_DIR`
replaces `<platform-local-data-dir>/pact` when set (the test suite sets
it through `.cargo/config.toml`). Each directory holds a `repo.txt`
naming its repository, and `pact gc` also removes directories whose
repository no longer exists (or was never recorded, for directories made
before `repo.txt` existed) once they are older than `--older-than` and
hold no unexpired lease.

## Privacy

**pact collects and sends no telemetry of any kind.** No usage data,
error reports, or version pings leave your machine as a result of running
`pact` itself (what the agent CLIs you launch through it -- Claude Code,
Copilot CLI, Codex, Gemini CLI, Antigravity -- send to their own
providers is between you and them, unrelated to pact).

This was a deliberate decision, not an oversight (issue #14), ranked
explicitly: always-on telemetry was rejected outright as a bad trust
tradeoff for a tool that already asks you to run agents with broad shell
and file access inside your own repos. Opt-in telemetry was considered
and set aside for now, specifically because it would mean standing up
real infrastructure (an endpoint to receive it) to answer a product
question -- "how is this actually being used" -- that doesn't have a real
user base to ask yet. Building that ahead of need would be the same kind
of premature engineering this project has avoided elsewhere (see Design
decisions). This isn't permanent: if usage data would answer a real
question after a real launch, opt-in (an explicit first-run prompt,
an extremely conservative payload -- version/OS/arch only, nothing about
your repo or tasks --, a `PACT_NO_TELEMETRY=1` escape hatch, and the exact
payload published here) is the shape it would take. Nothing like that
exists today.
