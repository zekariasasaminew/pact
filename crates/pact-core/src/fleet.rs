//! `pact fleet` (issue #388): independent tasks, each in its own
//! repository if needed, one workspace and branch per task, never merged
//! together. See docs/design/run-planner.md ("`pact fleet`").

use std::collections::BTreeMap;
use std::path::PathBuf;

use pact_agents::{AgentEvent, AgentKind, Supervisor};
use pact_vcs::{FileStat, Workspace};

use crate::{Admission, LaneRuntime, Orchestrator, SpawnOptions};

/// One independent task of a fleet.
pub struct FleetTask {
    /// Workspace name; the branch is `pact/<slug of name>`.
    pub name: String,
    /// Top level of the git repository the task runs in.
    pub repo: PathBuf,
    pub agent: AgentKind,
    /// `None` keeps the agent CLI's own default model.
    pub model: Option<String>,
    pub prompt: String,
}

/// How a worker says its task ended, in the report it closes with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReportStatus {
    Done,
    Blocked,
    Failed,
}

/// The report a worker ends its final message with when its prompt
/// carried `REPORT_CONTRACT`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WorkerReport {
    pub status: ReportStatus,
    pub changed: String,
    pub verified: String,
    pub not_verified: String,
    pub notes: String,
}

/// Appended to a prompt by `SpawnOptions::report_contract`.
pub const REPORT_CONTRACT: &str = "When you finish, end your final message with this report, one field per line:
STATUS: done | blocked | failed
CHANGED: <files you changed, comma separated, or none>
VERIFIED: <what you ran or checked that proves it works>
NOT VERIFIED: <what you could not check>
NOTES: <anything the reviewer must know; for blocked, the question>";

/// `prompt` followed by a blank line and the report contract.
pub fn with_report_contract(prompt: &str) -> String {
    format!("{}\n\n{REPORT_CONTRACT}", prompt.trim_end())
}

/// How much of the previous final message a reply prompt carries. The
/// report is at its end, so the tail is kept.
const REPLY_PREVIOUS_MAX_CHARS: usize = 6000;

/// The prompt for running an agent again in the workspace of a task it
/// stopped on (issue #395): the original task, the replies the user gave
/// on earlier stops (`earlier`, oldest first, issue #400), what the agent
/// said last, and the user's answer.
pub fn reply_prompt(original: &str, earlier: &[String], previous: &str, answer: &str) -> String {
    let previous = previous.trim();
    let skip = previous.chars().count().saturating_sub(REPLY_PREVIOUS_MAX_CHARS);
    let previous: String = previous.chars().skip(skip).collect();
    let mut thread = String::new();
    if !earlier.is_empty() {
        thread.push_str("What the user told you on your earlier stops, oldest first; it still applies:\n");
        for (index, reply) in earlier.iter().enumerate() {
            thread.push_str(&format!("{}. {}\n", index + 1, reply.trim()));
        }
        thread.push('\n');
    }
    format!(
        "You worked on the task below earlier, in this same directory, and stopped. \
         Everything you changed is still here. Continue from it; do not start over.\n\n\
         The task:\n{}\n\n{thread}Your final message last time:\n{}\n\nThe user's reply:\n{}",
        original.trim(),
        if previous.is_empty() { "(none recorded)" } else { &previous },
        answer.trim()
    )
}

/// Strips the markdown a model tends to wrap a field label in (`- `,
/// `**STATUS:**`) and returns the label upper-cased with its value.
fn report_field(line: &str) -> Option<(String, String)> {
    let line = line.trim().trim_start_matches(['-', '*', '>', ' ', '`', '#']);
    let (label, value) = line.split_once(':')?;
    let label = label.trim().trim_matches(['*', '_', '`']).trim().to_ascii_uppercase();
    let value = value.trim().trim_start_matches(['*', '_']).trim().trim_end_matches('`').trim();
    Some((label, value.to_string()))
}

/// The report in a run's summary, else in the agent's last message: only
/// Claude Code puts its final text in the summary (issue #447).
pub fn report_in(run: &pact_agents::RunOutcome) -> Option<WorkerReport> {
    parse_worker_report(&run.summary).or_else(|| run.final_text.as_deref().and_then(parse_worker_report))
}

/// Reads the worker report out of an agent's final message. The last
/// `STATUS:` line wins, so a report quoted earlier in the message (the
/// contract itself, say) is ignored; the other fields are read from the
/// lines after it. `None` when there is no `STATUS:` line with a known
/// value.
pub fn parse_worker_report(text: &str) -> Option<WorkerReport> {
    let fields: Vec<(String, String)> = text.lines().filter_map(report_field).collect();
    // The contract's own template line reads "done | blocked | failed";
    // an agent that echoes it has not reported anything.
    let start = fields.iter().rposition(|(label, value)| label == "STATUS" && !value.contains('|'))?;
    let status_word: String =
        fields[start].1.chars().take_while(|c| c.is_ascii_alphabetic()).collect::<String>().to_ascii_lowercase();
    let status = match status_word.as_str() {
        "done" => ReportStatus::Done,
        "blocked" => ReportStatus::Blocked,
        "failed" => ReportStatus::Failed,
        _ => return None,
    };
    let field = |name: &str| {
        fields[start + 1..].iter().find(|(label, _)| label == name).map(|(_, value)| value.clone()).unwrap_or_default()
    };
    Some(WorkerReport {
        status,
        changed: field("CHANGED"),
        verified: field("VERIFIED"),
        not_verified: field("NOT VERIFIED"),
        notes: field("NOTES"),
    })
}

/// What became of one fleet task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum FleetStatus {
    /// The agent process succeeded and reported `STATUS: done`.
    Done,
    Blocked,
    Failed,
    /// The agent finished without the report the contract asks for.
    Unreported,
    /// The task never produced an agent result: the repository could not
    /// be opened, the workspace could not be created, or the launch failed.
    Error,
}

impl FleetStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Blocked => "blocked",
            Self::Failed => "failed",
            Self::Unreported => "unreported",
            Self::Error => "error",
        }
    }
}

/// One task's result, in the order the tasks were given.
#[derive(Debug, Clone, serde::Serialize)]
pub struct FleetOutcome {
    pub index: usize,
    pub name: String,
    pub status: FleetStatus,
    /// `None` only when the workspace was never created.
    pub workspace: Option<Workspace>,
    pub report: Option<WorkerReport>,
    /// The agent's final message, or the error for `FleetStatus::Error`.
    pub summary: String,
    /// Seconds the agent ran, not counting time queued for admission.
    pub seconds: u64,
    /// Lines added and removed per file in the workspace since its base
    /// commit, committed or not (issue #463); `None` without a workspace.
    pub changes: Option<Vec<FileStat>>,
}

fn status_of(process_succeeded: bool, report: Option<&WorkerReport>) -> FleetStatus {
    match report.map(|r| r.status) {
        None => FleetStatus::Unreported,
        Some(ReportStatus::Blocked) => FleetStatus::Blocked,
        Some(ReportStatus::Done) if process_succeeded => FleetStatus::Done,
        Some(ReportStatus::Done | ReportStatus::Failed) => FleetStatus::Failed,
    }
}

/// Runs every task concurrently as a process lane in a workspace of its
/// own, in its own repository, under one `Supervisor` (one Ctrl-C stops
/// them all) and one `Admission` (the concurrency limit and memory floor
/// in `options.admission` cover the whole fleet, not each repository).
/// `on_event` receives the task's index with each event and is called
/// from that task's thread.
pub fn run_fleet(
    tasks: Vec<FleetTask>,
    options: &SpawnOptions<'_>,
    on_event: impl Fn(usize, &AgentEvent) + Sync,
) -> Vec<FleetOutcome> {
    let FleetRunner { supervisor, admission } = FleetRunner::new(options.admission);

    let mut orchestrators: BTreeMap<PathBuf, Result<Orchestrator, String>> = BTreeMap::new();
    for task in &tasks {
        orchestrators
            .entry(task.repo.clone())
            .or_insert_with(|| Orchestrator::open(task.repo.clone()).map_err(|err| format!("{err:#}")));
    }

    std::thread::scope(|scope| {
        let handles: Vec<_> = tasks
            .iter()
            .enumerate()
            .map(|(index, task)| {
                let supervisor = &supervisor;
                let admission = &admission;
                let on_event = &on_event;
                let orchestrator = &orchestrators[&task.repo];
                scope.spawn(move || run_task(index, task, false, orchestrator, options, supervisor, admission, on_event))
            })
            .collect();

        handles
            .into_iter()
            .zip(&tasks)
            .enumerate()
            .map(|(index, (handle, task))| {
                handle.join().unwrap_or_else(|panic| {
                    let message = panic
                        .downcast_ref::<&str>()
                        .map(|s| s.to_string())
                        .or_else(|| panic.downcast_ref::<String>().cloned())
                        .unwrap_or_else(|| "no panic message".to_string());
                    error_outcome(index, task, format!("fleet task thread panicked: {message}"))
                })
            })
            .collect()
    })
}

/// The `Supervisor` and `Admission` a fleet shares, for a caller that
/// starts tasks one at a time over a long life (`pact ui`) instead of
/// handing `run_fleet` a fixed list. Make one per process: a second
/// `Supervisor` cannot install a Ctrl-C handler.
pub struct FleetRunner {
    supervisor: Supervisor,
    admission: Admission,
}

impl FleetRunner {
    pub fn new(policy: crate::AdmissionPolicy) -> Self {
        Self { supervisor: Supervisor::new(), admission: Admission::new(policy) }
    }

    pub fn policy(&self) -> &crate::AdmissionPolicy {
        self.admission.policy()
    }

    /// Call after removing the workspace of a task that may still be
    /// waiting for admission, so it leaves the line now.
    pub fn recheck_waiters(&self) {
        self.admission.recheck();
    }

    /// Runs one task to its end on the calling thread, waiting for
    /// admission first. `options.admission` is ignored in favour of the
    /// runner's own policy.
    pub fn run_one(
        &self,
        task: &FleetTask,
        options: &SpawnOptions<'_>,
        on_event: impl Fn(&AgentEvent) + Sync,
    ) -> FleetOutcome {
        let orchestrator = Orchestrator::open(task.repo.clone()).map_err(|err| format!("{err:#}"));
        run_task(0, task, false, &orchestrator, options, &self.supervisor, &self.admission, &|_, event| on_event(event))
    }

    /// `run_one` in the workspace `task.name` already has, instead of a
    /// new one (issue #395). `task.prompt` is the whole new prompt; see
    /// `reply_prompt`.
    pub fn rerun_one(
        &self,
        task: &FleetTask,
        options: &SpawnOptions<'_>,
        on_event: impl Fn(&AgentEvent) + Sync,
    ) -> FleetOutcome {
        let orchestrator = Orchestrator::open(task.repo.clone()).map_err(|err| format!("{err:#}"));
        run_task(0, task, true, &orchestrator, options, &self.supervisor, &self.admission, &|_, event| on_event(event))
    }
}

fn error_outcome(index: usize, task: &FleetTask, summary: String) -> FleetOutcome {
    FleetOutcome {
        index,
        name: task.name.clone(),
        status: FleetStatus::Error,
        workspace: None,
        report: None,
        summary,
        seconds: 0,
        changes: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn run_task(
    index: usize,
    task: &FleetTask,
    existing_workspace: bool,
    orchestrator: &Result<Orchestrator, String>,
    options: &SpawnOptions<'_>,
    supervisor: &Supervisor,
    admission: &Admission,
    on_event: &(impl Fn(usize, &AgentEvent) + Sync),
) -> FleetOutcome {
    let orchestrator = match orchestrator {
        Ok(orchestrator) => orchestrator,
        Err(err) => return error_outcome(index, task, format!("could not open {}: {err}", task.repo.display())),
    };
    let lane_options = SpawnOptions {
        model: task.model.as_deref(),
        runtime: LaneRuntime::Process,
        shared_tree: false,
        report_contract: true,
        ..*options
    };
    let result = if existing_workspace {
        orchestrator.rerun_with_supervisor(supervisor, task.agent, &task.name, &task.prompt, &lane_options, Some(admission.place(None)), |event| {
            on_event(index, event)
        })
    } else {
        orchestrator.spawn_with_supervisor(
            supervisor,
            task.agent,
            &task.prompt,
            Some(&task.name),
            &lane_options,
            Some(admission.place(None)),
            None,
            None,
            |event| on_event(index, event),
        )
    };
    match result {
        Ok((workspace, run)) => {
            let report = report_in(&run);
            let seconds = orchestrator
                .run_metadata(&workspace.id)
                .map(|meta| meta.ended_at.saturating_sub(meta.started_at))
                .unwrap_or(0);
            let base = if workspace.base_commit.is_empty() { "HEAD" } else { &workspace.base_commit };
            let changes = pact_vcs::diff_numstat(&workspace.path, base, None)
                .inspect_err(|err| tracing::warn!("computing the diff stat of {}: {err:#}", workspace.id))
                .ok();
            FleetOutcome {
                index,
                name: task.name.clone(),
                status: status_of(run.success, report.as_ref()),
                workspace: Some(workspace),
                report,
                summary: run.final_text.unwrap_or(run.summary),
                seconds,
                changes,
            }
        }
        Err(err) => error_outcome(index, task, format!("{err:#}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_worker_report_reads_every_field() {
        let report = parse_worker_report(
            "All set.\n\nSTATUS: done\nCHANGED: src/a.rs, src/b.rs\nVERIFIED: cargo test\nNOT VERIFIED: the Windows path\nNOTES: none",
        )
        .unwrap();
        assert_eq!(report.status, ReportStatus::Done);
        assert_eq!(report.changed, "src/a.rs, src/b.rs");
        assert_eq!(report.verified, "cargo test");
        assert_eq!(report.not_verified, "the Windows path");
        assert_eq!(report.notes, "none");
    }

    #[test]
    fn parse_worker_report_tolerates_markdown_bold_and_list_markers() {
        let report =
            parse_worker_report("- **STATUS:** blocked\n- **NOTES:** which database should this use?").unwrap();
        assert_eq!(report.status, ReportStatus::Blocked);
        assert_eq!(report.notes, "which database should this use?");
        assert_eq!(report.changed, "");

        let report = parse_worker_report("**Status**: Failed.\n**Notes**: the build is broken on main").unwrap();
        assert_eq!(report.status, ReportStatus::Failed);
        assert_eq!(report.notes, "the build is broken on main");
    }

    #[test]
    fn parse_worker_report_uses_the_last_status_line() {
        let report = parse_worker_report(
            "STATUS: blocked\nNOTES: first attempt\nThen I found the answer.\nSTATUS: done\nNOTES: second attempt",
        )
        .unwrap();
        assert_eq!(report.status, ReportStatus::Done);
        assert_eq!(report.notes, "second attempt");
    }

    #[test]
    fn report_in_falls_back_to_the_final_message_when_the_summary_is_only_an_exit_code() {
        let run = pact_agents::RunOutcome {
            success: true,
            summary: "exit code 0".to_string(),
            final_text: Some("Added mul.\n\nSTATUS: done\nCHANGED: calc.py".to_string()),
        };
        let report = report_in(&run).unwrap();
        assert_eq!(report.status, ReportStatus::Done);
        assert_eq!(report.changed, "calc.py");
    }

    #[test]
    fn parse_worker_report_is_none_without_a_usable_status() {
        assert_eq!(parse_worker_report("I changed the file and it works."), None);
        assert_eq!(parse_worker_report("STATUS: probably fine"), None);
        assert_eq!(parse_worker_report(REPORT_CONTRACT), None);
    }

    #[test]
    fn reply_prompt_carries_the_task_the_last_message_and_the_answer() {
        let prompt = reply_prompt("Add a cache.
", &[], "STATUS: blocked
NOTES: Redis or in memory?", " In memory. ");
        assert!(prompt.contains("The task:
Add a cache.

Your final message last time:
STATUS: blocked"), "{prompt}");
        assert!(prompt.ends_with("The user's reply:
In memory."), "{prompt}");

        let long = format!("{}END", "x".repeat(REPLY_PREVIOUS_MAX_CHARS * 2));
        let prompt = reply_prompt("t", &[], &long, "a");
        assert!(prompt.contains("END

The user's reply:"), "the tail of a long message is kept");
        assert!(prompt.len() < REPLY_PREVIOUS_MAX_CHARS + 500);
        assert!(reply_prompt("t", &[], "", "a").contains("(none recorded)"));
        assert!(!reply_prompt("t", &[], "", "a").contains("earlier stops"));

        let prompt = reply_prompt("t", &["In memory.".to_string(), " No TTL. ".to_string()], "p", "a");
        assert!(prompt.contains("it still applies:\n1. In memory.\n2. No TTL.\n\nYour final message last time:\np"), "{prompt}");
    }

    #[test]
    fn with_report_contract_appends_after_one_blank_line() {
        let prompt = with_report_contract("Fix the login bug.\n");
        assert!(prompt.starts_with("Fix the login bug.\n\nWhen you finish"));
        assert!(prompt.ends_with("for blocked, the question>"));
    }

    #[test]
    fn a_task_is_done_only_when_the_process_succeeded_and_reported_done() {
        let report = |status| WorkerReport {
            status,
            changed: String::new(),
            verified: String::new(),
            not_verified: String::new(),
            notes: String::new(),
        };
        assert_eq!(status_of(true, Some(&report(ReportStatus::Done))), FleetStatus::Done);
        assert_eq!(status_of(false, Some(&report(ReportStatus::Done))), FleetStatus::Failed);
        assert_eq!(status_of(true, Some(&report(ReportStatus::Blocked))), FleetStatus::Blocked);
        assert_eq!(status_of(true, Some(&report(ReportStatus::Failed))), FleetStatus::Failed);
        assert_eq!(status_of(true, None), FleetStatus::Unreported);
    }
}
