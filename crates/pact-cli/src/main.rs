use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand, ValueEnum};

use pact_agents::{AgentEvent, AgentKind};
use pact_core::{
    CoordServerOverride, FileConflict, MergeReport, Orchestrator, PredictedOverlap, SpawnManyReport, SpawnManyTask,
};

mod config;
mod demo;
mod fleet;
mod report;
mod ui;
use config::PactConfig;

/// CLI spelling of `pact_vcs::GateMode` for `merge-all --gate` (issue
/// #309). Kept as its own type so the clap surface doesn't depend on
/// pact-vcs deriving `ValueEnum`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum GateModeArg {
    Each,
    Final,
}

impl From<GateModeArg> for pact_vcs::GateMode {
    fn from(value: GateModeArg) -> Self {
        match value {
            GateModeArg::Each => pact_vcs::GateMode::Each,
            GateModeArg::Final => pact_vcs::GateMode::Final,
        }
    }
}

#[derive(Parser)]
#[command(name = "pact", version = env!("PACT_VERSION"), about = "Orchestrate parallel AI coding agent workspaces")]
struct Cli {
    /// Path to the git repository to operate on (defaults to the current directory's repo root)
    #[arg(long, global = true)]
    repo: Option<PathBuf>,

    /// Show every streamed agent event, including ones filtered out by
    /// default as noise (e.g. Copilot CLI's `session.background_tasks_changed`).
    /// Only affects what's printed live -- the full unfiltered stream is
    /// always written to the workspace's log file regardless of this flag.
    #[arg(short, long, global = true)]
    verbose: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Write a pact.toml at the repo root with defaults for --agent/--safety,
    /// detected from what's actually installed (same detection `pact doctor`
    /// uses). Entirely optional -- pact works fully without one, this just
    /// removes the "which flags do I need" step for repeat use. A CLI flag
    /// always overrides whatever pact.toml sets.
    Init {
        /// Overwrite an existing pact.toml instead of refusing.
        #[arg(long)]
        force: bool,
        /// Also register this repo's SKILL.md with every detected agent
        /// CLI that has a confirmed registration mechanism (issue #219,
        /// follow-up to #203) -- e.g. `copilot skill add`. Opt-in: this
        /// writes into a CLI's own global config, outside this repo,
        /// which warrants a deliberate choice rather than a changed
        /// default. A CLI with no confirmed mechanism (today: Claude
        /// Code, Codex, Gemini) is silently skipped, not treated as a
        /// failure.
        #[arg(long)]
        register_skill: bool,
    },
    /// A zero-decision, zero-cost walkthrough of the `pact run` loop:
    /// creates a disposable temp repo, runs two simulated agents on
    /// disjoint files in one shared tree, commits once, checks the result
    /// against a baseline, then deletes the temp repo. No real agent CLI
    /// or API call is made -- that's the one step this fakes, since it's
    /// the one that costs money and needs a real installed/authenticated
    /// agent. Works from anywhere, doesn't need to be run inside a git repo.
    Demo,
    /// Create a new isolated agent workspace and run an agent CLI in it.
    /// The agent's changes land in the workspace's working tree, not a
    /// commit -- `list` will show it as `[dirty]` when the agent is done,
    /// not because something needs your attention, but because `commit-all`
    /// or `merge-all` is what actually commits it (`merge-all` does so
    /// automatically before merging).
    Spawn {
        /// Task/prompt to give the agent
        task: String,

        /// Which agent CLI to launch (claude, copilot, codex, gemini, agy).
        /// Falls back to `pact.toml`'s `defaults.agent` if omitted, then to
        /// the sole detected installed agent CLI if exactly one is found,
        /// then to `claude` as a last resort.
        #[arg(long)]
        agent: Option<String>,

        /// Safety/approval override for the chosen agent. Accepts three
        /// portable profile names, resolved per-adapter (aliases over the
        /// raw vocabulary below, not a replacement for it): "strict" (each
        /// adapter's most restrictive real mode), "workspace-write"
        /// (pact's own existing default -- for Codex/Gemini this is
        /// already the only mode confirmed to complete real headless work,
        /// so there is no safer alias to offer instead), "unrestricted"
        /// (each adapter's full-bypass mode). Any other value is passed
        /// straight through raw, unchanged, to the chosen agent's own
        /// vocabulary: Claude Code's --permission-mode values (acceptEdits,
        /// bypassPermissions, plan, ...), Codex's --sandbox values
        /// (read-only, workspace-write, danger-full-access). Ignored by
        /// Copilot CLI, which has no gradient -- all three profile names
        /// and every raw value resolve to the same thing for it. Claude
        /// Code's "plan" mode (and "strict" on it) is read-only for the
        /// target repo, but its own plan-document feature may still write
        /// a real file to the host user's ~/.claude/plans/, outside this
        /// workspace's isolation and pact's own cleanup -- confirmed by
        /// hand, see docs/design/agents-adapters.md. Falls back to `pact.toml`'s
        /// `defaults.safety` if omitted.
        #[arg(long)]
        safety: Option<String>,

        /// Point the generated MCP coordination config at this command
        /// instead of launching `pact mcp-serve` -- see issue #10. Pact
        /// does no protocol translation: whatever this points at must
        /// speak pact-coord's own tool contract (claim_files/
        /// release_files/send_message/check_messages) on its own.
        #[arg(long)]
        coord_command: Option<String>,

        /// Argument for --coord-command, repeatable. Ignored if
        /// --coord-command isn't given. `allow_hyphen_values`: the
        /// alternative coordination command this forwards to may itself
        /// take flag-shaped arguments (e.g. --verbose) -- without it,
        /// clap rejects any value starting with `-` as an unrecognized
        /// flag of pact's own (issue #238, found by the doc/CLI grammar
        /// check: README's own example, --coord-arg --some-flag, didn't
        /// parse).
        #[arg(long = "coord-arg", allow_hyphen_values = true)]
        coord_args: Vec<String>,

        /// Print what this spawn would do -- the workspace id/branch/path
        /// that would be created, detected package manager(s), and the
        /// exact program/args that would be launched -- then exit without
        /// creating a workspace, running dependency prep, or launching
        /// anything.
        #[arg(long)]
        dry_run: bool,

        /// How this workspace gets its dependencies (issue #283): "auto"
        /// (default: link when the repo root already has a node_modules
        /// to share, otherwise install), "link" (junction/symlink
        /// node_modules to the repo root's install -- 0.1 s instead of a
        /// full install; the agent must not run installs in the
        /// workspace, and Turbopack builds need a real directory), "install"
        /// (each package manager's own install in the workspace, the
        /// pre-#283 behavior), or "none" (skip prep entirely). Falls back
        /// to `pact.toml`'s `defaults.deps` if omitted.
        #[arg(long, conflicts_with = "no_deps")]
        deps: Option<String>,

        /// Alias for `--deps none`: skip dependency prep entirely for this
        /// task -- no package manager detection, no install. For tasks
        /// that don't need dependencies at all (e.g. editing a version
        /// string in a manifest file) -- issue #233.
        #[arg(long)]
        no_deps: bool,

        /// Launch the agent CLI exactly as pact did before issue #284:
        /// with the user's full config (every user-level MCP server,
        /// auto-update, the shared config home) instead of the lean
        /// profile. The lean profile is the default because those
        /// integrations dominate startup (measured: Copilot CLI 57 s and
        /// 1.4 GB with them, 6 s and 0.3 GB without).
        #[arg(long)]
        no_lean: bool,

        /// How the agent runs (issues #331, #337): `auto` (`acp` when the
        /// agent has an Agent Client Protocol mode, else `process`),
        /// `process` (its own agent CLI process, the original shape) or
        /// `acp` (a session inside one shared agent process; Copilot CLI
        /// only for now). Falls back to `pact.toml`'s `defaults.runtime`,
        /// then `auto`.
        #[arg(long)]
        runtime: Option<String>,

        /// Shell command run in the new workspace after dependency prep,
        /// repeatable, for generated gitignored files a fresh worktree
        /// lacks (issue #301): `--prepare "npx next typegen"`. Overrides
        /// `pact.toml`'s `defaults.prepare`. Failures warn and the spawn
        /// continues.
        #[arg(long = "prepare")]
        prepare: Vec<String>,

        /// Explicit workspace name -- drives the workspace id/branch
        /// directly (slugified, e.g. "Add Pagination" -> "add-pagination")
        /// instead of the default task-text-slug-plus-random-suffix
        /// scheme. Issue #234: without this, `--dry-run`'s previewed id
        /// and the real run's id can never agree (the random suffix is
        /// regenerated on every call), and a shared task preamble across
        /// a batch collapses every workspace to the same unreadable
        /// prefix. Must contain at least one ASCII alphanumeric character.
        #[arg(long)]
        name: Option<String>,

        /// Model id passed to the agent CLI as `--model` (issue #387), e.g.
        /// `haiku` for Claude Code. Falls back to --tier, then `pact.toml`'s
        /// `defaults.model`, then the CLI's own default. ACP lanes set it on their
        /// session; the agent's own report of the model it ran is recorded.
        #[arg(long, conflicts_with = "tier")]
        model: Option<String>,

        /// Named model tier from `pact.toml`'s `[tiers.<name>]` table, which
        /// maps each agent to a model, e.g. `[tiers.chore] claude = "haiku"`.
        #[arg(long)]
        tier: Option<String>,
    },
    /// Create N isolated agent workspaces and run N agent CLIs in them
    /// concurrently, streaming their combined output live with each line
    /// attributed to its source. Existing single-`spawn` behavior is
    /// unchanged -- this is an entirely separate command, not an alternate
    /// mode of `spawn`. Same as `spawn`, each workspace stays `[dirty]` in
    /// `list` until `commit-all` or `merge-all` commits it.
    SpawnMany {
        /// One task per agent to run, repeatable. A task without an
        /// `<agent>:` prefix uses --agent (error if --agent wasn't given);
        /// a task with a prefix always uses that agent regardless of
        /// --agent, for mixing agents in one batch, e.g. `--agent claude
        /// --task "fix the bug" --task copilot:"write tests"` runs the
        /// first on claude and the second on copilot. Prefix is split on
        /// the first `:` only, so task text itself may contain colons.
        #[arg(long = "task")]
        tasks: Vec<String>,

        /// Read a task's text from a file instead of the command line,
        /// repeatable, as `<path>` or `<agent>:<path>` (the agent prefix
        /// works exactly like --task's). The file's entire contents are
        /// the task text, and its file stem becomes the workspace name
        /// (so `briefs/hub-hooks.md` -> workspace `hub-hooks`). Use this
        /// for real worker briefs: a batch of long --task strings can blow
        /// past the OS command-line length limit (issue #307), and one
        /// file per unit is what an orchestrator naturally produces.
        /// --task-file entries run after all --task entries; at least one
        /// --task or --task-file is required.
        #[arg(long = "task-file")]
        task_files: Vec<String>,

        /// Default agent CLI for any --task without an explicit
        /// `<agent>:` prefix (claude, copilot, codex, gemini, agy). A task with
        /// a prefix always uses that agent instead, even when --agent is
        /// also given. Falls back to `pact.toml`'s `defaults.agent`, then
        /// to the sole detected installed agent CLI if exactly one is
        /// found; at least one of --agent, `pact.toml`, detection, or a
        /// per-task prefix is required for every task.
        #[arg(long)]
        agent: Option<String>,

        /// Same raw safety/approval override as `spawn --safety`, applied
        /// to every task in this batch -- see `spawn`'s help for the
        /// per-adapter vocabulary. Per-task safety overrides aren't
        /// supported in this first cut (see `pact-core::SpawnManyTask`).
        /// Falls back to `pact.toml`'s `defaults.safety` if omitted.
        #[arg(long)]
        safety: Option<String>,

        /// Same coordination-server override as `spawn --coord-command`,
        /// applied to every task in this batch.
        #[arg(long)]
        coord_command: Option<String>,

        /// Argument for --coord-command, repeatable. `allow_hyphen_values`:
        /// see `spawn --coord-arg`'s help for why (issue #238).
        #[arg(long = "coord-arg", allow_hyphen_values = true)]
        coord_args: Vec<String>,

        /// Same as `spawn --dry-run`, applied to every task in this batch --
        /// prints each task's preview and exits without creating any
        /// workspace, running dependency prep, or launching anything.
        #[arg(long)]
        dry_run: bool,

        /// After the dry-run preview, print an estimated input-token count
        /// and a dollar range per adapter, using each task's raw text
        /// (before any spawn ever happens). Requires --dry-run. Output
        /// tokens, file-read tokens, and tool-call overhead aren't
        /// estimated -- see the printed notes for why. Issue #222.
        #[arg(long, requires = "dry_run")]
        estimate_cost: bool,

        /// Same as `spawn --deps`, applied to every task in this batch
        /// (issue #283). Falls back to `pact.toml`'s `defaults.deps`.
        #[arg(long, conflicts_with = "no_deps")]
        deps: Option<String>,

        /// Alias for `--deps none`, applied to every task in this batch --
        /// skips dependency prep entirely, for a batch whose tasks don't
        /// touch dependencies at all (issue #233).
        #[arg(long)]
        no_deps: bool,

        /// Same as `spawn --no-lean`, applied to every task in this batch
        /// (issue #284).
        #[arg(long)]
        no_lean: bool,

        /// Most agents in their running phase at once (issue #285).
        /// Workspace creation and dependency prep for every task still
        /// happen up front (cheap in link mode), so a queued task launches
        /// the moment a slot frees. Default 2: measured on a 14 GB laptop,
        /// a lean agent peaks at 0.3-0.45 GB but a test run or build it
        /// triggers peaks at 1.5-1.9 GB, and two editors plus one verifier
        /// is what fits with a browser open. Falls back to `pact.toml`'s
        /// `defaults.max_concurrent`.
        #[arg(long)]
        max_concurrent: Option<usize>,

        /// Minimum available memory, in MiB, before another agent is
        /// admitted (issue #285); queued tasks wait, with a message every
        /// 15 s, rather than launch into paging. 0 disables the check.
        /// Default 1500. Falls back to `pact.toml`'s `defaults.min_free_mem_mb`,
        /// then the `PACT_MIN_FREE_MEM_MB` environment variable.
        #[arg(long)]
        min_free_mem_mb: Option<u64>,

        /// Minimum gap, in milliseconds, between two agent launches
        /// (issue #285): providers reject bursts of new sessions
        /// (anthropics/claude-code#53922). Default 2000. Falls back to
        /// `pact.toml`'s `defaults.stagger_ms`.
        #[arg(long)]
        stagger_ms: Option<u64>,

        /// Memory, in MiB, each already-running agent is expected to grow
        /// into but has not yet claimed when the next launch is decided
        /// (issue #320). A lean agent sits at 0.3-0.45 GB while authoring
        /// and then runs a 1.5-1.9 GB test suite or build; a gate reading
        /// instantaneous free memory admits N agents against the same
        /// headroom and they peak together (measured: 8 lanes into 5 GB
        /// free drove the machine to 112 MB free). Each running agent
        /// reserves this much against --min-free-mem-mb. Default depends
        /// on --runtime (issue #332): 1200 for `process`, 400 for `acp`,
        /// where the agent's own memory is shared and a lane only grows
        /// into its test run (measured: 8 ACP lanes peaked at 3.9 GB
        /// together). 0 disables the reservation. Falls back to
        /// `pact.toml`'s `defaults.per_lane_reserve_mb`.
        #[arg(long)]
        per_lane_reserve_mb: Option<u64>,

        /// Most `run_check` commands (tests, type-checks, lints a lane runs
        /// through the coordination server) running at once on this
        /// machine, across every pact process (issue #461); the rest wait
        /// for a slot. Default 2. Falls back to `pact.toml`'s
        /// `defaults.check_slots`, then the `PACT_CHECK_SLOTS` environment
        /// variable.
        #[arg(long)]
        check_slots: Option<usize>,

        /// Run every lane in ONE shared worktree instead of one worktree
        /// per task (issue #315). For a batch whose tasks touch disjoint
        /// files this removes per-lane isolation and the entire merge
        /// phase: workers write into the same tree, pact commits it once
        /// (`commit-all`), and you verify once. Measured on the benchmark
        /// in issue #310: 53.6 min -> 26.7 min at equal quality. Each lane
        /// still gets its own agent, log, coordination tools and run
        /// record; lanes are told they share the tree and to claim their
        /// files first. Refuses when the task texts mention the same file
        /// unless --allow-overlap is given, since disjointness is the
        /// premise. Not for tasks that must edit the same files: use the
        /// default isolated mode and `merge-all` for those.
        #[arg(long)]
        shared_tree: bool,

        /// With --shared-tree: proceed even though the overlap heuristic
        /// found the same file mentioned by more than one task. You are
        /// asserting the mentions are read-only or otherwise safe; the
        /// lanes' leases are the only thing stopping a real collision.
        #[arg(long, requires = "shared_tree")]
        allow_overlap: bool,

        /// How each lane's agent runs (issue #331): `process` (one agent
        /// CLI process per lane, the original shape) or `acp` (one shared
        /// agent process per agent kind hosting one Agent Client Protocol
        /// session per lane, with pact's coordination server reached over
        /// HTTP; Copilot CLI only for now). Measured on a trivial task:
        /// eight lanes took 50.9 s and 2.4 GB as processes, 5.6 s and
        /// 0.45 GB as sessions, and the full benchmark matched Copilot's
        /// own in-process sub-agents on time with less memory and CPU.
        /// `auto` (the default) picks `acp` when every agent in the
        /// batch supports it, else `process`. Falls back to `pact.toml`'s
        /// `defaults.runtime`, then `auto`.
        #[arg(long)]
        runtime: Option<String>,

        /// Same as `spawn --prepare`, applied to every workspace in this
        /// batch (and to the shared tree once, under --shared-tree).
        #[arg(long = "prepare")]
        prepare: Vec<String>,

        /// Explicit workspace name for the Nth --task, repeatable in the
        /// same order as --task -- same fix as `spawn --name` (issue
        /// #234), applied per task. Either give one --name per --task, or
        /// omit entirely for the default naming scheme on every task;
        /// partial naming (fewer --name than --task) is rejected rather
        /// than guessing which task each name belongs to.
        #[arg(long = "name")]
        names: Vec<String>,

        /// Model id passed to the agent CLI as `--model` (issue #387), applied to every
        /// task; a tier resolves per task's agent. Falls back to --tier, then `pact.toml`'s
        /// `defaults.model`, then the CLI's own default. ACP lanes set it on their
        /// session; the agent's own report of the model it ran is recorded.
        #[arg(long, conflicts_with = "tier")]
        model: Option<String>,

        /// Named model tier from `pact.toml`'s `[tiers.<name>]` table, which
        /// maps each agent to a model, e.g. `[tiers.chore] claude = "haiku"`.
        #[arg(long)]
        tier: Option<String>,
    },
    /// Run one big task end to end (issue #305): a planner session splits
    /// it into file-disjoint units, pact validates the plan, writes one
    /// self-contained brief per unit, runs the units as lanes in one
    /// shared tree, commits once, runs the verification command in the
    /// result, and reports. Plans are persisted under the state dir's
    /// `meta/plans/`; edit one and re-run it with `--plan`.
    Run {
        /// The whole task, in your words. The planner reads the repo and
        /// decides the split; you do not write briefs. Omit it and pass
        /// --task-file for a long task.
        #[arg(required_unless_present = "task_file", conflicts_with = "task_file")]
        task: Option<String>,

        /// Read the task from a file instead of the command line: real
        /// task statements run to pages, and argv has limits (issue #307).
        #[arg(long)]
        task_file: Option<PathBuf>,

        /// Agent for the planner and every lane. Falls back to
        /// `pact.toml`'s `defaults.agent`, then auto-detection.
        #[arg(long)]
        agent: Option<String>,

        /// Most units the planner may produce (and so most lanes). The
        /// slowest unit sets the batch's wall-clock, so more, smaller
        /// units are usually faster. Default: sized to this machine, as
        /// many lanes as fit by memory under the admission policy, capped
        /// by logical cores, between 2 and 16. Without this flag a plan
        /// slightly over that size still runs, up to 16 units, and the
        /// extra lanes queue.
        #[arg(long)]
        max_units: Option<usize>,

        /// Shell command run once on the untouched tree (baseline) and once
        /// in the result tree after the commit, e.g. "npm test". Repeat for
        /// several checks; the list replaces the plan's own `verify`.
        #[arg(long = "verify")]
        verify: Vec<String>,

        /// Reuse a persisted plan (`meta/plans/*.json`, or your own file in
        /// the same shape) instead of calling the planner.
        #[arg(long)]
        plan: Option<PathBuf>,

        /// Plan (calls the planner), persist the plan and the briefs, print
        /// them, and stop without spawning anything.
        #[arg(long)]
        dry_run: bool,

        /// How many repair lanes may try to fix a real combined-verification
        /// failure after the planned units finish. Set to 0 to disable.
        #[arg(long, default_value_t = 1)]
        repair_attempts: usize,

        /// How many times a rejected plan is sent back to the planner with
        /// its violations before giving up.
        #[arg(long, default_value_t = 2)]
        plan_retries: usize,

        /// How long one verification command may run (baseline or result)
        /// before its process tree is killed and it counts as timed out:
        /// seconds, or forms like 90s, 20m, 1h30m. Falls back to
        /// `pact.toml`'s `defaults.verify_timeout`, then 20m.
        #[arg(long)]
        verify_timeout: Option<String>,

        /// Run even though your checkout has uncommitted changes. The
        /// lanes start from HEAD and will not see them; the report says so.
        #[arg(long)]
        allow_dirty: bool,

        /// Same meaning as on spawn-many.
        #[arg(long)]
        safety: Option<String>,
        #[arg(long, conflicts_with = "no_deps")]
        deps: Option<String>,
        #[arg(long)]
        no_deps: bool,
        #[arg(long)]
        no_lean: bool,
        /// Most lanes running at once. Default: `pact.toml`'s
        /// `defaults.max_concurrent`, else the unit count, so the plan
        /// that was asked for can run in one go; admission still governs
        /// by memory at launch time.
        #[arg(long)]
        max_concurrent: Option<usize>,
        #[arg(long)]
        min_free_mem_mb: Option<u64>,
        #[arg(long)]
        stagger_ms: Option<u64>,
        /// Same as on spawn-many, except that `process` lanes default to
        /// 450: `run` sends their checks through `run_check`, which
        /// accounts for check memory itself (issue #480).
        #[arg(long)]
        per_lane_reserve_mb: Option<u64>,
        /// Same as on spawn-many: most `run_check` commands running at
        /// once on this machine (issue #461).
        #[arg(long)]
        check_slots: Option<usize>,
        #[arg(long)]
        runtime: Option<String>,
        /// Same as `spawn --prepare`: run in the shared tree before the
        /// verification baseline and the lanes (issue #301).
        #[arg(long = "prepare")]
        prepare: Vec<String>,

        /// Model id passed to the agent CLI as `--model` (issue #387), for the
        /// planner, every lane and the repair lane. Falls back to --tier, then `pact.toml`'s
        /// `defaults.model`, then the CLI's own default. ACP lanes set it on their
        /// session; the agent's own report of the model it ran is recorded.
        #[arg(long, conflicts_with = "tier")]
        model: Option<String>,

        /// Named model tier from `pact.toml`'s `[tiers.<name>]` table, which
        /// maps each agent to a model, e.g. `[tiers.chore] claude = "haiku"`.
        #[arg(long)]
        tier: Option<String>,
    },
    /// List active agent workspaces
    List {
        /// Print one JSON array instead: each workspace with its run state
        /// (running, finished, failed, idle), dirty flag, commits not yet
        /// landed, agent, model and worker report.
        #[arg(long)]
        json: bool,
    },
    /// One-screen repo-wide view: detected agent CLIs, an aggregate
    /// coordination snapshot (active leases/pending messages), open
    /// persisted conflicts, and every active workspace's dirty/agent-
    /// liveness/files-touched state -- what `list`/`coord-status`/
    /// `resolve --list`/`doctor` would otherwise take four separate
    /// commands to piece together. Read-only, computes nothing new (issue
    /// #221).
    Status {
        /// Print the full snapshot as JSON instead of a human-readable
        /// screen.
        #[arg(long)]
        json: bool,
    },
    /// Show what an agent has done in a workspace: committed changes on
    /// its branch (relative to where it forked from) and anything still
    /// only in its working tree.
    Diff {
        /// Workspace id (as shown by `list`)
        id: String,
    },
    /// Everything pact currently knows about one workspace, in one place:
    /// metadata, dirty status, agent pid liveness, committed/uncommitted
    /// diff, the dependency-prep report and run metadata recorded at
    /// spawn time (if this workspace went through a real spawn), this
    /// workspace's own active coordination leases and pending messages,
    /// its operation history, and any open persisted conflict. Read-only
    /// -- combines existing data sources (`list`/`diff`/`coord-status`/
    /// `history`/`resolve`'s own lookup), doesn't compute anything new.
    Inspect {
        /// Workspace id (as shown by `list`)
        id: String,
    },
    /// Commit everything in a workspace's working tree with a message
    /// derived from its task ("agent <id>: <task>"). Without --id, commits
    /// every active workspace that's dirty; a clean workspace is a no-op,
    /// not an error. This is the same step `merge-all` runs on your behalf
    /// before merging -- run it standalone if you just want workspaces'
    /// work captured in a real commit without merging yet.
    CommitAll {
        /// Only commit this workspace (as shown by `list`), instead of every
        /// dirty active workspace.
        #[arg(long)]
        id: Option<String>,
    },
    /// Report files touched by more than one active workspace that forked
    /// from the same point in history. Informational only -- nothing here
    /// blocks anything, same as MCP leases being advisory.
    Conflicts,
    /// Show the coordination layer's current state: every active file
    /// lease and each known agent's pending (unread) message count.
    /// Read-only -- unlike an agent calling check_messages, looking here
    /// never marks anything as read.
    CoordStatus,
    /// Unconditionally removes every lease for this repo's coordination
    /// database, active or expired -- issue #209: leases persist with a
    /// 15-minute default TTL, so a fresh dev/test run can hit a false
    /// conflict against a prior run's still-live lease from minutes
    /// earlier. Deliberately not a "stale" heuristic (age-based, or
    /// scoped to workspaces that no longer exist) -- an explicit action
    /// you run when you already know nothing real is in flight, the same
    /// "advisory, not enforced" philosophy leases themselves follow.
    /// Messages and history are untouched.
    ClearLeases,
    /// Remove state no workspace uses any more: logs, agent homes and run
    /// records of workspaces that are gone, plus planner logs, briefs and
    /// verification logs, once older than --older-than. Plans are kept.
    Gc {
        /// Keep anything modified more recently than this: seconds, or
        /// forms like 12h, 7d, 1d12h.
        #[arg(long, default_value = "7d")]
        older_than: String,
        /// List what would be removed and its size, remove nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Show the coordination layer's operation log: every claim, release,
    /// broadcast, direct message, merge-all invocation, arbiter decision,
    /// and teardown recorded this session (and any prior session against
    /// the same repo -- the log isn't cleared between runs). Read-only
    /// query only -- no undo, no replay-as-mutation.
    History {
        /// Only operations recorded against this workspace id.
        #[arg(long)]
        workspace: Option<String>,
        /// Only operations at or after this Unix timestamp (seconds).
        #[arg(long)]
        since: Option<i64>,
        /// Only operations of this type (claim, release, broadcast,
        /// message, merge_all, arbiter_decision, teardown).
        #[arg(long = "type")]
        op_type: Option<String>,
        /// Show at most this many operations (newest first).
        #[arg(long)]
        limit: Option<i64>,
        /// Print raw JSON rows instead of a human-readable summary line
        /// per operation.
        #[arg(long)]
        json: bool,
    },
    /// Merge every (or a chosen set of) active workspace onto a fresh
    /// integration branch. Auto-commits each workspace first, refuses any
    /// whose base commit is no longer part of this branch's history, then
    /// merges smallest-changeset-first, skipping (not aborting on) real
    /// conflicts. Never touches the repo's own checkout -- the result is a
    /// new local branch (default `pact/merged-<id>`); pushing it or opening
    /// a PR is a separate, deliberate step you take yourself.
    ///
    /// Exit code: 0 if every workspace merged, 2 if one or more were
    /// skipped (a real conflict, or a moving-base refusal) but nothing
    /// errored outright, 1 only for a hard/unexpected failure. A CI wrapper
    /// that wants "fail unless everything merged cleanly" should treat any
    /// non-zero exit as failure; one that's fine with partial merges landing
    /// (and a human resolving the rest) can treat exit 2 as a soft signal.
    MergeAll {
        /// Restrict the merge to these workspace ids (as shown by `list`),
        /// repeatable. Defaults to every active workspace.
        #[arg(long = "id")]
        ids: Vec<String>,

        /// Name for the resulting branch. Defaults to `pact/merged-<id>`.
        #[arg(long)]
        into: Option<String>,

        /// Show the planned merge order (after sequencing and the
        /// moving-base check) without touching any git state.
        #[arg(long)]
        dry_run: bool,

        /// Glob (repeatable) for files safe to resolve with a plain
        /// line-union merge on conflict (ours' lines, then any of theirs'
        /// not already present) -- e.g. a barrel export file. Only files
        /// you name here are ever touched this way; package.json's
        /// dependency blocks get their own JSON-aware merge automatically,
        /// no flag needed, and lockfiles are never auto-resolved. This is a
        /// naive line-level concat, not a code merge: for JS/TS files it
        /// refuses (falls back to a real conflict) if the result would
        /// contain two `module.exports =`/`export default` statements or a
        /// redeclared binding, but nothing else -- CSS cascade, config keys
        /// set twice, non-JS/TS languages -- is checked. Use only for files
        /// where line order is not semantically important and combining
        /// unique lines is safe -- genuinely append-only, order-independent
        /// content: logs, CHANGELOG entries, ignore files. Do not use for
        /// source files unless you understand the limitations above.
        /// `--union` is accepted as an alias for backward compatibility,
        /// but `--append-only` is the more accurate name for what this
        /// actually does -- "union" implies something more general/safer
        /// than a naive line concat.
        #[arg(long = "append-only", visible_alias = "union")]
        append_only: Vec<String>,

        /// Enables the Arbiter fallback: for any file mechanical/semantic
        /// resolution still can't handle, a one-shot agent proposes a fix,
        /// accepted only if this command then exits successfully in the
        /// same worktree (e.g. "npm test", "cargo test"). Presence of this
        /// flag is what turns Arbiter on at all -- omit it and merge-all
        /// behaves exactly as before, no extra agent ever spawned or
        /// billed.
        #[arg(long = "test-cmd")]
        test_cmd: Option<String>,

        /// Which agent CLI Arbiter should use. Ignored unless --test-cmd
        /// is set. Falls back to `pact.toml`'s `defaults.agent` if
        /// omitted, then to `claude` if neither is set.
        #[arg(long = "arbiter-agent")]
        arbiter_agent: Option<String>,

        /// Same raw safety/approval override as `spawn --safety`, applied
        /// to the Arbiter agent specifically. Ignored unless --test-cmd is
        /// set.
        #[arg(long = "arbiter-safety")]
        arbiter_safety: Option<String>,

        /// Gates each workspace's clean merge on this command passing in
        /// the integration worktree (e.g. "npm test", "cargo test")
        /// before it's accepted -- a failure undoes just that one merge
        /// and skips the workspace, same as a real conflict. By default
        /// runs once per accepted workspace; see --gate for running it
        /// once against the fully merged branch instead. Distinct from
        /// --test-cmd: that verifies an Arbiter-proposed conflict
        /// resolution; this gates every clean merge, Arbiter-resolved or
        /// not. The two can be the same command or different ones.
        #[arg(long = "require-passing-tests")]
        require_passing_tests: Option<String>,

        /// When `--require-passing-tests` runs relative to the merges:
        /// `each` (default) runs it after every clean merge, so a failure
        /// is isolated to the one workspace that caused it and the rest of
        /// the batch still lands; `final` merges every clean workspace
        /// first and runs the gate once against the combined branch, far
        /// cheaper when the merges are independent (one test run instead
        /// of N+1), but if the combined suite fails the whole batch is
        /// rejected rather than pinpointed -- re-run with `each` to
        /// localize. No effect without --require-passing-tests. Issue #309.
        #[arg(long = "gate", default_value = "each")]
        gate: GateModeArg,

        /// Shell command run in the integration worktree before the gate,
        /// repeatable, for generated gitignored files a fresh worktree
        /// lacks (issue #301). Only used with --require-passing-tests.
        /// Overrides `pact.toml`'s `defaults.prepare`.
        #[arg(long = "prepare")]
        prepare: Vec<String>,
    },
    /// Without a workspace id, lists every open conflict `merge-all`
    /// skipped (which files, which target branch, when). With one,
    /// retries merging that workspace's branch into the target branch it
    /// conflicted against -- same auto-resolve/`--union`/Arbiter flags as
    /// `merge-all` itself, so a retry behaves identically to the original
    /// attempt. `--abandon` marks it abandoned instead of retrying.
    Resolve {
        /// Workspace id (as shown by an argument-less `pact resolve`).
        /// Omit to list every open conflict instead of acting on one.
        workspace: Option<String>,

        /// Mark the conflict abandoned instead of retrying it. Requires a
        /// workspace id.
        #[arg(long)]
        abandon: bool,

        /// Same as `merge-all --append-only` (`--union` also accepted),
        /// applied to this retry.
        #[arg(long = "append-only", visible_alias = "union")]
        append_only: Vec<String>,

        /// Same as `merge-all --test-cmd` -- enables the Arbiter fallback
        /// for this retry specifically.
        #[arg(long = "test-cmd")]
        test_cmd: Option<String>,

        /// Same as `merge-all --arbiter-agent`. Ignored unless --test-cmd
        /// is set.
        #[arg(long = "arbiter-agent")]
        arbiter_agent: Option<String>,

        /// Same as `merge-all --arbiter-safety`. Ignored unless
        /// --test-cmd is set.
        #[arg(long = "arbiter-safety")]
        arbiter_safety: Option<String>,
    },
    /// Land a workspace's work on the branch you have checked out: commit
    /// it, fast-forward or merge its branch in, then remove the workspace
    /// and its branch. A conflict aborts the merge and leaves the
    /// workspace, committed, in place. Each id lands independently.
    Land {
        /// Workspaces to land (as shown by `list`).
        #[arg(required = true)]
        ids: Vec<String>,

        /// Push the workspace's branch to `origin` and open a pull request
        /// against the checked-out branch with `gh` instead of merging.
        /// Removes the worktree and keeps the branch.
        #[arg(long)]
        pr: bool,
    },
    /// Throw a workspace away: stop its agent if one is running, then
    /// remove the worktree and the branch, uncommitted and committed work
    /// included. The same as `teardown <id> --force`, named for what it
    /// is for.
    Discard {
        /// Workspaces to discard (as shown by `list`).
        #[arg(required = true)]
        ids: Vec<String>,
    },
    /// Tear down an agent workspace. Without an id, tears down every active
    /// workspace -- each one independently, so one that fails (e.g. dirty
    /// without --force) is reported and the rest still proceed, rather than
    /// aborting the whole batch (same "report and continue" shape as
    /// `commit-all`).
    Teardown {
        /// Only tear down this workspace (as shown by `list`), instead of
        /// every active workspace.
        id: Option<String>,

        /// Don't delete the pact/<id> branch -- keep it around to inspect
        /// or rebase the workspace's commits after tearing it down. Also
        /// the way past the unmerged-commits refusal without discarding
        /// anything.
        #[arg(long)]
        keep_branch: bool,

        /// Tear down even if the workspace has uncommitted changes, or its
        /// branch holds commits no other branch reaches -- discarding
        /// them. Without this, `teardown` refuses in both cases; see
        /// `pact diff <id>` to inspect what would be lost first, or run
        /// `merge-all` to land committed work.
        #[arg(long)]
        force: bool,
    },
    /// Run the coordination MCP server over stdio. Not meant to be invoked
    /// directly -- `spawn` launches this itself (as the agent CLI's own
    /// child process, per the generated --mcp-config) with these arguments
    /// already filled in.
    #[command(hide = true)]
    McpServe {
        #[arg(long)]
        agent_id: String,
        #[arg(long)]
        workspace: PathBuf,
        /// Machine-wide `run_check` slots; omitted, resolved like
        /// `spawn-many --check-slots`.
        #[arg(long)]
        check_slots: Option<usize>,
    },
    /// Print a shell completion script for `pact` to stdout -- e.g. `pact
    /// completions bash > /etc/bash_completion.d/pact` (or wherever your
    /// shell loads completions from) to install it.
    Completions {
        shell: clap_complete::Shell,
    },
    /// Check whether your environment is actually ready for `pact`: is
    /// `git` new enough for `worktree`, which agent CLIs (claude, copilot,
    /// codex, gemini, agy) are installed, and which package-manager CLIs
    /// `pact-deps` already knows how to prep, and whether Copilot's
    /// settings list skill directories that no longer exist. Read-only
    /// unless --fix-skill-dirs is given. A missing agent CLI or package manager is
    /// informational, not a failure, since not everyone needs all of them;
    /// only a missing (or too-old) `git` makes this exit non-zero.
    Doctor {
        /// Print machine-readable JSON instead of the human-readable
        /// report -- for CI diagnostics and bug reports.
        #[arg(long)]
        json: bool,
        /// Remove skillDirectories entries that no longer exist from
        /// Copilot's settings.json.
        #[arg(long)]
        fix_skill_dirs: bool,
    },
    /// Run independent tasks from a TOML file, each in a workspace and
    /// branch of its own and each in its own repository if the file says
    /// so, under one concurrency and memory budget for the whole fleet.
    /// Nothing is merged: every task is reviewed and landed on its own.
    /// Each agent must end with a short report (STATUS, CHANGED, VERIFIED,
    /// NOT VERIFIED, NOTES), and a task counts as done only when it
    /// reports `STATUS: done`. Exits 1 when any task is not done. Works
    /// from outside a git repository when every task names its `repo`.
    Fleet(fleet::FleetArgs),
    /// Serve a local web page for starting tasks in any repository,
    /// watching them run, reading each one's diff and report, and landing
    /// or discarding the result. Listens on 127.0.0.1 only and opens the
    /// page in the default browser. Works from outside a git repository;
    /// repositories are added on the page and remembered.
    Ui(ui::UiArgs),
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "pact=info".into()),
        )
        .init();

    let cli = Cli::parse();
    let verbose = cli.verbose;

    if let Command::Completions { shell } = cli.command {
        clap_complete::generate(shell, &mut <Cli as clap::CommandFactory>::command(), "pact", &mut std::io::stdout());
        return Ok(());
    }

    if let Command::Doctor { json, fix_skill_dirs } = cli.command {
        return run_doctor(json, fix_skill_dirs);
    }

    if let Command::Demo = cli.command {
        return demo::run();
    }

    if let Command::Fleet(args) = cli.command {
        return fleet::run(args, cli.repo.as_deref(), verbose);
    }

    if let Command::Ui(args) = cli.command {
        return ui::run(args, cli.repo.as_deref());
    }

    // Absolutized once, here, before anything derives a path from it
    // (issue #290): `WorkspaceManager` builds the sibling state directory
    // from this, and `git worktree add` resolves a relative worktree path
    // against *its* cwd (the repo) while every later `Path::join` in pact
    // resolves it against pact's cwd -- a relative `--repo` put the
    // worktree inside the repository while pact's metadata pointed beside
    // it. `std::path::absolute`, not `canonicalize`: the latter yields
    // `\\?\`-prefixed verbatim paths on Windows that some tools mishandle.
    let repo_root = match cli.repo {
        Some(p) => std::path::absolute(&p).with_context(|| format!("resolving --repo {}", p.display()))?,
        None => find_repo_root(&std::env::current_dir()?)?,
    };

    if let Command::Init { force, register_skill } = cli.command {
        return run_init(&repo_root, force, register_skill);
    }

    let config = PactConfig::load(&repo_root)?;

    if let Command::McpServe { agent_id, workspace, check_slots } = cli.command {
        let check_slots = resolve_check_slots(check_slots, &config)?;
        // A current-thread runtime, not the default multi-threaded one --
        // see docs/design/coord.md ("mcp-serve startup latency", issue
        // #105) for why this matters specifically under concurrent
        // spawn-many: one stdio MCP server serving one client has no use
        // for a worker thread pool, and spinning one up anyway multiplies
        // real OS thread/CPU contention exactly when N of these subprocesses
        // start at once.
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        return runtime.block_on(pact_coord::serve(&repo_root, agent_id, workspace, check_slots));
    }

    let orchestrator = Orchestrator::open(repo_root)?;

    match cli.command {
        Command::Spawn {
            task,
            agent,
            safety,
            coord_command,
            coord_args,
            dry_run,
            deps,
            no_deps,
            no_lean,
            runtime,
            prepare,
            name,
            model,
            tier,
        } => {
            if let Some(n) = &name {
                validate_workspace_name(n)?;
            }
            let deps = resolve_deps_mode(deps, no_deps, &config)?;
            let requested_runtime = resolve_runtime(runtime, &config)?;
            let prepare = resolve_prepare(prepare, &config);
            let agent = resolve_default_agent(agent, &config).unwrap_or_else(|| "claude".to_string());
            let safety = safety.or_else(|| config.default_safety().map(str::to_string));
            let kind = AgentKind::parse(&agent).ok_or_else(|| {
                anyhow::anyhow!(
                    "unknown --agent '{agent}' (expected claude, copilot, codex, gemini, or agy) -- \
                     try: pact doctor"
                )
            })?;
            let model = config.resolve_model(model.as_deref(), tier.as_deref(), &agent)?;
            let runtime = pact_core::effective_runtime(requested_runtime, &[kind]);
            let coord_override = coord_command.map(|command| CoordServerOverride {
                command,
                args: coord_args,
            });

            if dry_run {
                let preview = orchestrator.spawn_preview(
                    kind,
                    &task,
                    name.as_deref(),
                    safety.as_deref(),
                    coord_override.as_ref(),
                    !no_lean,
                    model.as_deref(),
                )?;
                print_spawn_preview(&preview, deps);
                print_prepare_preview(&prepare);
                print_runtime_preview(requested_runtime, runtime, &[kind], 1);
                return Ok(());
            }

            warn_unattended(kind, &agent, safety.as_deref());

            let spawn_options = pact_core::SpawnOptions {
                safety_override: safety.as_deref(),
                coord_override: coord_override.as_ref(),
                deps,
                lean: !no_lean,
                admission: pact_core::AdmissionPolicy::default(),
                shared_tree: false,
                runtime,
                prepare: &prepare,
                model: model.as_deref(),
                report_contract: false,
                check_slots: resolve_check_slots(None, &config)?,
            };
            let (workspace, outcome) = orchestrator.spawn(kind, &task, name.as_deref(), &spawn_options, |event| {
                print_event(event, verbose)
            })?;

            println!("workspace {} ({})", workspace.id, workspace.branch);
            println!("  path: {}", workspace.path.display());
            println!(
                "  {}: {}",
                if outcome.success { "done" } else { "failed" },
                outcome.summary
            );
        }
        Command::SpawnMany {
            tasks,
            task_files,
            agent,
            safety,
            coord_command,
            coord_args,
            dry_run,
            estimate_cost,
            deps,
            no_deps,
            no_lean,
            max_concurrent,
            min_free_mem_mb,
            stagger_ms,
            per_lane_reserve_mb,
            check_slots,
            shared_tree,
            allow_overlap,
            runtime,
            prepare,
            names,
            model,
            tier,
        } => {
            let deps = resolve_deps_mode(deps, no_deps, &config)?;
            let requested_runtime = resolve_runtime(runtime, &config)?;
            let prepare = resolve_prepare(prepare, &config);
            let check_slots = resolve_check_slots(check_slots, &config)?;
            // The reserve default depends on what a lane is (issue #332): a
            // whole agent process, or a session sharing one. That is only
            // known once the batch's agents are, below.
            let reserve_overridden = per_lane_reserve_mb.is_some() || config.default_per_lane_reserve_mb().is_some();
            if tasks.is_empty() && task_files.is_empty() {
                bail!("at least one --task or --task-file is required");
            }
            if !names.is_empty() && names.len() != tasks.len() {
                bail!(
                    "--name given {} time(s) but --task given {} time(s) -- give exactly one \
                     --name per --task (in the same order), or omit --name entirely for the \
                     default naming scheme on every task. --task-file entries are named from \
                     their file stem, not from --name",
                    names.len(),
                    tasks.len()
                );
            }
            for n in &names {
                validate_workspace_name(n)?;
            }
            let agent = resolve_default_agent(agent, &config);
            let safety = safety.or_else(|| config.default_safety().map(str::to_string));
            let default_agent = agent
                .as_deref()
                .map(|name| {
                    AgentKind::parse(name)
                        .map(|kind| (kind, name))
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "unknown --agent '{name}' (expected claude, copilot, codex, gemini, or agy) -- \
                                 try: pact doctor"
                            )
                        })
                })
                .transpose()?;
            let mut batch: Vec<SpawnManyTask> = Vec::with_capacity(tasks.len() + task_files.len());
            let mut batch_agents: Vec<(AgentKind, String)> = Vec::with_capacity(batch.capacity());
            for (index, raw) in tasks.iter().enumerate() {
                let (agent, task, agent_name) = parse_task_spec(raw, default_agent)?;
                let model = config.resolve_model(model.as_deref(), tier.as_deref(), &agent_name)?;
                batch_agents.push((agent, agent_name));
                batch.push(SpawnManyTask { agent, task, name: names.get(index).cloned(), model });
            }
            for raw in &task_files {
                let (agent, task, agent_name, name) = parse_task_file_spec(raw, default_agent)?;
                let model = config.resolve_model(model.as_deref(), tier.as_deref(), &agent_name)?;
                batch_agents.push((agent, agent_name));
                batch.push(SpawnManyTask { agent, task, name: Some(name), model });
            }
            if let Some(dup) = first_duplicate(&batch.iter().filter_map(|t| t.name.clone()).collect::<Vec<_>>()) {
                bail!(
                    "workspace name '{dup}' was given more than once (via --name or a --task-file stem) \
                     -- workspace names must be unique within one spawn-many batch"
                );
            }
            let agents: Vec<AgentKind> = batch.iter().map(|t| t.agent).collect();
            let runtime = pact_core::effective_runtime(requested_runtime, &agents);
            let admission = pact_core::AdmissionPolicy {
                max_concurrent: max_concurrent.or(config.default_max_concurrent()).unwrap_or(2),
                min_free_mem_mb: min_free_mem_mb.or(config.default_min_free_mem_mb()).unwrap_or(1500),
                stagger: std::time::Duration::from_millis(stagger_ms.or(config.default_stagger_ms()).unwrap_or(2000)),
                per_lane_reserve_mb: per_lane_reserve_mb
                    .or(config.default_per_lane_reserve_mb())
                    .unwrap_or_else(|| pact_core::AdmissionPolicy::default_per_lane_reserve_mb(runtime)),
                settled_lane_mb: 0,
            };

            if !dry_run {
                let mut warned_agents = std::collections::HashSet::new();
                for (kind, agent_name) in &batch_agents {
                    if !warned_agents.insert(*kind) {
                        continue;
                    }
                    warn_unattended(*kind, agent_name, safety.as_deref());
                }
            }

            let overlaps = pact_core::predict_task_overlap(&batch);
            if !overlaps.is_empty() {
                eprintln!(
                    "warning: {} of your tasks mention the same file(s) in their task text \
                     -- this is only a prompt-text heuristic, not real conflict detection (no \
                     files have been claimed yet, and it can both miss real overlaps and flag \
                     read-only mentions). Consider separating that work:",
                    distinct_overlapping_task_count(&overlaps)
                );
                for overlap in &overlaps {
                    let indices: Vec<String> = overlap.task_indices.iter().map(|i| i.to_string()).collect();
                    eprintln!("  possible overlap: '{}' mentioned by tasks #{}", overlap.token, indices.join(", #"));
                }
                // In a shared tree there is no per-lane isolation to absorb a
                // real collision, so the heuristic's warning becomes a refusal
                // (issue #315) unless the caller takes responsibility.
                if shared_tree && !allow_overlap {
                    bail!(
                        "--shared-tree refused: the tasks above mention the same file(s), and lanes in a \
                         shared tree have no isolation if that is a real write overlap. Split the work so \
                         each file belongs to one task, drop --shared-tree to use isolated worktrees and \
                         merge-all, or pass --allow-overlap if these mentions are read-only."
                    );
                }
            }

            let coord_override = coord_command.map(|command| CoordServerOverride {
                command,
                args: coord_args,
            });

            if dry_run {
                println!(
                    "admission: at most {} agent{} running at once, {} MB free memory required before each launch \
                     (each running agent reserves {} MB against that{}), {} ms between launches",
                    admission.max_concurrent,
                    if admission.max_concurrent == 1 { "" } else { "s" },
                    admission.min_free_mem_mb,
                    admission.per_lane_reserve_mb,
                    if reserve_overridden { String::new() } else { format!(", the default for the {runtime} runtime") },
                    admission.stagger.as_millis()
                );
                for (index, task) in batch.iter().enumerate() {
                    let preview = orchestrator.spawn_preview(
                        task.agent,
                        &task.task,
                        task.name.as_deref(),
                        safety.as_deref(),
                        coord_override.as_ref(),
                        !no_lean,
                        task.model.as_deref(),
                    )?;
                    println!("task #{index} ({}):", agent_label(task.agent));
                    print_spawn_preview(&preview, deps);
                }
                print_prepare_preview(&prepare);
                print_runtime_preview(requested_runtime, runtime, &agents, batch.len());
                if estimate_cost {
                    print_cost_estimate(&batch);
                }
                return Ok(());
            }

            let requested = batch.len();
            let spawn_options = pact_core::SpawnOptions {
                safety_override: safety.as_deref(),
                coord_override: coord_override.as_ref(),
                deps,
                lean: !no_lean,
                admission,
                shared_tree,
                runtime,
                prepare: &prepare,
                model: None,
                report_contract: false,
                check_slots,
            };
            let results = orchestrator.spawn_many(batch, &spawn_options, |index, agent, event| {
                print_event_labeled(&format!("{}:{index}", agent_label(*agent)), event, verbose);
            });

            let report = SpawnManyReport::new(requested, results);
            let mut batch_usage: Option<pact_core::Usage> = None;
            for outcome in &report.outcomes {
                match &outcome.result {
                    Ok((workspace, run)) => {
                        println!("workspace {} ({})", workspace.id, workspace.branch);
                        println!("  path: {}", workspace.path.display());
                        println!(
                            "  {}: {}",
                            if run.success { "done" } else { "failed" },
                            run.summary
                        );
                        // Issue #241: an end-of-run summary must actually
                        // say what happened, not just "done" -- how long
                        // each workspace took and whether dependency prep
                        // hit the shared cache, both already recorded via
                        // RunMetadata/ManagerPrepReport but never
                        // surfaced here before.
                        if let Some(meta) = orchestrator.run_metadata(&workspace.id) {
                            println!("  duration: {}s", meta.ended_at.saturating_sub(meta.started_at));
                            if let Some(usage) = &meta.usage {
                                println!("  usage: {usage}");
                                let total = batch_usage.get_or_insert(pact_core::Usage { premium_requests: None, usd: 0.0, model: None });
                                total.usd += usage.usd;
                                if let Some(requests) = usage.premium_requests {
                                    *total.premium_requests.get_or_insert(0.0) += requests;
                                }
                            }
                        }
                        if let Some(reports) = orchestrator.dependency_prep_report(&workspace.id) {
                            println!("  dependencies: {}", dependency_summary_line(&reports));
                        }
                    }
                    Err(err) => {
                        println!(
                            "task #{} ({}): FAILED before/during launch -- {err:#}",
                            outcome.index,
                            agent_label(outcome.agent)
                        );
                    }
                }
            }
            // Printed unconditionally -- issue #231: "everything worked"
            // must be as visible and greppable as "something failed", and
            // exiting via this report's own exit_code() (not an ad hoc
            // bool tracked alongside the loop above) makes it structurally
            // impossible to report 0 while requested != created.
            println!("{}", report.summary_line());
            if let Some(usage) = &batch_usage {
                println!("batch usage: {usage}");
            }
            let exit_code = report.exit_code();
            if exit_code != 0 {
                std::process::exit(exit_code);
            }
        }
        Command::Run {
            task,
            task_file,
            agent,
            max_units,
            verify,
            plan,
            dry_run,
            repair_attempts,
            plan_retries,
            verify_timeout,
            allow_dirty,
            safety,
            deps,
            no_deps,
            no_lean,
            max_concurrent,
            min_free_mem_mb,
            stagger_ms,
            per_lane_reserve_mb,
            check_slots,
            runtime,
            prepare,
            model,
            tier,
        } => {
            if max_units == Some(0) {
                bail!("--max-units must be at least 1");
            }
            let task = match (task, task_file) {
                (Some(text), _) => text,
                (None, Some(path)) => std::fs::read_to_string(&path)
                    .with_context(|| format!("reading --task-file {}", path.display()))?
                    .trim()
                    .to_string(),
                (None, None) => bail!("give the task as an argument or with --task-file"),
            };
            if task.is_empty() {
                bail!("the task is empty");
            }
            let verify_timeout = match verify_timeout {
                Some(text) => config::parse_duration(&text).context("--verify-timeout")?,
                None => config.default_verify_timeout()?.unwrap_or(pact_core::run::DEFAULT_VERIFY_TIMEOUT),
            };
            if verify_timeout.is_zero() {
                bail!("--verify-timeout must be more than zero");
            }
            let deps = resolve_deps_mode(deps, no_deps, &config)?;
            let requested_runtime = resolve_runtime(runtime, &config)?;
            let prepare = resolve_prepare(prepare, &config);
            let check_slots = resolve_check_slots(check_slots, &config)?;
            let agent_name = resolve_default_agent(agent, &config)
                .ok_or_else(|| anyhow::anyhow!("no agent given: pass --agent or set defaults.agent in pact.toml"))?;
            let kind = AgentKind::parse(&agent_name).ok_or_else(|| {
                anyhow::anyhow!("unknown --agent '{agent_name}' (expected claude, copilot, codex, gemini, or agy) -- try: pact doctor")
            })?;
            let model = config.resolve_model(model.as_deref(), tier.as_deref(), &agent_name)?;
            let runtime = pact_core::effective_runtime(requested_runtime, &[kind]);
            let safety = safety.or_else(|| config.default_safety().map(str::to_string));
            let min_free_mem_mb = min_free_mem_mb.or(config.default_min_free_mem_mb()).unwrap_or(1500);
            let per_lane_reserve_mb = per_lane_reserve_mb
                .or(config.default_per_lane_reserve_mb())
                .unwrap_or_else(|| pact_core::AdmissionPolicy::default_run_lane_reserve_mb(runtime));
            // Issue #356: unless told otherwise, ask the planner for as many
            // units as this machine can run at once, and let that many run.
            let unit_limit = max_units.unwrap_or(pact_core::MAX_AUTO_UNITS);
            let max_units = match max_units {
                Some(n) => n,
                None => {
                    let sizing = pact_core::AdmissionPolicy { max_concurrent: usize::MAX, min_free_mem_mb, stagger: std::time::Duration::ZERO, per_lane_reserve_mb, settled_lane_mb: 0 };
                    let available_mb = pact_core::available_memory_mb();
                    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
                    let units = pact_core::suggested_units(&sizing, available_mb, cores);
                    println!(
                        "sizing: up to {units} units for this machine ({available_mb} MB available, {per_lane_reserve_mb} MB reserved per lane above a {min_free_mem_mb} MB floor, {cores} cores); pass --max-units to override"
                    );
                    units
                }
            };
            let admission = pact_core::AdmissionPolicy {
                max_concurrent: max_concurrent.or(config.default_max_concurrent()).unwrap_or(max_units),
                min_free_mem_mb,
                stagger: std::time::Duration::from_millis(stagger_ms.or(config.default_stagger_ms()).unwrap_or(2000)),
                per_lane_reserve_mb,
                settled_lane_mb: pact_core::AdmissionPolicy::run_lane_settled_mb(runtime),
            };
            if !dry_run {
                warn_unattended(kind, &agent_name, safety.as_deref());
            }
            let spawn_options = pact_core::SpawnOptions {
                safety_override: safety.as_deref(),
                coord_override: None,
                deps,
                lean: !no_lean,
                admission,
                shared_tree: true,
                runtime,
                prepare: &prepare,
                model: model.as_deref(),
                report_contract: false,
                check_slots,
            };
            let run_options = pact_core::run::RunOptions {
                agent: kind,
                max_units,
                unit_limit,
                verify: &verify,
                plan_path: plan.as_deref(),
                dry_run,
                plan_retries,
                repair_attempts,
                verify_timeout,
                allow_dirty,
                spawn: spawn_options,
            };
            let report = orchestrator.run_task(&task, &run_options, |index, agent, event| {
                let label = if index == usize::MAX { "planner".to_string() } else { format!("{}:{index}", agent_label(*agent)) };
                print_event_labeled(&label, event, verbose);
            })?;
            print_run_report(&report, &orchestrator);
            if !report.succeeded() {
                // 3 for "could not judge", so a script can tell it from a real
                // failure (1) and from clap's usage errors (2). The worst
                // verdict across the commands decides, so one real failure
                // beside an inconclusive check is still a failure.
                let inconclusive = report.ownership.is_empty() && report.worst_verdict() == Some(pact_core::run::Verdict::Inconclusive);
                std::process::exit(if inconclusive { 3 } else { 1 });
            }
        }
        Command::List { json: true } => {
            println!("{}", serde_json::to_string_pretty(&orchestrator.entries()?)?);
        }
        Command::List { json: false } => {
            let workspaces = orchestrator.list()?;
            if workspaces.is_empty() {
                println!("no active workspaces");
            }
            for workspace in workspaces {
                let dirty = match orchestrator.is_dirty(&workspace.id) {
                    Ok(true) => "dirty",
                    Ok(false) => "clean",
                    Err(_) => "unknown", // e.g. workspace directory itself is gone
                };
                // Distinguishes "clean because the run genuinely touched
                // nothing" from plain "clean" (which also covers the
                // normal post-commit/merge case) -- issue #212, outside
                // report: a task that should have failed loudly instead
                // reported success with zero files touched, and pact's
                // own [clean] display looked identical to a legitimate
                // read-only task. Informational only, not a fail signal --
                // a genuinely read-only task also touches zero files.
                let no_files_touched = dirty == "clean"
                    && orchestrator
                        .run_metadata(&workspace.id)
                        .is_some_and(|meta| meta.exit_success && !meta.files_touched);
                let suffix = if no_files_touched { ", no files touched" } else { "" };
                println!(
                    "{}  {}  {}  [{dirty}{suffix}]",
                    workspace.id,
                    workspace.branch,
                    workspace.path.display()
                );
                println!("    task: {}", task_headline(&workspace.task, &workspace.id));
                if let Some(batch) = &workspace.shared_batch {
                    println!("    shared tree: lane of batch {batch} (same worktree as its sibling lanes; commit-all/merge-all treat the batch as one workspace)");
                }
                if let Some(session) = &workspace.acp_session {
                    println!("    runtime: acp session {session} inside the shared agent process (teardown cancels the session, never the process)");
                }
                if !workspace.linked_paths.is_empty() {
                    println!("    linked (shared with repo root): {}", workspace.linked_paths.join(", "));
                }
                // A recorded agent_pid that's still alive is either a
                // normal in-progress spawn, or -- if the `pact` process
                // that launched it crashed -- an orphan `teardown --force`
                // hasn't cleaned up yet (issue #108). Can't distinguish
                // those two cases from here, so surface the raw fact
                // rather than guessing; a stale (dead) pid is worth
                // knowing about too, since it means metadata wasn't
                // cleared after the agent actually finished.
                if let Some(pid) = workspace.agent_pid {
                    let status = if pact_core::agent_process_alive(pid) { "running" } else { "not running" };
                    println!("    agent pid: {pid} ({status})");
                }
            }
        }
        Command::Status { json } => {
            run_status(&orchestrator, json)?;
        }
        Command::Diff { id } => {
            let diff = orchestrator.diff(&id)?;
            println!("workspace {id}: committed on branch (vs. merge-base)");
            if diff.commit_log.is_empty() {
                println!("  (no commits on this branch yet)");
            } else {
                for line in diff.commit_log.lines() {
                    println!("  {line}");
                }
                for line in diff.committed_summary.lines() {
                    println!("  {line}");
                }
            }
            println!("workspace {id}: uncommitted (working tree)");
            if diff.uncommitted_status.is_empty() {
                println!("  (clean)");
            } else {
                for line in diff.uncommitted_status.lines() {
                    println!("  {line}");
                }
                for line in diff.uncommitted_summary.lines() {
                    println!("  {line}");
                }
            }
        }
        Command::Inspect { id } => {
            print_inspect(&orchestrator, &id)?;
        }
        Command::CommitAll { id } => {
            let ids: Vec<String> = match id {
                Some(id) => vec![id],
                None => {
                    // One commit per shared tree (issue #315): the lanes of a
                    // batch all point at the same worktree, so the batch
                    // stands in for them and the lanes are skipped.
                    let all = orchestrator.list()?;
                    let present: std::collections::HashSet<String> = all.iter().map(|w| w.id.clone()).collect();
                    all.into_iter()
                        .filter(|w| !w.shared_batch.as_ref().is_some_and(|b| present.contains(b)))
                        .map(|w| w.id)
                        .collect()
                }
            };
            if ids.is_empty() {
                println!("no active workspaces");
                return Ok(());
            }

            let mut any_failed = false;
            for id in ids {
                match orchestrator.commit_all(&id) {
                    Ok(true) => println!("{id}: committed"),
                    Ok(false) => println!("{id}: clean, nothing to commit"),
                    Err(err) => {
                        println!("{id}: failed to commit: {err:#}");
                        any_failed = true;
                    }
                }
            }
            if any_failed {
                std::process::exit(1);
            }
        }
        Command::Conflicts => {
            let conflicts = orchestrator.detect_conflicts()?;
            print_conflicts(&conflicts);
        }
        Command::CoordStatus => {
            let status = orchestrator.coord_status()?;
            let active_workspace_ids: Vec<String> = orchestrator.list()?.into_iter().map(|w| w.id).collect();
            print_coord_status(&status, &active_workspace_ids);
        }
        Command::Gc { older_than, dry_run } => {
            let older_than = config::parse_duration(&older_than).context("--older-than")?;
            let items = orchestrator.gc(older_than, dry_run)?;
            let mut total: u64 = items.iter().map(|item| item.bytes).sum();
            for item in &items {
                println!("{} ({})", item.path.display(), human_size(item.bytes));
            }
            let cutoff = std::time::SystemTime::now().checked_sub(older_than).unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            let coord_dirs = pact_coord::prunable_dirs(cutoff)?;
            for dir in &coord_dirs {
                let owner = match &dir.repo {
                    Some(repo) => format!("coordination database of {}, which no longer exists", repo.display()),
                    None => "coordination database of an unrecorded repository".to_string(),
                };
                println!("{} ({}, {owner})", dir.path.display(), human_size(dir.bytes));
                total += dir.bytes;
                if !dry_run {
                    if let Err(err) = std::fs::remove_dir_all(&dir.path) {
                        tracing::warn!("gc: could not remove {}: {err}", dir.path.display());
                    }
                }
            }
            println!(
                "{} {} item(s), {}",
                if dry_run { "would remove" } else { "removed" },
                items.len() + coord_dirs.len(),
                human_size(total)
            );
        }
        Command::ClearLeases => {
            let removed = orchestrator.clear_leases()?;
            println!("cleared {removed} lease(s)");
        }
        Command::History { workspace, since, op_type, limit, json } => {
            let filter = pact_coord::HistoryFilter { workspace_id: workspace, since, op_type, limit };
            let operations = orchestrator.history(&filter)?;
            print_history(&operations, json);
        }
        Command::MergeAll { ids, into, dry_run, append_only, test_cmd, arbiter_agent, arbiter_safety, require_passing_tests, gate, prepare } => {
            let ids = if ids.is_empty() { None } else { Some(ids) };
            let prepare = resolve_prepare(prepare, &config);
            let arbiter_agent = arbiter_agent
                .or_else(|| config.default_agent().map(str::to_string))
                .unwrap_or_else(|| "claude".to_string());
            let arbiter_safety = arbiter_safety.or_else(|| config.default_safety().map(str::to_string));
            let arbiter = build_arbiter_config(test_cmd, &arbiter_agent, arbiter_safety)?;
            let report = orchestrator.merge_all(
                ids.as_deref(),
                into.as_deref(),
                &append_only,
                arbiter.as_ref(),
                require_passing_tests.as_deref(),
                gate.into(),
                &prepare,
                dry_run,
            )?;
            print_merge_report(&report);
            // Exit 1 is reserved for a hard/unexpected failure (the `?`
            // above already exits 1 on one, via anyhow::Result's
            // Termination impl). One or more workspaces skipped -- a real
            // conflict, or the moving-base check -- is a distinct, softer
            // outcome: some work landed, it's just not everything. A CI
            // wrapper around `pact merge-all` shouldn't have to treat a
            // 50%-successful run identically to a crash.
            if !report.skipped.is_empty() {
                std::process::exit(2);
            }
        }
        Command::Resolve { workspace, abandon, append_only, test_cmd, arbiter_agent, arbiter_safety } => {
            let Some(workspace_id) = workspace else {
                if abandon {
                    bail!("--abandon requires a workspace id");
                }
                let open = orchestrator.open_conflicts()?;
                print_open_conflicts(&open);
                return Ok(());
            };

            if abandon {
                if orchestrator.abandon_conflict(&workspace_id)? {
                    println!("abandoned the open conflict for workspace {workspace_id}");
                } else {
                    println!("no open conflict recorded for workspace {workspace_id}");
                }
                return Ok(());
            }

            let arbiter_agent = arbiter_agent
                .or_else(|| config.default_agent().map(str::to_string))
                .unwrap_or_else(|| "claude".to_string());
            let arbiter_safety = arbiter_safety.or_else(|| config.default_safety().map(str::to_string));
            let arbiter = build_arbiter_config(test_cmd, &arbiter_agent, arbiter_safety)?;
            let resolution = orchestrator.resolve_conflict(&workspace_id, &append_only, arbiter.as_ref())?;
            match resolution.outcome {
                pact_core::ResolveOutcome::Resolved { auto_resolved, arbiter_resolved } => {
                    println!("resolved: workspace {workspace_id} merged cleanly");
                    if !auto_resolved.is_empty() {
                        println!("  auto-resolved: {}", auto_resolved.join(", "));
                    }
                    if !arbiter_resolved.is_empty() {
                        println!("  arbiter-resolved: {}", arbiter_resolved.join(", "));
                    }
                }
                pact_core::ResolveOutcome::StillConflicted { files } => {
                    println!("still conflicted: {}", files.join(", "));
                    std::process::exit(2);
                }
            }
        }
        Command::Teardown {
            id,
            keep_branch,
            force,
        } => {
            let ids: Vec<String> = match id {
                Some(id) => vec![id],
                None => {
                    // Lanes before their batch (issue #315): a batch refuses
                    // teardown while any of its lanes still exists, so the
                    // all-workspaces sweep has to drop the lanes first.
                    let mut all = orchestrator.list()?;
                    all.sort_by_key(|w| w.shared_batch.is_none());
                    all.into_iter().map(|w| w.id).collect()
                }
            };
            if ids.is_empty() {
                println!("no active workspaces");
                return Ok(());
            }

            let all_conflicts = orchestrator.detect_conflicts().ok();
            let mut any_failed = false;
            for id in ids {
                // Computed *before* removal -- workspace_changes needs the
                // branch, which teardown deletes. Informational only: this
                // never blocks the teardown itself, only warns.
                if let Some(all) = &all_conflicts {
                    let relevant: Vec<FileConflict> =
                        all.iter().filter(|c| c.workspace_ids.iter().any(|w| w == &id)).cloned().collect();
                    if !relevant.is_empty() {
                        eprintln!("warning: workspace {id} shares changes with another active workspace:");
                        print_conflicts(&relevant);
                    }
                }

                match orchestrator.teardown(&id, keep_branch, force) {
                    Ok(()) => println!("removed workspace {id}"),
                    Err(err) => {
                        println!("{id}: failed to tear down: {err:#}");
                        any_failed = true;
                    }
                }
            }
            if any_failed {
                std::process::exit(1);
            }
        }
        Command::Land { ids, pr } => {
            let mut any_failed = false;
            for id in ids {
                match orchestrator.land(&id, pr) {
                    Ok(outcome) => println!("{}", land_line(&outcome)),
                    Err(err) => {
                        println!("{id}: not landed: {err:#}");
                        any_failed = true;
                    }
                }
            }
            if any_failed {
                std::process::exit(1);
            }
        }
        Command::Discard { ids } => {
            let mut any_failed = false;
            for id in ids {
                match orchestrator.discard(&id) {
                    Ok(outcome) => println!(
                        "discarded workspace {id} and branch {} ({} uncommitted file(s), {} commit(s))",
                        outcome.branch, outcome.uncommitted_files, outcome.commits
                    ),
                    Err(err) => {
                        println!("{id}: not discarded: {err:#}");
                        any_failed = true;
                    }
                }
            }
            if any_failed {
                std::process::exit(1);
            }
        }
        Command::McpServe { .. } => unreachable!("handled above, before the orchestrator opens"),
        Command::Completions { .. } => unreachable!("handled above, before the orchestrator opens"),
        Command::Doctor { .. } => unreachable!("handled above, before the orchestrator opens"),
        Command::Init { .. } => unreachable!("handled above, before the orchestrator opens"),
        Command::Demo => unreachable!("handled above, before the orchestrator opens"),
        Command::Fleet(_) => unreachable!("handled above, before the orchestrator opens"),
        Command::Ui(_) => unreachable!("handled above, before the orchestrator opens"),
    }

    Ok(())
}

/// The task on one line for `pact list`: whitespace collapsed and cut at
/// `TASK_HEADLINE_CHARS`, since a `pact run` lane's task is its whole
/// rendered brief.
fn task_headline(task: &str, id: &str) -> String {
    const TASK_HEADLINE_CHARS: usize = 120;
    let collapsed = task.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= TASK_HEADLINE_CHARS {
        return collapsed;
    }
    let cut: String = collapsed.chars().take(TASK_HEADLINE_CHARS).collect();
    format!("{}... (full text: pact inspect {id})", cut.trim_end())
}

fn land_line(outcome: &pact_core::LandOutcome) -> String {
    let id = &outcome.id;
    let target = &outcome.target_branch;
    let commits = outcome.commits;
    match outcome.kind {
        pact_core::LandKind::FastForward => {
            format!("landed {id} on {target}: fast-forwarded {commits} commit(s); workspace and branch removed")
        }
        pact_core::LandKind::Merge => {
            format!("landed {id} on {target}: merged {commits} commit(s); workspace and branch removed")
        }
        pact_core::LandKind::NothingToLand => {
            format!("{id} had no changes to land on {target}; workspace and branch removed")
        }
        pact_core::LandKind::PullRequest => format!(
            "opened a pull request for {id} into {target}: {}; worktree removed, branch {} kept",
            outcome.pr_url.as_deref().unwrap_or("(gh printed no link)"),
            outcome.branch
        ),
    }
}

/// Prints a `merge-all` report -- the merge order/outcome for a real run,
/// or just the planned order for `--dry-run` (see `MergeReport::dry_run`).
fn print_merge_report(report: &MergeReport) {
    if report.dry_run {
        println!("dry run: would merge onto '{}' from {}", report.target_branch, short(&report.base_commit));
        println!(
            "  planned order (risk score -- changed-file count plus a penalty for central \
             files/lockfiles/files shared with another workspace in this batch, see docs/design/vcs.md):"
        );
        for workspace in &report.planned {
            let commit_note = if workspace.would_auto_commit { ", uncommitted changes would be committed first" } else { "" };
            println!("    {} (risk: {}{commit_note})", workspace.id, workspace.risk_score);
        }
        // Issue #236: don't present a tied score as if it were a real
        // decision -- with 2+ workspaces this heuristic can still tie
        // (e.g. every workspace shares the same one file with all the
        // others), in which case "least risky first" has degenerated to
        // creation order and the honest thing is to say so.
        if report.planned.len() > 1 && report.planned.iter().all(|w| w.risk_score == report.planned[0].risk_score) {
            println!(
                "  note: every workspace scored equally -- this heuristic found no signal to \
                 order by, so the order above is just creation order, not a real risk ranking"
            );
        }
    } else {
        println!("merged onto '{}' from {}", report.target_branch, short(&report.base_commit));
        if report.merged.is_empty() {
            println!("  (nothing merged cleanly)");
        }
        for workspace in &report.merged {
            println!("  merged  {} ({})", workspace.id, workspace.branch);
            if !workspace.auto_resolved.is_empty() {
                println!("          auto-resolved: {}", workspace.auto_resolved.join(", "));
            }
            if !workspace.arbiter_resolved.is_empty() {
                println!("          arbiter-resolved (agent + tests verified): {}", workspace.arbiter_resolved.join(", "));
            }
        }
    }

    if !report.skipped.is_empty() {
        println!("skipped -- needs a human:");
        for workspace in &report.skipped {
            println!("  {} ({}): {}", workspace.id, workspace.branch, workspace.reason);
        }
    }
    if !report.conflicted.is_empty() {
        println!("(a real conflict, not just a moving base, is resumable later: `pact resolve <id>`)");
    }
}

fn print_open_conflicts(open: &[pact_coord::PersistedConflict]) {
    if open.is_empty() {
        println!("no open conflicts");
        return;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    println!("open conflicts:");
    for conflict in open {
        let age = (now - conflict.created_at).max(0);
        println!(
            "  {} -> {} ({age}s ago): {}",
            conflict.workspace_id,
            conflict.target_branch,
            conflict.files.join(", ")
        );
    }
}

/// Builds an `ArbiterConfig` from `merge-all`/`resolve`'s shared
/// `--test-cmd`/`--arbiter-agent`/`--arbiter-safety` flags -- `None`
/// unless `--test-cmd` is given, since presence of that flag is what
/// turns Arbiter on at all for either command.
fn build_arbiter_config(
    test_cmd: Option<String>,
    arbiter_agent: &str,
    arbiter_safety: Option<String>,
) -> Result<Option<pact_core::ArbiterConfig>> {
    let Some(test_cmd) = test_cmd else { return Ok(None) };
    let agent = AgentKind::parse(arbiter_agent).ok_or_else(|| {
        anyhow::anyhow!(
            "unknown --arbiter-agent '{arbiter_agent}' (expected claude, copilot, codex, gemini, or agy) -- \
             try: pact doctor"
        )
    })?;
    Ok(Some(pact_core::ArbiterConfig { agent, safety_override: arbiter_safety, test_cmd }))
}

fn short(sha: &str) -> &str {
    &sha[..sha.len().min(12)]
}

/// Prints a cross-workspace conflict report -- shared by the standalone
/// `conflicts` command and the informational warning `teardown` prints
/// before removing a workspace that shares changes with another.
fn print_conflicts(conflicts: &[FileConflict]) {
    if conflicts.is_empty() {
        println!("no cross-workspace conflicts found");
        return;
    }
    for conflict in conflicts {
        println!(
            "  {} -- touched by workspaces: {}",
            conflict.file,
            conflict.workspace_ids.join(", ")
        );
        for (pattern, holder) in &conflict.related_leases {
            println!("    lease: '{pattern}' held by {holder}");
        }
        if conflict.related_message_count > 0 {
            println!(
                "    {} related coordination message(s) -- see the message log for context",
                conflict.related_message_count
            );
        }
    }
}

/// Prints `pact history` results -- see docs/design/coord.md ("
/// Operation log / `pact history` (issue #84)"). `--json` prints the raw
/// rows; otherwise a compact, type-specific one-line summary derived from
/// each operation's `detail`, falling back to the raw JSON for any
/// `op_type` this doesn't have a specific summary for.
fn print_history(operations: &[pact_coord::Operation], json: bool) {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(operations).unwrap_or_else(|e| format!("error serializing result: {e}"))
        );
        return;
    }

    if operations.is_empty() {
        println!("no operations recorded");
        return;
    }

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    for op in operations {
        let age = (now - op.created_at).max(0);
        let workspace = op.workspace_id.as_deref().unwrap_or("-");
        println!("{age}s ago  {:<17} {workspace:<10} {}", op.op_type, history_summary(op));
    }
}

fn history_summary(op: &pact_coord::Operation) -> String {
    let d = &op.detail;
    match op.op_type.as_str() {
        "claim" => format!(
            "{} (conflicts: {})",
            d.get("patterns").cloned().unwrap_or_default(),
            d.get("has_conflicts").and_then(|v| v.as_bool()).unwrap_or(false)
        ),
        "release" => format!(
            "{} ({} released)",
            d.get("patterns").cloned().unwrap_or_default(),
            d.get("released").and_then(|v| v.as_i64()).unwrap_or(0)
        ),
        "broadcast" => format!("\"{}\"", d.get("subject").and_then(|v| v.as_str()).unwrap_or("")),
        "message" => format!(
            "to {}: \"{}\"",
            d.get("to").and_then(|v| v.as_str()).unwrap_or("?"),
            d.get("subject").and_then(|v| v.as_str()).unwrap_or("")
        ),
        "merge_all" => format!(
            "-> {}: merged {}, skipped {}{}",
            d.get("target_branch").and_then(|v| v.as_str()).unwrap_or("?"),
            d.get("merged").and_then(|v| v.as_array()).map(Vec::len).unwrap_or(0),
            d.get("skipped").and_then(|v| v.as_array()).map(Vec::len).unwrap_or(0),
            if d.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(false) { " (dry run)" } else { "" }
        ),
        "arbiter_decision" => format!(
            "{}: {}",
            d.get("files").cloned().unwrap_or_default(),
            if d.get("accepted").and_then(|v| v.as_bool()).unwrap_or(false) { "accepted" } else { "rejected" }
        ),
        "teardown" => format!(
            "force={} keep_branch={}",
            d.get("force").and_then(|v| v.as_bool()).unwrap_or(false),
            d.get("keep_branch").and_then(|v| v.as_bool()).unwrap_or(false)
        ),
        "conflict_resolve" => {
            let target = d.get("target_branch").and_then(|v| v.as_str()).unwrap_or("?");
            if d.get("abandoned").and_then(|v| v.as_bool()).unwrap_or(false) {
                format!("-> {target}: abandoned")
            } else {
                let resolved = d.get("resolved").and_then(|v| v.as_bool()).unwrap_or(false);
                format!("-> {target}: {}", if resolved { "resolved" } else { "still conflicted" })
            }
        }
        _ => d.to_string(),
    }
}

/// Prints a `pact coord-status` snapshot -- see docs/design/coord.md ("
/// Coord status") for why this exists (issue #64: the coordination layer
/// was otherwise a black box from the outside).
/// Everything pact knows about one workspace, aggregated from existing
/// data sources -- see docs/design/cli.md ("`pact inspect`", issue
/// #16). Read-only, computes nothing new.
fn print_inspect(orchestrator: &Orchestrator, id: &str) -> Result<()> {
    let workspace = orchestrator.get_workspace(id)?;
    println!("workspace {} ({})", workspace.id, workspace.branch);
    println!("  path: {}", workspace.path.display());
    println!("  task: {}", workspace.task);
    println!("  base commit: {}", short(&workspace.base_commit));
    if !workspace.linked_paths.is_empty() {
        println!(
            "  linked (shared with repo root, not a private copy): {}",
            workspace.linked_paths.join(", ")
        );
    }
    if let Some(session_id) = &workspace.session_id {
        println!("  agent session id: {session_id}");
    }
    match orchestrator.is_dirty(id) {
        Ok(true) => println!("  status: dirty"),
        Ok(false) => println!("  status: clean"),
        Err(_) => println!("  status: unknown (workspace directory may be gone)"),
    }
    match workspace.agent_pid {
        Some(pid) => {
            let status = if pact_core::agent_process_alive(pid) { "running" } else { "not running" };
            println!("  agent pid: {pid} ({status})");
        }
        None => println!("  agent pid: none recorded"),
    }

    println!();
    println!("dependency prep:");
    match orchestrator.dependency_prep_report(id) {
        Some(reports) if reports.is_empty() => println!("  no package managers detected"),
        Some(reports) => {
            for report in reports {
                let outcome = if report.success { "ok" } else { "failed" };
                println!("  {} via {} [{outcome}]", report.manager, report.strategy);
                for warning in &report.warnings {
                    println!("    warning: {warning}");
                }
            }
        }
        None => println!("  no record (workspace wasn't spawned in this session, or the record is missing)"),
    }
    if let Some(reports) = orchestrator.prepare_report(id) {
        println!("prepare commands (issue #301):");
        for report in reports {
            println!(
                "  `{}` [{}] {:.1}s",
                report.command,
                if report.success { "ok" } else { "failed" },
                report.duration_ms as f64 / 1000.0
            );
            for line in report.output_tail.lines() {
                println!("    {line}");
            }
        }
    }

    println!();
    println!("last run:");
    match orchestrator.run_metadata(id) {
        Some(run) => {
            let duration = run.ended_at.saturating_sub(run.started_at);
            println!("  agent: {}", run.agent);
            match (&run.model, &run.effective_model) {
                (Some(requested), Some(effective)) if requested != effective => {
                    println!("  model: {effective} (WARNING: {requested} was requested)")
                }
                (_, Some(effective)) => println!("  model: {effective}"),
                (Some(requested), None) => println!("  model: {requested} (requested; the agent did not report what it ran)"),
                (None, None) => {}
            }
            println!("  command: {}", shell_command(&run.program, &run.args));
            println!("  {} in {duration}s: {}", if run.exit_success { "succeeded" } else { "failed" }, run.summary);
            if let Some(usage) = &run.usage {
                println!("  usage: {usage}");
            }
            if run.exit_success && !run.files_touched {
                println!(
                    "  note: reported success but touched zero files -- could be a legitimate \
                     read-only task, or a task that silently didn't do what it was asked (issue #212)"
                );
            }
            println!("  coordination: {}", run.coord_status.as_deref().unwrap_or("no coordination config attached"));
            println!("  log: {}", run.log_path.display());
        }
        None => println!("  no record (workspace wasn't spawned in this session, or the record is missing)"),
    }

    println!();
    println!("coordination:");
    let coord = orchestrator.coord_status()?;
    let own_leases: Vec<_> = coord.active_leases.iter().filter(|l| l.holder == id).collect();
    if own_leases.is_empty() {
        println!("  no active leases held by this workspace");
    } else {
        for lease in own_leases {
            println!("  claims '{}' (expires {})", lease.pattern, lease.expires_at);
        }
    }
    let own_pending = coord.pending_messages.iter().find(|p| p.agent_id == id).map(|p| p.pending).unwrap_or(0);
    println!("  {own_pending} unread message(s)");

    println!();
    match orchestrator.open_conflict_for(id) {
        Ok(Some(conflict)) => {
            println!("open conflict: against '{}', files: {}", conflict.target_branch, conflict.files.join(", "));
        }
        Ok(None) => println!("no open conflict"),
        Err(err) => println!("conflict lookup failed: {err:#}"),
    }

    println!();
    let filter = pact_coord::HistoryFilter {
        workspace_id: Some(id.to_string()),
        since: None,
        op_type: None,
        limit: Some(20),
    };
    let operations = orchestrator.history(&filter)?;
    println!("recent history (last {}):", operations.len());
    if operations.is_empty() {
        println!("  none recorded");
    } else {
        for op in &operations {
            println!("  [{}] {}", op.op_type, op.detail);
        }
    }

    Ok(())
}

fn print_coord_status(status: &pact_coord::CoordStatus, active_workspace_ids: &[String]) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    // Issue #235: "no active leases" alone is indistinguishable from "no
    // agent's MCP client ever connected to the coord server at all" --
    // both look identical, and only one of them means the coordination
    // layer is actually working. never_connected is computed from real
    // active workspaces (pact list), not just the coord DB, so an
    // already-torn-down workspace's silence doesn't get flagged here.
    let never_connected: Vec<&String> =
        active_workspace_ids.iter().filter(|id| !status.connected_agent_ids.contains(*id)).collect();

    if status.active_leases.is_empty() {
        if never_connected.is_empty() {
            println!("no active leases");
        } else {
            println!("no active leases (and no leases are possible -- see below)");
        }
    } else {
        println!("active leases:");
        for lease in &status.active_leases {
            let remaining = (lease.expires_at - now).max(0);
            println!("  '{}' held by {} (expires in {}s)", lease.pattern, lease.holder, remaining);
        }
    }

    let with_pending: Vec<_> = status.pending_messages.iter().filter(|p| p.pending > 0).collect();
    if with_pending.is_empty() {
        println!("no pending messages");
    } else {
        println!("pending messages:");
        for agent in with_pending {
            println!("  {}: {} unread", agent.agent_id, agent.pending);
        }
    }

    if !never_connected.is_empty() {
        println!(
            "warning: {} active workspace(s) never connected to the coordination server -- \
             claim_files/release_files/send_message/check_messages were never reachable for \
             them, not just unused:",
            never_connected.len()
        );
        for id in &never_connected {
            println!("  {id}");
        }
    }
}

/// One workspace's row in `pact status` -- combines `Workspace`, dirty
/// status, agent liveness, the `files_touched` annotation (issue #212),
/// and this workspace's own coordination claims/pending messages. See
/// docs/design/cli.md ("`pact status` (issue #221)").
struct StatusWorkspaceRow {
    workspace: pact_vcs::Workspace,
    dirty: Option<bool>,
    agent_alive: Option<bool>,
    no_files_touched: bool,
    pending_messages: i64,
    held_claims: Vec<String>,
    /// Whether this workspace's coord server ever completed an MCP
    /// `initialize` handshake -- issue #235.
    coord_connected: bool,
}

fn build_status_rows(orchestrator: &Orchestrator, coord: &pact_coord::CoordStatus) -> Result<Vec<StatusWorkspaceRow>> {
    let workspaces = orchestrator.list()?;
    Ok(workspaces
        .into_iter()
        .map(|workspace| {
            let dirty = orchestrator.is_dirty(&workspace.id).ok();
            let agent_alive = workspace.agent_pid.map(pact_core::agent_process_alive);
            let no_files_touched = dirty == Some(false)
                && orchestrator
                    .run_metadata(&workspace.id)
                    .is_some_and(|meta| meta.exit_success && !meta.files_touched);
            let pending_messages = coord
                .pending_messages
                .iter()
                .find(|p| p.agent_id == workspace.id)
                .map(|p| p.pending)
                .unwrap_or(0);
            let held_claims =
                coord.active_leases.iter().filter(|l| l.holder == workspace.id).map(|l| l.pattern.clone()).collect();
            let coord_connected = coord.connected_agent_ids.contains(&workspace.id);
            StatusWorkspaceRow {
                workspace,
                dirty,
                agent_alive,
                no_files_touched,
                pending_messages,
                held_claims,
                coord_connected,
            }
        })
        .collect())
}

/// Pattern-matched "what next" hints over `pact status`'s own snapshot --
/// static rules, no fuzzy logic, same shape as the existing error-message
/// hint chain (issue #123).
fn status_hints(rows: &[StatusWorkspaceRow], open_conflicts: &[pact_coord::PersistedConflict]) -> Vec<String> {
    let mut hints = Vec::new();
    let running = rows.iter().filter(|r| r.agent_alive == Some(true)).count();
    let zero_files: Vec<&str> = rows.iter().filter(|r| r.no_files_touched).map(|r| r.workspace.id.as_str()).collect();
    // Only a *finished* agent that never connected is worth flagging --
    // a still-running one may just not have launched mcp-serve yet. A
    // shared-tree batch runs no agent of its own; its lanes do.
    let batches: Vec<&str> = rows.iter().filter_map(|r| r.workspace.shared_batch.as_deref()).collect();
    let never_connected: Vec<&str> = rows
        .iter()
        .filter(|r| !r.coord_connected && r.agent_alive != Some(true) && !batches.contains(&r.workspace.id.as_str()))
        .map(|r| r.workspace.id.as_str())
        .collect();

    if running > 0 {
        hints.push(format!("{running} workspace(s) still running -- wait, or `pact list` for details"));
    }
    if let Some(first) = zero_files.first() {
        hints.push(format!("{} workspace(s) touched zero files -- inspect: pact inspect {first}", zero_files.len()));
    }
    if !never_connected.is_empty() {
        hints.push(format!(
            "{} workspace(s) finished without ever connecting to the coordination server -- \
             file leases/messages were never reachable for them: {}",
            never_connected.len(),
            never_connected.join(", ")
        ));
    }
    if !open_conflicts.is_empty() {
        hints.push(format!("{} open conflict(s) -- pact resolve --list", open_conflicts.len()));
    }
    if !rows.is_empty() && running == 0 && open_conflicts.is_empty() {
        hints.push(
            "all workspaces idle, no open conflicts: land one on your branch with `pact land <id>` \
             (a `pact run` batch lands whole), or combine several with `pact merge-all`"
                .to_string(),
        );
    }
    hints
}

/// `pact status` (issue #221) -- one screen aggregating `list`/
/// `coord-status`/`resolve --list`/`doctor`'s data, computing nothing new.
fn run_status(orchestrator: &Orchestrator, json: bool) -> Result<()> {
    let coord = orchestrator.coord_status()?;
    let open_conflicts = orchestrator.open_conflicts()?;
    let rows = build_status_rows(orchestrator, &coord)?;
    let hints = status_hints(&rows, &open_conflicts);
    let agents: Vec<(&str, Option<String>)> =
        AGENT_CHECKS.iter().map(|check| (check.label, doctor_check_version(check))).collect();

    if json {
        let workspaces_json: Vec<serde_json::Value> = rows
            .iter()
            .map(|row| {
                serde_json::json!({
                    "id": row.workspace.id,
                    "branch": row.workspace.branch,
                    "path": row.workspace.path,
                    "task": row.workspace.task,
                    "dirty": row.dirty,
                    "agent_pid": row.workspace.agent_pid,
                    "agent_alive": row.agent_alive,
                    "no_files_touched": row.no_files_touched,
                    "pending_messages": row.pending_messages,
                    "held_claims": row.held_claims,
                    "coord_connected": row.coord_connected,
                    "run_metadata": orchestrator.run_metadata(&row.workspace.id),
                })
            })
            .collect();
        let report = serde_json::json!({
            "agents_detected": agents.iter().map(|(name, version)| serde_json::json!({
                "name": name, "found": version.is_some(), "version": version,
            })).collect::<Vec<_>>(),
            "active_leases": coord.active_leases,
            "pending_messages": coord.pending_messages,
            "open_conflicts": open_conflicts,
            "workspaces": workspaces_json,
            "hints": hints,
        });
        println!("{}", serde_json::to_string_pretty(&report).unwrap_or_else(|e| format!("error serializing result: {e}")));
        return Ok(());
    }

    println!("agents detected:");
    for (name, version) in &agents {
        match version {
            Some(v) => println!("  {name}: {v}"),
            None => println!("  {name}: not found"),
        }
    }

    println!();
    println!(
        "coordination: {} active lease(s), {} pending message(s) across {} agent(s)",
        coord.active_leases.len(),
        coord.pending_messages.iter().map(|p| p.pending).sum::<i64>(),
        coord.pending_messages.iter().filter(|p| p.pending > 0).count()
    );
    println!("open conflicts: {}", open_conflicts.len());

    println!();
    if rows.is_empty() {
        println!("no active workspaces");
    } else {
        println!("workspaces ({} active):", rows.len());
        for row in &rows {
            let dirty_label = match row.dirty {
                Some(true) => "dirty",
                Some(false) => "clean",
                None => "unknown",
            };
            let suffix = if row.no_files_touched { ", no files touched" } else { "" };
            let agent_label = match row.agent_alive {
                Some(true) => "running",
                Some(false) => "not running",
                None => "no agent recorded",
            };
            print!("  {}  [{dirty_label}{suffix}]  {agent_label}", row.workspace.id);
            if row.pending_messages > 0 {
                print!("  {} unread", row.pending_messages);
            }
            if !row.held_claims.is_empty() {
                print!("  claims: {}", row.held_claims.join(", "));
            }
            println!();
        }
    }

    if !hints.is_empty() {
        println!();
        println!("what next:");
        for hint in &hints {
            println!("  {hint}");
        }
    }

    Ok(())
}

/// Parses one `--task` value into `(agent, task text, agent display name)`
/// -- see docs/design/cli.md for the prefix-vs-`--agent`-default
/// precedence rules.
/// Issue #234: `--name` drives the workspace id directly (slugified, no
/// random suffix), so it needs at least one character that survives
/// slugifying -- otherwise the caller would get a confusing empty/opaque
/// id despite explicitly asking for a readable one.
fn validate_workspace_name(name: &str) -> Result<()> {
    if !name.chars().any(|c| c.is_ascii_alphanumeric()) {
        bail!("--name '{name}' must contain at least one ASCII alphanumeric character");
    }
    Ok(())
}

fn first_duplicate(items: &[String]) -> Option<&str> {
    let mut seen = std::collections::HashSet::new();
    items.iter().find(|item| !seen.insert(item.as_str())).map(String::as_str)
}

fn parse_task_spec(raw: &str, default: Option<(AgentKind, &str)>) -> Result<(AgentKind, String, String)> {
    if let Some((agent_name, task)) = raw.split_once(':') {
        if let Some(kind) = AgentKind::parse(agent_name) {
            if task.trim().is_empty() {
                bail!("--task '{raw}' has empty task text after the ':'");
            }
            return Ok((kind, task.to_string(), agent_name.to_string()));
        }
        if default.is_none() {
            bail!(
                "unknown agent '{agent_name}' in --task '{raw}' (expected claude, copilot, codex, gemini, or agy) -- \
                 try: pact doctor"
            );
        }
    }

    let Some((kind, name)) = default else {
        bail!(
            "--task '{raw}' must be in the form <agent>:<task text>, e.g. claude:\"fix the bug\" \
             (or pass --agent to set a default agent for tasks without a prefix) -- \
             try: pact doctor to see what's installed, or pact init to set a default in pact.toml"
        );
    };
    if raw.trim().is_empty() {
        bail!("--task '{raw}' is empty");
    }
    Ok((kind, raw.to_string(), name.to_string()))
}

/// Like [`parse_task_spec`], but the task text comes from a file and the
/// workspace name is the file's stem -- issue #307. `raw` is `<path>` or
/// `<agent>:<path>`; the agent prefix is split exactly like
/// `parse_task_spec` (an unknown prefix falls through to the default,
/// which also keeps a bare Windows path like `C:\briefs\x.md` working
/// since `C` is not an agent). Returns `(kind, task_text, agent_name,
/// workspace_name)`.
fn parse_task_file_spec(raw: &str, default: Option<(AgentKind, &str)>) -> Result<(AgentKind, String, String, String)> {
    let (kind, agent_name, path) = match raw.split_once(':') {
        Some((prefix, rest)) if AgentKind::parse(prefix).is_some() => {
            (AgentKind::parse(prefix).unwrap(), prefix.to_string(), rest)
        }
        _ => {
            let Some((kind, name)) = default else {
                bail!(
                    "--task-file '{raw}' has no agent: use <agent>:<path>, e.g. claude:briefs/unit.md, \
                     or pass --agent to set a default"
                );
            };
            (kind, name.to_string(), raw)
        }
    };
    let path = path.trim();
    if path.is_empty() {
        bail!("--task-file '{raw}' has an empty path");
    }
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading --task-file '{path}'"))?;
    if text.trim().is_empty() {
        bail!("--task-file '{path}' is empty");
    }
    let stem = std::path::Path::new(path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    validate_workspace_name(&stem).map_err(|_| {
        anyhow::anyhow!("--task-file '{path}' has no usable workspace name in its file stem ('{stem}') -- rename the file so its stem contains a letter or digit")
    })?;
    Ok((kind, text, agent_name, stem))
}

/// Counts distinct tasks involved in *any* predicted overlap, not the sum
/// of each overlapping token's group size -- issue #59: two tasks sharing
/// 3 overlapping file mentions previously printed "6 of your tasks" (3
/// tokens x 2 tasks each), not the actual 2.
fn distinct_overlapping_task_count(overlaps: &[PredictedOverlap]) -> usize {
    overlaps
        .iter()
        .flat_map(|o| o.task_indices.iter().copied())
        .collect::<std::collections::HashSet<usize>>()
        .len()
}

struct DoctorCheck {
    label: &'static str,
    program: &'static str,
    args: &'static [&'static str],
}

const AGENT_CHECKS: &[DoctorCheck] = &[
    DoctorCheck { label: "claude", program: "claude", args: &["--version"] },
    DoctorCheck { label: "copilot", program: "copilot", args: &["--version"] },
    DoctorCheck { label: "codex", program: "codex", args: &["--version"] },
    DoctorCheck { label: "gemini", program: "gemini", args: &["--version"] },
    DoctorCheck { label: "agy", program: "agy", args: &["--version"] },
];

// `go`'s version flag is a subcommand (`go version`), not `--version` --
// verified by hand, `go --version` fails with "flag provided but not
// defined: -version".
const PACKAGE_MANAGER_CHECKS: &[DoctorCheck] = &[
    DoctorCheck { label: "npm", program: "npm", args: &["--version"] },
    DoctorCheck { label: "pnpm", program: "pnpm", args: &["--version"] },
    DoctorCheck { label: "yarn", program: "yarn", args: &["--version"] },
    DoctorCheck { label: "bun", program: "bun", args: &["--version"] },
    DoctorCheck { label: "uv", program: "uv", args: &["--version"] },
    DoctorCheck { label: "poetry", program: "poetry", args: &["--version"] },
    DoctorCheck { label: "pipenv", program: "pipenv", args: &["--version"] },
    DoctorCheck { label: "pip", program: "pip", args: &["--version"] },
    DoctorCheck { label: "cargo", program: "cargo", args: &["--version"] },
    DoctorCheck { label: "go", program: "go", args: &["version"] },
    DoctorCheck { label: "mvn", program: "mvn", args: &["--version"] },
    DoctorCheck { label: "gradle", program: "gradle", args: &["--version"] },
];

/// Runs `check` and returns its first output line trimmed, or `None` if
/// the program isn't on `PATH`/failed to report a version -- see docs/design/cli.md
/// ("`pact doctor` (issue #18)").
fn doctor_check_version(check: &DoctorCheck) -> Option<String> {
    let output = pact_deps::run_probe(check.program, check.args).ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = stdout.lines().next().unwrap_or("").trim();
    if !line.is_empty() {
        return Some(line.to_string());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let line = stderr.lines().next().unwrap_or("").trim();
    if line.is_empty() {
        None
    } else {
        Some(line.to_string())
    }
}

fn print_doctor_group(title: &str, checks: &[DoctorCheck]) {
    println!("{title}:");
    for check in checks {
        match doctor_check_version(check) {
            Some(version) => println!("  {}: found, {version}", check.label),
            None => println!("  {}: not found", check.label),
        }
    }
}

/// `git worktree` (which every workspace depends on) needs git >= 2.5 --
/// parses the leading `X.Y` out of `git version X.Y.Z...` and treats
/// anything unparseable as "can't confirm", not a hard failure, since a
/// git that responds to `--version` at all is almost certainly new enough
/// in practice.
fn git_version_supports_worktree(version_line: &str) -> Option<bool> {
    let version = version_line.strip_prefix("git version ")?;
    let mut parts = version.split('.');
    let major: u32 = parts.next()?.parse().ok()?;
    let minor: u32 = parts.next()?.parse().ok()?;
    Some((major, minor) >= (2, 5))
}

fn doctor_group_json(checks: &[DoctorCheck]) -> serde_json::Value {
    serde_json::Value::Array(
        checks
            .iter()
            .map(|check| {
                let version = doctor_check_version(check);
                serde_json::json!({
                    "name": check.label,
                    "found": version.is_some(),
                    "version": version,
                })
            })
            .collect(),
    )
}

/// Copilot CLI's user settings: `$COPILOT_HOME/settings.json`, else
/// `~/.copilot/settings.json`.
fn copilot_settings_path() -> Option<PathBuf> {
    let home = match std::env::var_os("COPILOT_HOME").filter(|v| !v.is_empty()) {
        Some(home) => PathBuf::from(home),
        None => dirs::home_dir()?.join(".copilot"),
    };
    Some(home.join("settings.json"))
}

/// `skillDirectories` entries in a Copilot settings file that no longer
/// exist on disk (issue #304): left behind by pre-#294 test runs, which
/// registered temporary repositories.
fn dead_skill_dirs(settings: &serde_json::Value) -> Vec<String> {
    settings
        .get("skillDirectories")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str())
        .filter(|path| !Path::new(path).exists())
        .map(str::to_string)
        .collect()
}

/// The doctor's skill-directory check: lists dead entries, and with `fix`
/// removes them from the file.
fn check_skill_dirs(fix: bool) -> Vec<String> {
    let Some(path) = copilot_settings_path() else { return Vec::new() };
    let Ok(text) = std::fs::read_to_string(&path) else { return Vec::new() };
    let Ok(mut settings) = serde_json::from_str::<serde_json::Value>(&text) else { return Vec::new() };
    let dead = dead_skill_dirs(&settings);
    if fix && !dead.is_empty() {
        if let Some(list) = settings.get_mut("skillDirectories").and_then(|v| v.as_array_mut()) {
            list.retain(|v| !v.as_str().is_some_and(|p| dead.iter().any(|d| d == p)));
        }
        match serde_json::to_string_pretty(&settings) {
            Ok(text) => {
                if let Err(err) = std::fs::write(&path, text + "\n") {
                    eprintln!("could not rewrite {}: {err}", path.display());
                }
            }
            Err(err) => eprintln!("could not serialize {}: {err}", path.display()),
        }
    }
    dead
}

fn run_doctor(json: bool, fix_skill_dirs: bool) -> Result<()> {
    let git_check = DoctorCheck { label: "git", program: "git", args: &["--version"] };
    let git_version = doctor_check_version(&git_check);
    // An unparseable-but-present version string is treated as "can't
    // confirm, assume fine" (defaults to true), same as a missing version
    // is treated as "definitely not fine" (defaults to false) -- matches
    // the human-readable branch below exactly, just computed once up
    // front so both output formats agree.
    let worktree_ok = match &git_version {
        Some(version) => git_version_supports_worktree(version).unwrap_or(true),
        None => false,
    };
    let git_ok = git_version.is_some() && worktree_ok;
    let dead_skills = check_skill_dirs(fix_skill_dirs);

    if json {
        let report = serde_json::json!({
            "git": {
                "found": git_version.is_some(),
                "version": git_version,
                "worktree_supported": worktree_ok,
            },
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "agent_clis": doctor_group_json(AGENT_CHECKS),
            "package_managers": doctor_group_json(PACKAGE_MANAGER_CHECKS),
            "copilot_dead_skill_directories": dead_skills,
        });
        println!("{}", serde_json::to_string_pretty(&report).unwrap_or_else(|e| format!("error serializing result: {e}")));
        if !git_ok {
            std::process::exit(1);
        }
        return Ok(());
    }

    match &git_version {
        Some(version) => {
            println!(
                "git: found, {version}{}",
                if worktree_ok { " (worktree supported)" } else { " (too old for `git worktree` -- need >= 2.5)" }
            );
        }
        None => {
            println!("git: not found -- required, pact can't create any workspace without it");
        }
    }

    println!();
    print_doctor_group("agent CLIs", AGENT_CHECKS);
    println!();
    print_doctor_group("package managers", PACKAGE_MANAGER_CHECKS);
    if !dead_skills.is_empty() {
        let settings = copilot_settings_path().map(|p| p.display().to_string()).unwrap_or_default();
        println!();
        if fix_skill_dirs {
            println!("copilot skills: removed {} skillDirectories entr{} that no longer exist from {settings}:", dead_skills.len(), if dead_skills.len() == 1 { "y" } else { "ies" });
        } else {
            println!("copilot skills: {settings} lists skillDirectories that no longer exist (remove them, or run `pact doctor --fix-skill-dirs`):");
        }
        for dir in &dead_skills {
            println!("  {dir}");
        }
    }

    if !git_ok {
        std::process::exit(1);
    }
    Ok(())
}

/// Reuses `pact doctor`'s own agent-CLI detection (`AGENT_CHECKS` +
/// `doctor_check_version`) so `pact init`'s and `resolve_default_agent`'s
/// guesses are never out of sync with what `pact doctor` reports.
fn detect_installed_agents() -> Vec<&'static str> {
    AGENT_CHECKS
        .iter()
        .filter(|check| doctor_check_version(check).is_some())
        .map(|check| check.label)
        .collect()
}

/// Resolution order for `--agent` when it's omitted: `pact.toml`'s
/// `defaults.agent`, then auto-detection if exactly one supported agent
/// CLI is installed, printed so it's never a silent guess. Returns `None`
/// only when neither resolved anything -- callers decide their own final
/// fallback (`spawn` falls back to the pre-existing hardcoded `"claude"`;
/// `spawn-many` leaves it as a real per-task error, unchanged from before
/// this existed). Zero or multiple installed CLIs both fall through to
/// `None` rather than guessing between them -- see docs/design/cli.md ("
/// `--agent` auto-default", issue #121) for why guessing there would be
/// worse than asking.
/// For the "explicit safety override" warning: shows what a `--safety`
/// profile name (`strict`/`workspace-write`/`unrestricted`) actually
/// resolves to for this specific agent, since that's not obvious from the
/// profile name alone -- a raw, non-profile value (e.g. `acceptEdits`)
/// passes through unchanged, exactly as it always has.
fn describe_resolved_safety(kind: AgentKind, raw: &str) -> String {
    match pact_agents::resolve_safety_profile(kind, Some(raw)) {
        Some(resolved) if resolved != raw => format!("{raw} -> {resolved}"),
        Some(_) => raw.to_string(),
        None => format!("{raw} -> pact's own existing default for this adapter"),
    }
}

fn warn_unattended(kind: AgentKind, agent_name: &str, safety: Option<&str>) {
    match safety {
        Some(s) => eprintln!(
            "warning: running '{agent_name}' with an explicit safety override ({}) -- \
             verify this doesn't hang the session on a permission prompt in headless mode.",
            describe_resolved_safety(kind, s)
        ),
        None => eprintln!(
            "warning: running '{agent_name}' unattended with no human in the loop, using: {}. \
             Pass --safety explicitly to use a different setting.",
            pact_agents::adapter(kind).default_safety_description()
        ),
    }
}

fn resolve_default_agent(explicit: Option<String>, config: &PactConfig) -> Option<String> {
    if explicit.is_some() {
        return explicit;
    }
    if let Some(agent) = config.default_agent() {
        return Some(agent.to_string());
    }
    match detect_installed_agents().as_slice() {
        [only] => {
            eprintln!(
                "no --agent given and no pact.toml default set -- using detected agent CLI: {only} \
                 (only one installed; pass --agent or set pact.toml's defaults.agent to change)"
            );
            Some(only.to_string())
        }
        _ => None,
    }
}

fn run_init(repo_root: &Path, force: bool, register_skill: bool) -> Result<()> {
    let config_path = repo_root.join(PactConfig::FILE_NAME);
    if config_path.exists() && !force {
        bail!(
            "{} already exists -- pass --force to overwrite it",
            config_path.display()
        );
    }

    let installed = detect_installed_agents();

    if register_skill {
        register_skill_with_detected_agents(repo_root, &installed);
    }
    let agent_line = match installed.as_slice() {
        [only] => format!("agent = \"{only}\"       # detected: only agent CLI found installed"),
        [] => "# agent = \"claude\"    # no agent CLI detected installed -- run `pact doctor`".to_string(),
        many => format!(
            "# agent = \"claude\"    # multiple agent CLIs detected ({}) -- uncomment and pick one",
            many.join(", ")
        ),
    };

    let contents = format!(
        "# pact.toml -- generated by `pact init`.\n\
         #\n\
         # Sets defaults for --agent/--safety/--deps. A pact.toml value is only\n\
         # used when the equivalent CLI flag is omitted -- passing the flag\n\
         # always wins. Applies to `spawn`/`spawn-many`'s --agent/--safety/--deps\n\
         # and merge-all/resolve's --arbiter-agent/--arbiter-safety.\n\
         \n\
         [defaults]\n\
         {agent_line}\n\
         # safety = \"acceptEdits\"  # uncomment to stop the unattended-run warning on every spawn\n\
         # deps = \"auto\"  # auto (link node_modules to the repo root's when present), link, install, none\n\
         # max_concurrent = 2  # spawn-many: agents running at once (workspace prep is not counted)\n\
         # min_free_mem_mb = 1500  # spawn-many: wait for this much free memory before each launch; 0 disables\n\
         # stagger_ms = 2000  # spawn-many: minimum gap between two launches\n\
         # per_lane_reserve_mb = 1200  # run/spawn-many: memory each running agent is reserved to grow into; default 400 (acp), 450 (process, run) or 1200 (process, spawn-many); 0 disables\n\
         # check_slots = 2  # run/spawn-many: run_check commands (lane tests, type-checks, lints) running at once on this machine\n\
         # runtime = \"auto\"  # auto (acp when every agent in the batch supports it, else process), process, or acp\n\
         # prepare = [\"npx next typegen\"]  # shell commands run in every new workspace after dependency prep, for generated gitignored files\n\
         # model = \"sonnet\"  # --model for every agent when neither --model nor --tier is given\n\
         # verify_timeout = \"20m\"  # run: longest one verification command may take before its process tree is killed\n\
         \n\
         # Named model tiers for --tier: agent name to model id.\n\
         # [tiers.chore]\n\
         # claude = \"haiku\"\n"
    );

    std::fs::write(&config_path, contents)
        .with_context(|| format!("failed to write {}", config_path.display()))?;

    println!("wrote {}", config_path.display());
    match installed.as_slice() {
        [only] => println!("detected agent CLI: {only} (set as default)"),
        [] => println!("no agent CLI detected installed -- run `pact doctor` for details"),
        many => println!("detected multiple agent CLIs ({}) -- edit pact.toml to pick a default", many.join(", ")),
    }
    println!("next: pact spawn \"<task>\"");
    Ok(())
}

/// `pact init --register-skill` (issue #219, follow-up to #203): registers
/// this repo's `SKILL.md` with every detected agent CLI that has a
/// confirmed registration mechanism. Per-adapter, not generic -- each CLI
/// owns its own skills directory/manifest, so this shells out to the
/// CLI's own registration command rather than writing into a guessed
/// path and risking format drift from whatever internal bookkeeping that
/// CLI keeps alongside the raw files.
fn register_skill_with_detected_agents(repo_root: &Path, installed: &[&'static str]) {
    for &agent in installed {
        match agent {
            "copilot" => register_skill_with_copilot(repo_root),
            // Claude Code, Codex, Gemini: no confirmed, real
            // skill-registration mechanism as of this pass -- rather
            // than guess at an undocumented path, this is a deliberate
            // no-op per adapter, not a silent gap.
            other => tracing::debug!("pact init --register-skill: no confirmed skill-registration mechanism for {other}, skipping"),
        }
    }
}

fn register_skill_with_copilot(repo_root: &Path) {
    // Issue #304: a path under the temp directory is gone soon, and a
    // registered dead path stays in Copilot's settings.json for good.
    if let (Ok(repo), Ok(temp)) = (repo_root.canonicalize(), std::env::temp_dir().canonicalize()) {
        if repo.starts_with(&temp) {
            eprintln!(
                "not registering SKILL.md with copilot: {} is under the temp directory, so the registration would outlive it",
                repo_root.display()
            );
            return;
        }
    }
    // `copilot` ships as a `.cmd` shim on Windows -- `std::process::
    // Command` doesn't consult PATHEXT the way a real shell does, so a
    // direct spawn fails with "program not found" even though `copilot`
    // works fine typed interactively (confirmed by hand; same class of
    // bug docs/design/cli.md documents for `cmdutil::run`). `run_shimmed` routes
    // through `cmd /C` on Windows for exactly this reason.
    let cwd = std::env::current_dir().unwrap_or_else(|_| repo_root.to_path_buf());
    match pact_deps::run_shimmed("copilot", &["skill", "add", &repo_root.to_string_lossy()], &cwd) {
        Ok(output) if output.status.success() => {
            println!("registered SKILL.md with copilot (copilot skill add)");
        }
        Ok(output) => {
            tracing::warn!(
                "`copilot skill add` exited with {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Err(err) => {
            tracing::warn!("failed to run `copilot skill add`: {err:#}");
        }
    }
}

/// `program args...` as the current platform's shell would need it typed
/// (issue #303): an argument holding whitespace or a shell metacharacter
/// is quoted, so the preview is the argv actually passed and can be
/// pasted to reproduce the launch.
fn shell_command(program: &str, args: &[String]) -> String {
    std::iter::once(program).chain(args.iter().map(String::as_str)).map(|arg| shell_quote(arg, cfg!(windows))).collect::<Vec<_>>().join(" ")
}

fn shell_quote(arg: &str, windows: bool) -> String {
    if windows {
        let special = |c: char| c.is_whitespace() || "\"&|<>^()%!".contains(c);
        if !arg.is_empty() && !arg.chars().any(special) {
            return arg.to_string();
        }
        format!("\"{}\"", arg.replace('"', "\\\""))
    } else {
        let special = |c: char| c.is_whitespace() || "'\"\\$`;&|<>()*?[]#~{}!".contains(c);
        if !arg.is_empty() && !arg.chars().any(special) {
            return arg.to_string();
        }
        format!("'{}'", arg.replace('\'', "'\\''"))
    }
}

fn print_spawn_preview(preview: &pact_core::SpawnPreview, deps: pact_core::DepsMode) {
    println!("would create workspace {} ({})", preview.workspace_id, preview.branch);
    println!("  path: {}", preview.path.display());
    if preview.package_managers.is_empty() {
        println!("  package managers: none detected");
    } else {
        let names: Vec<&str> = preview.package_managers.iter().map(|pm| package_manager_label(*pm)).collect();
        println!("  package managers: {}", names.join(", "));
    }
    let effective = preview.effective_deps_mode(deps);
    if effective == deps {
        println!("  deps: {deps}");
    } else {
        println!("  deps: {deps} (resolves to {effective})");
    }
    for (key, value) in &preview.env {
        println!("  env: {key}={value}");
    }
    println!("  command: {}", shell_command(&preview.program, &preview.args));
}

/// `--deps`/`--no-deps`/`pact.toml`'s `defaults.deps` folded into one
/// mode: an explicit flag wins, `--no-deps` is `none`, the config file
/// fills in the default, and `auto` is the last resort (issue #283).
fn resolve_deps_mode(
    flag: Option<String>,
    no_deps: bool,
    config: &PactConfig,
) -> Result<pact_core::DepsMode> {
    if no_deps {
        return Ok(pact_core::DepsMode::None);
    }
    let source = flag.as_deref().or_else(|| config.default_deps());
    match source {
        Some(value) => value
            .parse::<pact_core::DepsMode>()
            .map_err(|err| anyhow::anyhow!("--deps: {err}")),
        None => Ok(pact_core::DepsMode::Auto),
    }
}

/// `--prepare` (repeatable), else `pact.toml`'s `defaults.prepare`, else
/// nothing (issue #301). The flag replaces the config list rather than
/// adding to it, so a one-off run can opt out of a repo default by
/// passing a different command.
fn resolve_prepare(flag: Vec<String>, config: &PactConfig) -> Vec<String> {
    if flag.is_empty() {
        config.default_prepare().to_vec()
    } else {
        flag
    }
}

/// The dry-run line for prepare commands.
fn print_prepare_preview(prepare: &[String]) {
    if prepare.is_empty() {
        println!("prepare: none (set `defaults.prepare` in pact.toml or pass --prepare for generated gitignored files, e.g. \"npx next typegen\")");
    } else {
        println!("prepare: {}", prepare.iter().map(|c| format!("`{c}`")).collect::<Vec<_>>().join(" then "));
    }
}

/// `--runtime`, then `pact.toml`'s `defaults.runtime`, then `auto`
/// (issues #331, #337). An unknown value is reported against the flag.
fn resolve_runtime(flag: Option<String>, config: &PactConfig) -> Result<pact_core::LaneRuntime> {
    match flag.as_deref().or_else(|| config.default_runtime()) {
        Some(value) => pact_core::LaneRuntime::parse(value)
            .ok_or_else(|| anyhow::anyhow!("--runtime: unknown value '{value}' (expected auto, process or acp)")),
        None => Ok(pact_core::LaneRuntime::Auto),
    }
}

/// `--check-slots`, then `defaults.check_slots`, then `PACT_CHECK_SLOTS`,
/// then 2 (issue #461).
fn resolve_check_slots(flag: Option<usize>, config: &PactConfig) -> Result<usize> {
    match flag.or_else(|| config.default_check_slots()).unwrap_or(pact_coord::DEFAULT_CHECK_SLOTS) {
        0 => bail!("--check-slots must be at least 1"),
        slots => Ok(slots),
    }
}

/// The dry-run line for the lane runtime: what was asked for, what the
/// batch resolved to (`auto -> acp`), and under `acp` how many shared
/// processes the batch would start and for which agents, so the one-
/// process-per-lane assumption behind `--max-concurrent` and the memory
/// flags is visibly not in force.
fn print_runtime_preview(
    requested: pact_core::LaneRuntime,
    effective: pact_core::LaneRuntime,
    agents: &[AgentKind],
    lanes: usize,
) {
    let label = if requested == effective { effective.to_string() } else { format!("{requested} -> {effective}") };
    match effective {
        pact_core::LaneRuntime::Acp => {
            let mut kinds: Vec<&str> = agents.iter().map(|k| agent_label(*k)).collect();
            kinds.sort_unstable();
            kinds.dedup();
            println!(
                "runtime: {label} ({} shared agent process{} for {lanes} lane{}: {}; coordination served over HTTP from this process)",
                kinds.len(),
                if kinds.len() == 1 { "" } else { "es" },
                if lanes == 1 { "" } else { "s" },
                kinds.join(", ")
            );
        }
        _ => println!("runtime: {label} (one agent CLI process per lane)"),
    }
}

/// `512 B`, `3.4 KB`, `76.0 MB`, `1.2 GB`.
fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// `pact run`'s end-of-run listing (issue #305): the verification verdicts
/// and the diff stat first (issue #463), then the plan as decided, each
/// unit's outcome and the commit, then what to do next.
fn print_run_report(report: &pact_core::run::RunReport, orchestrator: &Orchestrator) {
    if !report.dry_run {
        print_run_verdicts(report);
        if report.batch.is_some() {
            for line in report::diff_stat_lines(&report.diff_stat, 20) {
                println!("{line}");
            }
        }
    }
    println!(
        "plan: {} unit{} ({} planner attempt{}{}), saved to {}",
        report.plan.units.len(),
        if report.plan.units.len() == 1 { "" } else { "s" },
        report.planner_attempts,
        if report.planner_attempts == 1 { "" } else { "s" },
        if report.planner_log.is_some() { format!(", {:.0}s", report.planning.as_secs_f64()) } else { String::new() },
        report.plan_path.display()
    );
    if let Some(log) = &report.planner_log {
        println!("  planner log: {}", log.display());
    }
    let waves = pact_core::run::plan_waves(&report.plan);
    let multi_wave = waves.iter().any(|&wave| wave > 1);
    for ((unit, brief), wave) in report.plan.units.iter().zip(&report.brief_paths).zip(&waves) {
        let wave = match (multi_wave, unit.depends_on.is_empty()) {
            (false, _) => String::new(),
            (true, true) => format!(" (wave {wave})"),
            (true, false) => format!(" (wave {wave}, after {})", unit.depends_on.join(", ")),
        };
        println!("  {}{wave}: {} file{} -- brief {}", unit.name, unit.files.len(), if unit.files.len() == 1 { "" } else { "s" }, brief.display());
        for file in &unit.files {
            println!("      {file}");
        }
    }
    if let Some(warning) = &report.balance_warning {
        println!("  balance: {warning}");
    }
    if !report.dirty_paths.is_empty() {
        println!(
            "warning: --allow-dirty: the lanes start from HEAD, without {} uncommitted change(s) in your checkout: {}",
            report.dirty_paths.len(),
            report.dirty_paths.join(", ")
        );
    }
    if report.dry_run {
        println!("dry run: nothing spawned. Edit the plan and run it with `pact run --plan {}`", report.plan_path.display());
        return;
    }
    for outcome in &report.outcomes {
        match &outcome.result {
            Ok((workspace, run)) => {
                let duration = orchestrator
                    .run_metadata(&workspace.id)
                    .map(|m| format!(" in {}s", m.ended_at.saturating_sub(m.started_at)))
                    .unwrap_or_default();
                println!("unit {}: {}{duration}: {}", workspace.id, if run.success { "done" } else { "failed" }, report::cap_prose(&run.summary, &workspace.id));
            }
            Err(err) => {
                let unit = report.plan.units.get(outcome.index).map(|unit| unit.name.trim().to_string()).unwrap_or_else(|| format!("#{}", outcome.index));
                println!("unit {unit}: FAILED, never ran: {err:#}");
            }
        }
    }
    for skipped in &report.skipped {
        println!("unit {}: skipped: {}", skipped.unit, skipped.reason);
    }
    for violation in &report.ownership {
        println!("ownership: {violation}");
    }
    for repair in &report.repairs {
        let lane = match &repair.unit {
            Some(unit) => format!("repair attempt {} ({unit})", repair.attempt),
            None => format!("repair attempt {} (files no unit owns)", repair.attempt),
        };
        match &repair.outcome.result {
            Ok((workspace, run)) => {
                let duration = orchestrator
                    .run_metadata(&workspace.id)
                    .map(|metadata| format!(" in {}s", metadata.ended_at.saturating_sub(metadata.started_at)))
                    .unwrap_or_default();
                println!(
                    "{lane}: {}{duration}: {} ({})",
                    if run.success { "done" } else { "failed" },
                    report::cap_prose(&run.summary, &workspace.id),
                    if repair.committed { "committed" } else { "nothing committed" }
                );
            }
            Err(err) => println!("{lane}: FAILED before or during launch: {err:#}"),
        }
    }
    if let Some(batch) = &report.batch {
        println!(
            "result: branch {} in {} ({})",
            batch.branch,
            batch.path.display(),
            match report.committed {
                Some(true) => "committed",
                Some(false) => "nothing to commit",
                None => "not committed",
            }
        );
    }
    if report.succeeded() {
        if let Some(batch) = &report.batch {
            println!("run: OK. Review with `pact diff {0}`, then land it on your branch with `pact land {0}` (add --pr for a pull request)", batch.id);
        }
    } else if !report.ownership.is_empty() {
        println!(
            "run: FAILED. {} file(s) were written by a lane that does not own them (listed above). Nothing was reverted; review the result with `pact diff <id>` before landing it",
            report.ownership.len()
        );
    } else if report.worst_verdict() == Some(pact_core::run::Verdict::Inconclusive) {
        println!(
            "run: INCONCLUSIVE. The lanes finished but a verification command fails on the base commit too, so it cannot judge them; \
             judge the result yourself (`pact diff <id>`), or fix the command (a repo-declared prepare step for generated files, issue #301) and re-run with --plan"
        );
    } else {
        println!("run: FAILED. Workspaces are kept for inspection: `pact list`, `pact diff <id>`, `pact teardown` when done");
    }
}

/// Each verification command's verdict, with the files a failing one names.
fn print_run_verdicts(report: &pact_core::run::RunReport) {
    if report.verify.is_empty() {
        println!("verify: no command (pass --verify or set `verify` in the plan)");
    }
    for v in &report.verify {
        let timed_out = if v.timed_out { "TIMED OUT (killed): " } else { "" };
        println!(
            "verify `{}`: {timed_out}{} (exit {}, {:.1}s)",
            v.command,
            v.verdict(),
            v.exit_code.map(|c| c.to_string()).unwrap_or_else(|| "?".into()),
            v.duration.as_secs_f32()
        );
        if !v.success {
            if v.failing_files.is_empty() {
                for line in v.output_tail.lines() {
                    println!("    {line}");
                }
            } else {
                const SHOWN: usize = 30;
                println!("    failing files ({}):", v.failing_files.len());
                for file in v.failing_files.iter().take(SHOWN) {
                    println!("      {}", file.path);
                }
                if v.failing_files.len() > SHOWN {
                    println!("      ... and {} more", v.failing_files.len() - SHOWN);
                }
            }
            println!("    full output: {}", v.log.display());
        }
    }
}

/// One-line dependency-prep summary for the spawn-many end-of-run
/// listing (issue #241) -- e.g. "npm: ready", or "npm: had issues (see
/// pact inspect)" for a manager that failed. Multiple managers (a repo
/// with both npm and cargo, say) join with "; ".
fn dependency_summary_line(reports: &[pact_deps::ManagerPrepReport]) -> String {
    if reports.is_empty() {
        return "none detected".to_string();
    }
    reports
        .iter()
        .map(|r| {
            let detail = if r.success { "ready" } else { "had issues (see pact inspect)" };
            format!("{}: {detail}", r.manager)
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// Static per-adapter rate card for `spawn-many --dry-run --estimate-cost`
/// (issue #222) -- (cheapest model, priciest model) input/output cost per
/// million tokens in USD, verified against each provider's own published
/// pricing page as of `RATES_LAST_UPDATED_LABEL`, not guessed. A range, not
/// one number: pact has no reliable way to know which specific model/tier a
/// user's account actually resolves to.
struct AdapterRate {
    input_per_mtok_usd: (f64, f64),
    output_per_mtok_usd: (f64, f64),
    /// Quota-bounded flat-rate plans (Copilot Pro/Business) aren't
    /// token-metered at all -- estimate quota impact instead of a dollar
    /// range.
    flat_rate: bool,
    note: &'static str,
}

const RATES_LAST_UPDATED_LABEL: &str = "2026-08-03";
const RATES_LAST_UPDATED_UNIX: u64 = 1_785_715_200;
const RATES_STALE_AFTER_SECS: u64 = 90 * 24 * 60 * 60;

fn adapter_rate(kind: AgentKind) -> AdapterRate {
    match kind {
        AgentKind::Claude => AdapterRate {
            input_per_mtok_usd: (1.0, 5.0),
            output_per_mtok_usd: (5.0, 25.0),
            flat_rate: false,
            note: "Haiku 4.5 (low) to Opus 5 (high), per Anthropic's published API pricing",
        },
        AgentKind::Codex => AdapterRate {
            input_per_mtok_usd: (0.05, 5.0),
            output_per_mtok_usd: (0.40, 30.0),
            flat_rate: false,
            note: "gpt-5-nano (low) to the flagship GPT-5-class model (high), per OpenAI's published API pricing",
        },
        AgentKind::Gemini => AdapterRate {
            input_per_mtok_usd: (0.30, 1.25),
            output_per_mtok_usd: (2.50, 10.0),
            flat_rate: false,
            note: "Flash-Lite (low) to Pro (high), per Google's published Gemini API pricing",
        },
        AgentKind::Copilot => AdapterRate {
            input_per_mtok_usd: (0.0, 0.0),
            output_per_mtok_usd: (0.0, 0.0),
            flat_rate: true,
            note: "Copilot Pro/Business is a flat monthly rate -- cost is bounded by request quota, not tokens",
        },
        AgentKind::Antigravity => AdapterRate {
            input_per_mtok_usd: (0.0, 0.0),
            output_per_mtok_usd: (0.0, 0.0),
            flat_rate: true,
            note: "Antigravity's own account banner reads \"Starter Quota\" -- treated as quota-bounded like \
                   Copilot, not confirmed against a published per-token price the way Claude/Codex/Gemini are",
        },
    }
}

/// `text.chars().count() / 4` -- within ~15% of cl100k for English prose
/// and code, verified against public tiktoken benchmarks. No tokenizer
/// dependency: the estimate is already presented as a wide range, so a
/// precise count wouldn't buy back any real confidence, and `tiktoken-rs`
/// would add ~200ms to every build for a number nobody can act on more
/// precisely than the range already allows.
fn estimate_input_tokens(text: &str) -> usize {
    text.chars().count() / 4
}

/// `spawn-many --dry-run --estimate-cost` (issue #222) -- an honest,
/// input-token-only estimate per adapter, grouped so a mixed-adapter batch
/// (`claude:`/`copilot:` task prefixes) gets one range per adapter instead
/// of one misleading combined number.
fn print_cost_estimate(batch: &[pact_core::SpawnManyTask]) {
    println!();
    println!("cost estimate");

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(RATES_LAST_UPDATED_UNIX);
    let age_secs = now.saturating_sub(RATES_LAST_UPDATED_UNIX);
    if age_secs > RATES_STALE_AFTER_SECS {
        println!("  WARN: rate card is {} day(s) old -- check each adapter's current pricing page", age_secs / 86_400);
    }

    let mut by_agent: std::collections::BTreeMap<&'static str, (usize, usize)> = std::collections::BTreeMap::new();
    for task in batch {
        let entry = by_agent.entry(agent_label(task.agent)).or_insert((0, 0));
        entry.0 += 1;
        entry.1 += estimate_input_tokens(&task.task);
    }

    for (label, (task_count, input_tokens)) in by_agent {
        let kind = AgentKind::parse(label).expect("agent_label output always round-trips through AgentKind::parse");
        let rate = adapter_rate(kind);
        println!();
        println!("  adapter:       {label}  ({})", rate.note);
        println!("  tasks:         {task_count}");
        println!("  input tokens:  ~{input_tokens} (task text only; excludes files the agent will read)");
        if rate.flat_rate {
            println!("  quota impact:  {task_count} quota-eligible request(s), no per-token dollar cost");
        } else {
            let mtok = input_tokens as f64 / 1_000_000.0;
            let low = mtok * rate.input_per_mtok_usd.0;
            let high = mtok * rate.input_per_mtok_usd.1;
            println!(
                "  input cost:    ${low:.4} - ${high:.4} (input tokens only, as of {RATES_LAST_UPDATED_LABEL})"
            );
            println!(
                "  output range:  10x-100x input tokens is typical, at ${:.2}-${:.2}/MTok -- highly task-dependent",
                rate.output_per_mtok_usd.0, rate.output_per_mtok_usd.1
            );
        }
    }

    println!();
    println!(
        "  notes: excludes file-read token usage (agent-dependent) and MCP tool-call overhead. \
         An honest floor, not a total -- rerun with a narrower/wider task scope to see the range move."
    );
}

fn package_manager_label(pm: pact_deps::PackageManager) -> &'static str {
    match pm {
        pact_deps::PackageManager::Bun => "bun",
        pact_deps::PackageManager::Pnpm => "pnpm",
        pact_deps::PackageManager::Yarn => "yarn",
        pact_deps::PackageManager::Npm => "npm",
        pact_deps::PackageManager::Uv => "uv",
        pact_deps::PackageManager::Poetry => "poetry",
        pact_deps::PackageManager::Pipenv => "pipenv",
        pact_deps::PackageManager::PipPlain => "pip",
        pact_deps::PackageManager::Cargo => "cargo",
        pact_deps::PackageManager::GoModules => "go modules",
        pact_deps::PackageManager::Maven => "maven",
        pact_deps::PackageManager::Gradle => "gradle",
    }
}

fn agent_label(kind: AgentKind) -> &'static str {
    match kind {
        AgentKind::Claude => "claude",
        AgentKind::Copilot => "copilot",
        AgentKind::Codex => "codex",
        AgentKind::Gemini => "gemini",
        AgentKind::Antigravity => "agy",
    }
}

/// Raw `type` values that are real but uninteresting to a human watching
/// the stream live -- see docs/design/cli.md ("streamed event filtering")
/// for the measurements that justified suppressing each group.
/// Suppressed only from the live terminal view by default; `--verbose`
/// restores them, and the full unfiltered stream is always in the
/// workspace's log file regardless (`run_and_stream` writes every raw line
/// there before any filtering).
const SUPPRESSED_OTHER_EVENT_TYPES: &[&str] = &[
    "session.background_tasks_changed",
    // Copilot CLI's cumulative cost record: a 3-5 KB blob of cache and
    // prompt-segment hashes per checkpoint (issue #300). Its totals are
    // kept in the run record's `usage` instead.
    "session.usage_checkpoint",
    "tool.execution_partial_result",
    // Per-token deltas streamed while a tool call's arguments are being
    // generated -- confirmed the dominant source of remaining noise
    // (issue #58): one real spawn-many log was 75%+ this single type,
    // ~679 of 900 total lines. Same category as the other two: the
    // information is already fully present in the final tool-call event,
    // so the deltas are redundant for a human watching the stream live.
    "assistant.tool_call_delta",
    // Session/skills metadata, not agent output -- confirmed noise
    // (issue #80): reproduces on any spawn, even a trivial one-turn task,
    // as 500-1000 byte raw JSON blobs that say nothing about what the
    // agent is doing.
    "session.skills_loaded",
    // The first four entries above were all found via Copilot CLI
    // shakedowns -- these two are Claude Code's own, confirmed by hand
    // during a real spawn-many run (issue #100). Account rate-limit
    // metadata, not agent output.
    "rate_limit_event",
    // In headless mode there's no real interactive user turn, so every
    // `"type":"user"` event observed is the SDK echoing a tool result back
    // to itself -- duplicates what the `[tool]`/`[assistant]` events
    // already surfaced (issue #100).
    "user",
    // ACP lane runtime (issue #339): everything a session streams that
    // pact does not model arrives as `acp.<sessionUpdate>`. These are the
    // kinds the first 8-lane run showed to be pure volume for a human
    // watching live: thought fragments, tool progress/output (the
    // `tool_call` itself is already a `[tool]` line), context-fill ticks,
    // and session metadata. The per-lane JSONL log keeps every one.
    "acp.agent_thought_chunk",
    "acp.tool_call_update",
    "acp.usage_update",
    "acp.available_commands_update",
    "acp.config_option_update",
    "acp.session_info_update",
    "acp.current_mode_update",
    // Copilot CLI 1.0.114's process-lane stream (issue #449): about 560 of
    // 724 printed lines in a two-task fleet plus a two-unit run. Streaming
    // fragments of `assistant.message`, which pact already prints as
    // `[assistant]` and `[tool]` lines; reasoning text and tool progress,
    // the analogues of the ACP kinds above; and turn, model-call and
    // session lifecycle metadata.
    "assistant.message_delta",
    "assistant.message_start",
    "assistant.reasoning_delta",
    "assistant.reasoning",
    "assistant.turn_start",
    "assistant.turn_end",
    "assistant.idle",
    "model.call_start",
    "model.call_final_result",
    "model.call_finished",
    "tool.execution_start",
    "tool.execution_complete",
    "tool.shell_output",
    "user.message",
    "instruction.update",
    "session.start",
    "session.tools_updated",
    "session.indexed_search",
    "session.extensions_loaded",
    "session.mcp_server_tools_loaded",
    "session.custom_agents_updated",
    "session.managed_settings_resolved",
    // Codex CLI 0.144.3: `item.started` repeats the command or file change
    // its `item.completed` then prints as a `[tool]` line, and the turn
    // events carry only token counts (issue #456).
    "item.started",
    "turn.started",
    "turn.completed",
];

/// Whether an `AgentEvent::Other`'s raw JSON should be printed -- `false`
/// for a known-noisy type (see `SUPPRESSED_OTHER_EVENT_TYPES`), a
/// non-`init` `system` event, or an `assistant` event (see below), and
/// `--verbose` wasn't passed. Anything else still prints unconditionally:
/// an unrecognized event is far more likely to be a real message an
/// adapter doesn't parse in detail yet than something safe to drop
/// silently, so only specifically-confirmed noise is ever suppressed.
fn should_print_other(value: &serde_json::Value, verbose: bool) -> bool {
    if verbose {
        return true;
    }
    match value.get("type").and_then(serde_json::Value::as_str) {
        // Claude Code's `system` events with `subtype: "init"` never reach
        // here at all -- `parse_line` converts those to `AgentEvent::Init`
        // before the generic `Other` fallback. Every `system` event that
        // *does* land here is therefore, by construction, some other
        // subtype -- `thinking_tokens` (issue #102), `task_started`/
        // `task_notification` (background bash tasks), and presumably
        // more not yet observed. None of the other three adapters use
        // `"type":"system"` for anything, so this is safe across all of
        // them, not just Claude Code.
        Some("system") => false,
        // Same reasoning for `assistant`: a real text or tool-call block
        // is already surfaced as `AssistantText`/`ToolUse` before ever
        // reaching `Other` (see `parse_assistant`). The only way an
        // `assistant`-typed value lands here is a thinking-only turn
        // (extended thinking, no text/tool_use block yet) -- confirmed
        // empty `thinking` content in every capture so far (redacted by
        // the API), just a large opaque `signature` blob (issue #102).
        // No other adapter uses a bare `"type":"assistant"` discriminator.
        Some("assistant") => false,
        Some(t) => !SUPPRESSED_OTHER_EVENT_TYPES.contains(&t),
        None => true,
    }
}

/// The coordination server's name in every adapter's MCP config. Copilot
/// reports every MCP server it knows, most of them the user's own and
/// disabled in a lean home, so only this one prints unless `--verbose`.
const COORD_SERVER: &str = "pact-coord";

/// Same event formatting as `print_event`, prefixed with `label` so N
/// interleaved concurrent agents' output stays attributable -- see
/// docs/design/cli.md for the line-granularity locking note.
fn print_event_labeled(label: &str, event: &AgentEvent, verbose: bool) {
    match event {
        AgentEvent::Init { session_id } => println!("[{label}] [init] session {session_id}"),
        AgentEvent::CoordStatus { name, status } if verbose || name == COORD_SERVER => {
            println!("[{label}] [coord] {name}: {status}")
        }
        AgentEvent::CoordStatus { .. } => {}
        AgentEvent::AssistantText(text) => println!("[{label}] [assistant] {text}"),
        AgentEvent::ToolUse { name, input } => println!("[{label}] [tool] {name} {input}"),
        AgentEvent::Result { .. } => {}
        AgentEvent::Other(value) if should_print_other(value, verbose) => {
            println!("[{label}] [other] {value}")
        }
        AgentEvent::Other(_) => {}
        // Always printed, not gated behind should_print_other/verbose --
        // issue #241: the whole point is a visible heartbeat during a
        // long silent phase (e.g. dependency prep), so it can't be part
        // of the same default-suppressed noise list as adapter chatter.
        AgentEvent::Phase(text) => println!("[{label}] [phase] {text}"),
    }
}

/// Prints one streamed agent event -- see docs/design/cli.md for why
/// `Other` is not skipped by default except for the short, confirmed list
/// of known-noisy raw types (`should_print_other`), suppressed unless
/// `--verbose` is passed.
fn print_event(event: &AgentEvent, verbose: bool) {
    match event {
        AgentEvent::Init { session_id } => println!("[init] session {session_id}"),
        AgentEvent::CoordStatus { name, status } if verbose || name == COORD_SERVER => println!("[coord] {name}: {status}"),
        AgentEvent::CoordStatus { .. } => {}
        AgentEvent::AssistantText(text) => println!("[assistant] {text}"),
        AgentEvent::ToolUse { name, input } => println!("[tool] {name} {input}"),
        AgentEvent::Result { .. } => {} // surfaced by the caller as the final outcome instead
        AgentEvent::Other(value) if should_print_other(value, verbose) => println!("[other] {value}"),
        AgentEvent::Other(_) => {}
        AgentEvent::Phase(text) => println!("[phase] {text}"),
    }
}

/// Walks up from `start` looking for a directory containing `.git`.
fn find_repo_root(start: &Path) -> Result<PathBuf> {
    let mut dir = start.to_path_buf();
    let mut levels_up: u32 = 0;
    loop {
        if dir.join(".git").exists() {
            if let Some(warning) = unexpected_repo_root_warning(&dir, dirs::home_dir().as_deref(), levels_up) {
                eprintln!("warning: {warning}");
            }
            return Ok(dir);
        }
        if !dir.pop() {
            bail!(
                "no git repository found in '{}' or any parent directory; pass --repo explicitly \
                 -- or try: pact demo, which doesn't need a real repo",
                start.display()
            );
        }
        levels_up += 1;
    }
}

/// `find_repo_root` has no upper bound other than the filesystem root -- a
/// user running `pact` from a directory nested under an *unrelated* git
/// repo (most plausibly a dotfiles-manager home-directory repo, e.g.
/// chezmoi/yadm) silently gets that repo's `.pact` state instead of an
/// error (issue #136). Never blocks (an intentional home-directory-as-repo
/// setup is plausible, just unusual) -- only warns, with `--repo` as the
/// documented way to be explicit.
const REPO_ROOT_LEVELS_UP_WORTH_A_WARNING: u32 = 4;

fn unexpected_repo_root_warning(root: &Path, home: Option<&Path>, levels_up: u32) -> Option<String> {
    if home.is_some_and(|home| home == root) {
        return Some(format!(
            "pact found a git repository at your home directory ('{}') and is about to store \
             its state there -- if this isn't the repo you meant to run pact in, pass --repo \
             explicitly.",
            root.display()
        ));
    }
    if levels_up >= REPO_ROOT_LEVELS_UP_WORTH_A_WARNING {
        return Some(format!(
            "pact found the nearest git repository {levels_up} directories above the current \
             one, at '{}' -- if this isn't the repo you meant to run pact in, pass --repo \
             explicitly.",
            root.display()
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_prep_report(manager: &str, success: bool) -> pact_deps::ManagerPrepReport {
        pact_deps::ManagerPrepReport {
            manager: manager.to_string(),
            strategy: "npm-ci".to_string(),
            success,
            warnings: Vec::new(),
            linked_paths: Vec::new(),
        }
    }

    #[test]
    fn task_headline_keeps_a_short_task_and_cuts_a_brief_to_one_line() {
        assert_eq!(task_headline("add a feature", "a"), "add a feature");
        let brief = format!("Part of a larger task:\n> Add twice.\n## Your files\n{}", "- `calc.py`\n".repeat(20));
        let line = task_headline(&brief, "calc-twice");
        assert!(!line.contains('\n'), "{line}");
        assert!(line.starts_with("Part of a larger task: > Add twice. ## Your files"), "{line}");
        assert!(line.ends_with("... (full text: pact inspect calc-twice)"), "{line}");
    }

    #[test]
    fn dependency_summary_line_reports_none_detected_for_an_empty_report() {
        assert_eq!(dependency_summary_line(&[]), "none detected");
    }

    #[test]
    fn dependency_summary_line_joins_multiple_managers() {
        let reports = vec![fake_prep_report("npm", true), fake_prep_report("cargo", true)];
        assert_eq!(dependency_summary_line(&reports), "npm: ready; cargo: ready");
    }

    #[test]
    fn dependency_summary_line_reports_a_failed_manager() {
        let reports = vec![fake_prep_report("npm", false)];
        assert_eq!(dependency_summary_line(&reports), "npm: had issues (see pact inspect)");
    }

    #[test]
    fn validate_workspace_name_accepts_a_normal_name() {
        assert!(validate_workspace_name("add-pagination").is_ok());
    }

    #[test]
    fn validate_workspace_name_rejects_a_name_with_no_alphanumeric_characters() {
        let err = validate_workspace_name("---").unwrap_err();
        assert!(err.to_string().contains("alphanumeric"), "unexpected error: {err}");
    }

    #[test]
    fn first_duplicate_finds_a_repeated_name() {
        let names = vec!["a".to_string(), "b".to_string(), "a".to_string()];
        assert_eq!(first_duplicate(&names), Some("a"));
    }

    #[test]
    fn first_duplicate_returns_none_for_all_distinct_names() {
        let names = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        assert_eq!(first_duplicate(&names), None);
    }

    fn fake_status_row(id: &str, agent_alive: Option<bool>, coord_connected: bool) -> StatusWorkspaceRow {
        StatusWorkspaceRow {
            workspace: pact_vcs::Workspace {
                id: id.to_string(),
                path: std::path::PathBuf::from(id),
                branch: format!("pact/{id}"),
                task: "fake task".to_string(),
                created_at: 0,
                agent_pid: None,
                base_commit: "deadbeef".to_string(),
                linked_paths: Vec::new(),
                session_id: None,
                shared_batch: None,
                acp_session: None,
            },
            dirty: Some(false),
            agent_alive,
            no_files_touched: false,
            pending_messages: 0,
            held_claims: Vec::new(),
            coord_connected,
        }
    }

    #[test]
    fn status_hints_flags_a_finished_workspace_that_never_connected() {
        let rows = vec![fake_status_row("ws-a", Some(false), false)];
        let hints = status_hints(&rows, &[]);
        assert!(
            hints.iter().any(|h| h.contains("without ever connecting") && h.contains("ws-a")),
            "expected a never-connected hint naming ws-a, got: {hints:?}"
        );
    }

    #[test]
    fn status_hints_does_not_flag_a_still_running_workspace_that_has_not_connected_yet() {
        // A running agent may just not have launched mcp-serve yet -- not
        // worth flagging until it's actually finished.
        let rows = vec![fake_status_row("ws-a", Some(true), false)];
        let hints = status_hints(&rows, &[]);
        assert!(!hints.iter().any(|h| h.contains("without ever connecting")), "got: {hints:?}");
    }

    #[test]
    fn status_hints_does_not_flag_a_shared_tree_batch_whose_lanes_ran_the_agents() {
        let mut lane = fake_status_row("lane-a", Some(false), true);
        lane.workspace.shared_batch = Some("batch-1".to_string());
        let rows = vec![fake_status_row("batch-1", None, false), lane];
        let hints = status_hints(&rows, &[]);
        assert!(!hints.iter().any(|h| h.contains("without ever connecting")), "got: {hints:?}");
    }

    #[test]
    fn status_hints_does_not_flag_a_workspace_that_did_connect() {
        let rows = vec![fake_status_row("ws-a", Some(false), true)];
        let hints = status_hints(&rows, &[]);
        assert!(!hints.iter().any(|h| h.contains("without ever connecting")), "got: {hints:?}");
    }

    #[test]
    fn git_version_supports_worktree_true_for_a_recent_version() {
        assert_eq!(git_version_supports_worktree("git version 2.46.0.windows.1"), Some(true));
    }

    #[test]
    fn git_version_supports_worktree_false_for_a_too_old_version() {
        assert_eq!(git_version_supports_worktree("git version 2.4.9"), Some(false));
    }

    #[test]
    fn git_version_supports_worktree_true_exactly_at_the_minimum() {
        assert_eq!(git_version_supports_worktree("git version 2.5.0"), Some(true));
    }

    #[test]
    fn git_version_supports_worktree_none_for_unparseable_input() {
        assert_eq!(git_version_supports_worktree("not a git version string"), None);
    }

    #[test]
    fn unexpected_repo_root_warning_fires_for_the_home_directory() {
        let home = Path::new("/home/zekar");
        assert!(unexpected_repo_root_warning(home, Some(home), 0).is_some());
    }

    #[test]
    fn unexpected_repo_root_warning_fires_when_walked_up_far_enough() {
        let root = Path::new("/some/very/distant/ancestor");
        assert!(unexpected_repo_root_warning(root, Some(Path::new("/home/zekar")), 4).is_some());
    }

    #[test]
    fn unexpected_repo_root_warning_is_silent_for_a_nearby_ordinary_repo() {
        let root = Path::new("/home/zekar/projects/pact");
        assert!(unexpected_repo_root_warning(root, Some(Path::new("/home/zekar")), 1).is_none());
    }

    #[test]
    fn unexpected_repo_root_warning_is_silent_with_no_home_dir_known() {
        let root = Path::new("/some/repo");
        assert!(unexpected_repo_root_warning(root, None, 0).is_none());
    }

    #[test]
    fn parse_task_spec_uses_explicit_prefix_with_no_default() {
        let (kind, task, name) = parse_task_spec("claude:fix the bug", None).unwrap();
        assert_eq!(kind, AgentKind::Claude);
        assert_eq!(task, "fix the bug");
        assert_eq!(name, "claude");
    }

    #[test]
    fn parse_task_spec_requires_a_prefix_when_no_default_is_set() {
        let err = parse_task_spec("fix the bug", None).unwrap_err();
        assert!(err.to_string().contains("must be in the form"), "unexpected error: {err}");
    }

    #[test]
    fn preview_arguments_are_quoted_the_way_each_shell_reads_them() {
        assert_eq!(shell_quote("--allow-all-tools", true), "--allow-all-tools");
        assert_eq!(shell_quote("unit A", true), "\"unit A\"");
        assert_eq!(shell_quote("say \"hi\"", true), "\"say \\\"hi\\\"\"");
        assert_eq!(shell_quote("shell(npm install:*)", true), "\"shell(npm install:*)\"");
        assert_eq!(shell_quote("", true), "\"\"");
        assert_eq!(shell_quote("unit A", false), "'unit A'");
        assert_eq!(shell_quote("it's", false), "'it'\\''s'");
        assert_eq!(shell_quote("shell(npm:*)", false), "'shell(npm:*)'");
        assert_eq!(shell_quote("@C:/x/y.json", false), "@C:/x/y.json");
    }

    #[test]
    fn parse_task_spec_falls_back_to_default_when_no_prefix_present() {
        let (kind, task, name) =
            parse_task_spec("fix the bug", Some((AgentKind::Copilot, "copilot"))).unwrap();
        assert_eq!(kind, AgentKind::Copilot);
        assert_eq!(task, "fix the bug");
        assert_eq!(name, "copilot");
    }

    #[test]
    fn parse_task_spec_prefix_wins_over_default_for_mixed_batches() {
        let (kind, task, name) =
            parse_task_spec("claude:fix the bug", Some((AgentKind::Copilot, "copilot"))).unwrap();
        assert_eq!(kind, AgentKind::Claude);
        assert_eq!(task, "fix the bug");
        assert_eq!(name, "claude");
    }

    #[test]
    fn parse_task_spec_falls_back_to_default_when_colon_prefix_is_not_a_known_agent() {
        // A colon in the task text itself, not a real agent prefix -- with
        // a default set, the whole string is the task text.
        let (kind, task, name) =
            parse_task_spec("fix the bug: handle empty array", Some((AgentKind::Copilot, "copilot"))).unwrap();
        assert_eq!(kind, AgentKind::Copilot);
        assert_eq!(task, "fix the bug: handle empty array");
        assert_eq!(name, "copilot");
    }

    #[test]
    fn parse_task_spec_reports_unknown_agent_prefix_when_no_default_is_set() {
        let err = parse_task_spec("bogus:fix the bug", None).unwrap_err();
        assert!(err.to_string().contains("unknown agent 'bogus'"), "unexpected error: {err}");
    }

    #[test]
    fn parse_task_spec_rejects_empty_task_text_after_prefix() {
        let err = parse_task_spec("claude:", None).unwrap_err();
        assert!(err.to_string().contains("empty task text"), "unexpected error: {err}");
    }

    #[test]
    fn parse_task_file_spec_reads_text_and_names_the_workspace_from_the_stem() {
        let dir = std::env::temp_dir().join(format!("pact-task-file-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("hub-hooks.md");
        std::fs::write(&path, "Write tests for the hub hooks.\nCover load, create, delete.").unwrap();

        let (kind, task, agent_name, name) =
            parse_task_file_spec(path.to_str().unwrap(), Some((AgentKind::Copilot, "copilot"))).unwrap();
        assert_eq!(kind, AgentKind::Copilot);
        assert_eq!(agent_name, "copilot");
        assert_eq!(name, "hub-hooks");
        assert!(task.contains("Cover load, create, delete."));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_task_file_spec_honors_an_agent_prefix() {
        let dir = std::env::temp_dir().join(format!("pact-task-file-prefix-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("api-routes.md");
        std::fs::write(&path, "brief body").unwrap();

        let spec = format!("claude:{}", path.to_str().unwrap());
        let (kind, task, agent_name, name) = parse_task_file_spec(&spec, None).unwrap();
        assert_eq!(kind, AgentKind::Claude);
        assert_eq!(agent_name, "claude");
        assert_eq!(task, "brief body");
        assert_eq!(name, "api-routes");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_task_file_spec_errors_on_a_missing_file() {
        let err = parse_task_file_spec("definitely/not/here.md", Some((AgentKind::Copilot, "copilot"))).unwrap_err();
        assert!(err.to_string().contains("reading --task-file"), "unexpected error: {err}");
    }

    #[test]
    fn parse_task_file_spec_errors_on_an_empty_file() {
        let dir = std::env::temp_dir().join(format!("pact-task-file-empty-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("blank.md");
        std::fs::write(&path, "   \n").unwrap();
        let err = parse_task_file_spec(path.to_str().unwrap(), Some((AgentKind::Copilot, "copilot"))).unwrap_err();
        assert!(err.to_string().contains("is empty"), "unexpected error: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_task_file_spec_requires_an_agent_when_no_default_and_no_prefix() {
        let err = parse_task_file_spec("briefs/unit.md", None).unwrap_err();
        assert!(err.to_string().contains("no agent"), "unexpected error: {err}");
    }

    #[test]
    fn should_print_other_suppresses_known_noisy_types_by_default() {
        let value = serde_json::json!({"type": "session.background_tasks_changed", "data": {}});
        assert!(!should_print_other(&value, false));

        let value = serde_json::json!({"type": "tool.execution_partial_result", "data": {}});
        assert!(!should_print_other(&value, false));

        let value = serde_json::json!({"type": "assistant.tool_call_delta", "data": {}});
        assert!(!should_print_other(&value, false));

        let value = serde_json::json!({"type": "session.skills_loaded", "data": {}});
        assert!(!should_print_other(&value, false));

        let value = serde_json::json!({"type": "rate_limit_event", "data": {}});
        assert!(!should_print_other(&value, false));

        let value = serde_json::json!({"type": "user", "message": {}});
        assert!(!should_print_other(&value, false));
    }

    /// Issue #339: the ACP runtime tags unmodelled session updates as
    /// `acp.<kind>`; the kinds the first 8-lane run showed to be pure
    /// volume are suppressed by default, an unknown ACP kind still prints.
    #[test]
    fn should_print_other_suppresses_the_noisy_acp_update_kinds_but_not_unknown_ones() {
        for kind in ["agent_thought_chunk", "tool_call_update", "usage_update", "available_commands_update", "config_option_update", "session_info_update", "current_mode_update"] {
            let value = serde_json::json!({"type": format!("acp.{kind}"), "sessionId": "s", "update": {}});
            assert!(!should_print_other(&value, false), "acp.{kind} must be suppressed by default");
            assert!(should_print_other(&value, true), "acp.{kind} must show under --verbose");
        }
        let value = serde_json::json!({"type": "acp.something_new", "sessionId": "s", "update": {}});
        assert!(should_print_other(&value, false), "an ACP kind pact has never seen stays visible");
    }

    /// Regression test for issue #102: `system` events with a subtype
    /// other than `init` (which never reaches `should_print_other` at
    /// all -- it's consumed into `AgentEvent::Init` first), and
    /// thinking-only `assistant` turns, both leak through as raw `[other]`
    /// noise unless suppressed here.
    #[test]
    fn should_print_other_suppresses_non_init_system_events_and_thinking_only_assistant_turns() {
        let value = serde_json::json!({"type": "system", "subtype": "thinking_tokens", "estimated_tokens": 50});
        assert!(!should_print_other(&value, false));

        let value = serde_json::json!({"type": "system", "subtype": "task_started"});
        assert!(!should_print_other(&value, false));

        let value = serde_json::json!({"type": "assistant", "message": {"content": [{"type": "thinking", "thinking": ""}]}});
        assert!(!should_print_other(&value, false));
    }

    #[test]
    fn should_print_other_shows_known_noisy_types_when_verbose() {
        let value = serde_json::json!({"type": "session.background_tasks_changed", "data": {}});
        assert!(should_print_other(&value, true));

        let value = serde_json::json!({"type": "system", "subtype": "thinking_tokens"});
        assert!(should_print_other(&value, true));

        let value = serde_json::json!({"type": "assistant", "message": {"content": [{"type": "thinking", "thinking": ""}]}});
        assert!(should_print_other(&value, true));
    }

    #[test]
    fn should_print_other_prints_unrecognized_types_by_default() {
        // Only specifically-confirmed noise is ever suppressed -- anything
        // else stays visible even without --verbose, since it's more
        // likely to be a real message this adapter doesn't parse yet.
        let value = serde_json::json!({"type": "assistant.some_new_event", "data": {}});
        assert!(should_print_other(&value, false));

        let value = serde_json::json!({"no_type_field": true});
        assert!(should_print_other(&value, false));
    }

    #[test]
    fn distinct_overlapping_task_count_matches_the_simple_two_task_case() {
        let overlaps = vec![PredictedOverlap { token: "src/index.js".to_string(), task_indices: vec![0, 1] }];
        assert_eq!(distinct_overlapping_task_count(&overlaps), 2);
    }

    #[test]
    fn distinct_overlapping_task_count_does_not_double_count_shared_tasks() {
        // Same 2 tasks (0 and 1) overlapping on 3 different tokens must
        // still report 2 distinct tasks, not 3 x 2 = 6.
        let overlaps = vec![
            PredictedOverlap { token: "src/index.js".to_string(), task_indices: vec![0, 1] },
            PredictedOverlap { token: "test/index.test.js".to_string(), task_indices: vec![0, 1] },
            PredictedOverlap { token: "package.json".to_string(), task_indices: vec![0, 1] },
        ];
        assert_eq!(distinct_overlapping_task_count(&overlaps), 2);
    }

    #[test]
    fn distinct_overlapping_task_count_unions_across_non_identical_task_sets() {
        // Tasks 0/1 overlap on one file, tasks 1/2 overlap on another --
        // task 1 must not be counted twice.
        let overlaps = vec![
            PredictedOverlap { token: "src/index.js".to_string(), task_indices: vec![0, 1] },
            PredictedOverlap { token: "src/other.js".to_string(), task_indices: vec![1, 2] },
        ];
        assert_eq!(distinct_overlapping_task_count(&overlaps), 3);
    }

    #[test]
    fn estimate_input_tokens_is_roughly_chars_over_four() {
        assert_eq!(estimate_input_tokens("abcd"), 1);
        assert_eq!(estimate_input_tokens(&"a".repeat(4000)), 1000);
        assert_eq!(estimate_input_tokens(""), 0);
    }

    #[test]
    fn adapter_rate_flags_copilot_as_flat_rate_and_the_others_as_metered() {
        assert!(adapter_rate(AgentKind::Copilot).flat_rate);
        assert!(!adapter_rate(AgentKind::Claude).flat_rate);
        assert!(!adapter_rate(AgentKind::Codex).flat_rate);
        assert!(!adapter_rate(AgentKind::Gemini).flat_rate);
    }

    #[test]
    fn adapter_rate_low_tier_is_never_pricier_than_high_tier() {
        for kind in [AgentKind::Claude, AgentKind::Codex, AgentKind::Gemini] {
            let rate = adapter_rate(kind);
            assert!(rate.input_per_mtok_usd.0 <= rate.input_per_mtok_usd.1);
            assert!(rate.output_per_mtok_usd.0 <= rate.output_per_mtok_usd.1);
        }
    }
}
