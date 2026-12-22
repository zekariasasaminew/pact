//! Admission control for `spawn_many` -- see docs/design/admission.md ("
//! Admission control", issue #285). Bounds how many agents are in their
//! "running" phase at once, refuses to launch into a machine that is
//! already short of memory, and spaces launches out so a provider does
//! not see N simultaneous new sessions.

use std::collections::BTreeSet;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

/// The limits one `spawn_many` batch runs under. Defaults were chosen for
/// the owner's 14 GB laptop, where measured lean agents peak at
/// 0.3-0.45 GB each and a test run or build at 1.5-1.9 GB: two editors
/// plus one verifier is what fits with a browser open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdmissionPolicy {
    /// Most agents in their running phase at once. Workspace creation and
    /// dependency prep are not counted -- in link mode they take about a
    /// second and having them done means a queued task launches the
    /// moment a slot frees.
    pub max_concurrent: usize,
    /// Minimum available memory (MiB) before another agent is admitted.
    /// `0` disables the check.
    pub min_free_mem_mb: u64,
    /// Minimum gap between two admissions. Providers reject bursts of new
    /// sessions (anthropics/claude-code#53922), so even a machine with
    /// room should not start N agents in the same instant.
    pub stagger: Duration,
    /// Memory (MiB) each already-running agent is expected to *grow into*
    /// but has not yet claimed when the next admission is decided (issue
    /// #320). A lean agent sits at 0.3-0.45 GB while authoring and then
    /// runs a 1.5-1.9 GB test suite or build later; a gate that reads
    /// instantaneous free memory admits N agents against the same free
    /// pool and they peak together. Measured: 8 lanes admitted into 5 GB
    /// free drove the machine to 296 MB and then 112 MB free. Each
    /// running lane reserves this much against the floor. `0` disables
    /// the reservation and restores the pre-#320 instantaneous check.
    pub per_lane_reserve_mb: u64,
    /// The part of `per_lane_reserve_mb` a lane has claimed for good once
    /// it is `SETTLE_AFTER` past its launch (issue #485). From then on it
    /// is missing from the available figure and no longer reserved. `0`
    /// reserves the full amount for a lane's whole life.
    pub settled_lane_mb: u64,
}

impl Default for AdmissionPolicy {
    fn default() -> Self {
        Self::for_runtime(crate::LaneRuntime::Process)
    }
}

impl AdmissionPolicy {
    /// Reserve for a lane that is its own agent CLI process: a lean agent
    /// at 0.3-0.45 GB plus the 1.5-1.9 GB test run or build it later
    /// triggers (issue #320).
    pub const PROCESS_LANE_RESERVE_MB: u64 = 1200;
    /// Reserve for a `pact run` lane that is its own agent CLI process
    /// (issue #480): the agent alone, at the top of the measured
    /// 0.3-0.45 GB. `run` briefs its lanes to check only through
    /// `run_check`, which accounts for check memory itself.
    pub const RUN_PROCESS_LANE_RESERVE_MB: u64 = 450;
    /// `settled_lane_mb` for those lanes: 18 Claude lanes each held about
    /// 180 MB within 3 s of launch and until they ended (issue #485).
    pub const RUN_PROCESS_LANE_SETTLED_MB: u64 = 180;
    /// Reserve for a lane that is a session inside a shared agent process
    /// (issue #332). The agent's own memory is shared across lanes, so
    /// what a lane still grows into is its test run or build. Measured in
    /// benchmark arm Q: eight such lanes peaked at 3.9 GB together, about
    /// 490 MB each at the batch's peak, with 3.3 GB still free; the
    /// process default of 1200 would have throttled that run to three or
    /// four lanes for no reason.
    pub const ACP_LANE_RESERVE_MB: u64 = 400;

    /// The `per_lane_reserve_mb` default for a runtime. `Auto` is sized
    /// as `Process`: callers resolve it first (`effective_runtime`), and
    /// the conservative figure is the right one if they do not.
    pub fn default_per_lane_reserve_mb(runtime: crate::LaneRuntime) -> u64 {
        match runtime {
            crate::LaneRuntime::Acp => Self::ACP_LANE_RESERVE_MB,
            crate::LaneRuntime::Process | crate::LaneRuntime::Auto => Self::PROCESS_LANE_RESERVE_MB,
        }
    }

    /// `default_per_lane_reserve_mb` for the lanes of a `pact run`.
    pub fn default_run_lane_reserve_mb(runtime: crate::LaneRuntime) -> u64 {
        match runtime {
            crate::LaneRuntime::Acp => Self::ACP_LANE_RESERVE_MB,
            crate::LaneRuntime::Process | crate::LaneRuntime::Auto => Self::RUN_PROCESS_LANE_RESERVE_MB,
        }
    }

    /// `settled_lane_mb` for the lanes of a `pact run`. Zero for ACP
    /// lanes, whose reserve holds nothing for the shared agent process.
    pub fn run_lane_settled_mb(runtime: crate::LaneRuntime) -> u64 {
        match runtime {
            crate::LaneRuntime::Process => Self::RUN_PROCESS_LANE_SETTLED_MB,
            crate::LaneRuntime::Acp | crate::LaneRuntime::Auto => 0,
        }
    }

    /// The default policy with the reserve sized for `runtime`.
    pub fn for_runtime(runtime: crate::LaneRuntime) -> Self {
        Self {
            max_concurrent: 2,
            min_free_mem_mb: 1500,
            stagger: Duration::from_millis(2000),
            per_lane_reserve_mb: Self::default_per_lane_reserve_mb(runtime),
            settled_lane_mb: 0,
        }
    }
}

/// What the pure decision function says to do right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmissionDecision {
    Admit,
    /// Every slot is taken; wait for a running agent to finish.
    WaitForSlot,
    /// A slot is free but the machine is short of memory; wait for it to
    /// come back rather than launch into paging. Zero admissions is a
    /// valid state.
    WaitForMemory,
}

/// The decision, kept pure so it can be unit-tested without a machine
/// behind it: `running` agents already admitted, `available_mb` of
/// memory right now. Memory already-running lanes are expected to grow
/// into (`per_lane_reserve_mb` each) is subtracted from what is
/// available before the floor is checked, so N lanes cannot all be
/// admitted against the same not-yet-consumed headroom (issue #320).
pub fn decide(running: usize, policy: &AdmissionPolicy, available_mb: u64) -> AdmissionDecision {
    decide_with_reserved(running, (running as u64).saturating_mul(policy.per_lane_reserve_mb), policy, available_mb)
}

fn decide_with_reserved(running: usize, reserved_mb: u64, policy: &AdmissionPolicy, available_mb: u64) -> AdmissionDecision {
    if running >= policy.max_concurrent.max(1) {
        AdmissionDecision::WaitForSlot
    } else if policy.min_free_mem_mb > 0 && available_mb.saturating_sub(reserved_mb) < policy.min_free_mem_mb {
        AdmissionDecision::WaitForMemory
    } else {
        AdmissionDecision::Admit
    }
}

/// What the running lanes still hold in reserve at `now`, given when each
/// was launched: the full reserve up to `SETTLE_AFTER`, then the reserve
/// less `settled_lane_mb`.
fn reserved_mb(launches: &[Instant], policy: &AdmissionPolicy, now: Instant) -> u64 {
    launches
        .iter()
        .map(|launched| {
            let settled = now.saturating_duration_since(*launched) >= SETTLE_AFTER;
            policy.per_lane_reserve_mb.saturating_sub(if settled { policy.settled_lane_mb } else { 0 })
        })
        .sum()
}

/// How many lanes `available_mb` holds at once under `policy`: the lanes
/// whose reserves fit above the memory floor, counted the way `decide`
/// will count them, so a plan sized this way is admitted in one go.
/// At least one, since `decide` admits the first lane whenever the floor
/// itself is met. A zero reserve or a zero floor means "unbounded by
/// memory", reported as `usize::MAX`.
pub fn lanes_that_fit(policy: &AdmissionPolicy, available_mb: u64) -> usize {
    if policy.per_lane_reserve_mb == 0 || policy.min_free_mem_mb == 0 {
        return usize::MAX;
    }
    let headroom = available_mb.saturating_sub(policy.min_free_mem_mb);
    // `decide` for lane n checks `available - n * reserve >= floor`, so
    // n lanes are admitted when (n - 1) reserves fit in the headroom.
    (headroom / policy.per_lane_reserve_mb).saturating_add(1).clamp(1, usize::MAX as u64) as usize
}

/// Fewest units `suggested_units` ever asks for: below two there is
/// nothing to run in parallel.
pub const MIN_AUTO_UNITS: usize = 2;
/// Most units `suggested_units` ever asks for. Past this the planner is
/// splitting single files and every lane re-reads the same task for a
/// smaller share of the work.
pub const MAX_AUTO_UNITS: usize = 16;

/// The unit count `pact run` asks the planner for when the user did not
/// say (issue #356): as many lanes as the machine holds by memory under
/// `policy`, capped by its logical cores (a lane's test run or build is
/// a process of its own), between `MIN_AUTO_UNITS` and `MAX_AUTO_UNITS`.
/// The slowest unit decides a run's wall-clock, so this errs towards
/// more, smaller units; admission still governs at launch time if the
/// machine has changed by then.
pub fn suggested_units(policy: &AdmissionPolicy, available_mb: u64, cores: usize) -> usize {
    lanes_that_fit(policy, available_mb).min(cores.max(1)).clamp(MIN_AUTO_UNITS, MAX_AUTO_UNITS)
}

struct State {
    /// When each running lane was launched.
    launches: Vec<Instant>,
    /// When the most recent admission became effective -- the next one
    /// may not happen before this plus the stagger. A reservation, not
    /// an observation: set when a slot is claimed, so two waiters that
    /// both see room still launch `stagger` apart.
    next_allowed: Instant,
    /// Numbered places still to be admitted; only the lowest may go.
    line: BTreeSet<usize>,
}

/// Shared by every task thread in one `spawn_many` batch.
pub struct Admission {
    policy: AdmissionPolicy,
    state: Mutex<State>,
    changed: Condvar,
}

/// How long after its launch a lane counts as settled. Measured lanes held
/// `RUN_PROCESS_LANE_SETTLED_MB` within 3 s (issue #485).
const SETTLE_AFTER: Duration = Duration::from_secs(10);
/// How often a waiter re-checks memory (a slot release wakes it sooner).
const RECHECK_INTERVAL: Duration = Duration::from_secs(5);
/// How often a waiter repeats its "still queued" message.
const REPORT_INTERVAL: Duration = Duration::from_secs(15);

impl Admission {
    pub fn new(policy: AdmissionPolicy) -> Self {
        Self::in_order(policy, 0)
    }

    /// `new` for a batch whose `lanes` launch in index order: the holder
    /// of `place(Some(i))` is admitted only once every lower place has
    /// been admitted or dropped (issue #482). Every index below `lanes`
    /// must be claimed with `place`, or the ones after it wait forever.
    pub fn in_order(policy: AdmissionPolicy, lanes: usize) -> Self {
        Self {
            policy,
            state: Mutex::new(State { launches: Vec::new(), next_allowed: Instant::now(), line: (0..lanes).collect() }),
            changed: Condvar::new(),
        }
    }

    pub fn policy(&self) -> &AdmissionPolicy {
        &self.policy
    }

    /// A caller's place in line: `Some(index)` in a batch made with
    /// `in_order`, `None` for no fixed order. Dropping it before it is
    /// admitted lets the places behind it go.
    pub fn place(&self, number: Option<usize>) -> Place<'_> {
        Place { admission: self, number }
    }

    fn leave_line(&self, number: usize) {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).line.remove(&number);
        self.changed.notify_all();
    }

    /// Blocks until this caller may launch, then returns a guard whose
    /// drop releases the slot. `on_wait` is told, at most every
    /// `REPORT_INTERVAL`, why the caller is still queued.
    pub fn acquire(&self, on_wait: impl FnMut(&str)) -> AdmissionGuard<'_> {
        self.acquire_unless(on_wait, || false).expect("a waiter that is never cancelled is admitted")
    }

    /// `acquire`, except that a caller still waiting when `cancelled`
    /// turns true leaves the line with `None` and no slot. `cancelled` is
    /// asked before each decision, so at least every `RECHECK_INTERVAL`.
    pub fn acquire_unless(&self, on_wait: impl FnMut(&str), cancelled: impl Fn() -> bool) -> Option<AdmissionGuard<'_>> {
        self.acquire_in_line(None, on_wait, cancelled)
    }

    fn acquire_in_line(&self, number: Option<usize>, mut on_wait: impl FnMut(&str), cancelled: impl Fn() -> bool) -> Option<AdmissionGuard<'_>> {
        let mut last_report: Option<Instant> = None;
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if cancelled() {
                return None;
            }
            if number.is_some_and(|number| state.line.first().is_some_and(|first| *first < number)) {
                if last_report.is_none_or(|t| t.elapsed() >= REPORT_INTERVAL) {
                    on_wait("queued: waiting for the lanes before this one to launch");
                    last_report = Some(Instant::now());
                }
                state = self.changed.wait_timeout(state, RECHECK_INTERVAL).unwrap_or_else(|poisoned| poisoned.into_inner()).0;
                continue;
            }
            let available_mb = available_memory_mb();
            let running = state.launches.len();
            let reserved = reserved_mb(&state.launches, &self.policy, Instant::now());
            match decide_with_reserved(running, reserved, &self.policy, available_mb) {
                AdmissionDecision::Admit => {
                    let now = Instant::now();
                    let due = state.next_allowed.max(now);
                    state.next_allowed = due + self.policy.stagger;
                    state.launches.push(due);
                    if let Some(number) = number {
                        state.line.remove(&number);
                    }
                    drop(state);
                    self.changed.notify_all();
                    if due > now {
                        std::thread::sleep(due - now);
                    }
                    return Some(AdmissionGuard { admission: self, launched: due });
                }
                decision => {
                    let message = match decision {
                        AdmissionDecision::WaitForSlot => format!(
                            "queued: {} of {} agent slots in use, waiting for one to finish",
                            running, self.policy.max_concurrent
                        ),
                        _ => {
                            if reserved > 0 {
                                format!(
                                    "queued: {available_mb} MB of memory available, minus {reserved} MB reserved for {} running agent(s) to grow into, \
                                     leaves {} MB; need {} MB before launching another agent",
                                    running,
                                    available_mb.saturating_sub(reserved),
                                    self.policy.min_free_mem_mb
                                )
                            } else {
                                format!(
                                    "queued: {available_mb} MB of memory available, need {} MB before launching another agent",
                                    self.policy.min_free_mem_mb
                                )
                            }
                        }
                    };
                    if last_report.is_none_or(|t| t.elapsed() >= REPORT_INTERVAL) {
                        on_wait(&message);
                        last_report = Some(Instant::now());
                    }
                    state = self
                        .changed
                        .wait_timeout(state, RECHECK_INTERVAL)
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .0;
                }
            }
        }
    }

    /// Wakes every waiter to decide again now, for a caller that has
    /// just changed what a waiter's `cancelled` check reads.
    pub fn recheck(&self) {
        self.changed.notify_all();
    }

    fn release(&self, launched: Instant) {
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(index) = state.launches.iter().position(|at| *at == launched) {
            state.launches.swap_remove(index);
        }
        drop(state);
        self.changed.notify_all();
    }
}

/// One caller's place in line, from `Admission::place`.
pub struct Place<'a> {
    admission: &'a Admission,
    number: Option<usize>,
}

impl<'a> Place<'a> {
    /// `Admission::acquire_unless`, at this place in line.
    pub fn acquire_unless(&self, on_wait: impl FnMut(&str), cancelled: impl Fn() -> bool) -> Option<AdmissionGuard<'a>> {
        self.admission.acquire_in_line(self.number, on_wait, cancelled)
    }
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        if let Some(number) = self.number {
            self.admission.leave_line(number);
        }
    }
}

/// A held admission slot; dropping it lets the next queued task launch.
pub struct AdmissionGuard<'a> {
    admission: &'a Admission,
    launched: Instant,
}

impl Drop for AdmissionGuard<'_> {
    fn drop(&mut self) {
        self.admission.release(self.launched);
    }
}

/// Memory available for new allocations right now, in MiB, per `sysinfo`.
pub fn available_memory_mb() -> u64 {
    let mut system = sysinfo::System::new();
    system.refresh_memory();
    system.available_memory() / (1024 * 1024)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn policy(max: usize, floor: u64) -> AdmissionPolicy {
        AdmissionPolicy { max_concurrent: max, min_free_mem_mb: floor, stagger: Duration::ZERO, per_lane_reserve_mb: 0, settled_lane_mb: 0 }
    }

    fn policy_with_reserve(max: usize, floor: u64, reserve: u64) -> AdmissionPolicy {
        AdmissionPolicy { max_concurrent: max, min_free_mem_mb: floor, stagger: Duration::ZERO, per_lane_reserve_mb: reserve, settled_lane_mb: 0 }
    }

    /// Issue #332: the reserve is about what a lane still grows into. A
    /// process lane grows by a whole agent plus its test run; an ACP lane
    /// shares the agent and grows by its test run only. Replaying arm Q
    /// (8 lanes, 5.7 GB free at launch, 500 MB floor): the process
    /// default admits 5 and queues 3, the ACP default admits all 8,
    /// which is what the machine measurably had room for (3.3 GB still
    /// free at the batch's peak).
    #[test]
    fn the_default_reserve_depends_on_the_lane_runtime_and_the_acp_one_admits_arm_q() {
        assert_eq!(AdmissionPolicy::default().per_lane_reserve_mb, AdmissionPolicy::PROCESS_LANE_RESERVE_MB);
        assert_eq!(AdmissionPolicy::for_runtime(crate::LaneRuntime::Acp).per_lane_reserve_mb, AdmissionPolicy::ACP_LANE_RESERVE_MB);

        let free_at_launch = 5700;
        let process = AdmissionPolicy { max_concurrent: 8, min_free_mem_mb: 500, ..AdmissionPolicy::for_runtime(crate::LaneRuntime::Process) };
        let acp = AdmissionPolicy { max_concurrent: 8, min_free_mem_mb: 500, ..AdmissionPolicy::for_runtime(crate::LaneRuntime::Acp) };
        let admitted = |p: &AdmissionPolicy| (0..8).take_while(|running| decide(*running, p, free_at_launch) == AdmissionDecision::Admit).count();
        assert_eq!(admitted(&process), 5, "process lanes: 5700 - 5 x 1200 < 500 queues the 6th");
        assert_eq!(admitted(&acp), 8, "every ACP lane fits: 5700 - 7 x 400 = 2900 >= 500");
    }

    /// Issue #320, the measured case: 8 lanes admitted against ~5 GB free
    /// because each decision read the same instantaneous number; they then
    /// grew together and drove the machine to 112 MB free. With a
    /// per-lane reserve, the Nth decision sees what the first N-1 lanes
    /// will consume and stops admitting while real headroom remains.
    #[test]
    fn decide_reserves_memory_for_lanes_already_running_so_they_cannot_all_be_admitted_against_the_same_headroom() {
        let p = policy_with_reserve(8, 500, 1200);
        let available = 5000;
        // 0 running: 5000 free -> admit. 1 running: 5000-1200=3800 -> admit.
        // 2: 2600 admit. 3: 1400 admit. 4: 200 < 500 -> wait.
        assert_eq!(decide(0, &p, available), AdmissionDecision::Admit);
        assert_eq!(decide(3, &p, available), AdmissionDecision::Admit);
        assert_eq!(decide(4, &p, available), AdmissionDecision::WaitForMemory, "the 5th lane must wait: 4 x 1200 reserved leaves 200 MB");
        assert_eq!(decide(7, &p, available), AdmissionDecision::WaitForMemory);
    }

    /// Issue #485, the measured case: three lanes were running, 2555 MB
    /// was available, and the fourth waited about 95 s for one to end.
    #[test]
    fn a_settled_lane_is_reserved_only_what_it_has_not_claimed() {
        let p = AdmissionPolicy {
            settled_lane_mb: AdmissionPolicy::RUN_PROCESS_LANE_SETTLED_MB,
            ..policy_with_reserve(4, 1500, AdmissionPolicy::RUN_PROCESS_LANE_RESERVE_MB)
        };
        let launched = Instant::now();
        let launches = [launched; 3];
        let decide_at = |now| decide_with_reserved(launches.len(), reserved_mb(&launches, &p, now), &p, 2555);

        assert_eq!(reserved_mb(&launches, &p, launched), 1350);
        assert_eq!(decide_at(launched), AdmissionDecision::WaitForMemory, "lanes that start together keep the full reserve");
        assert_eq!(reserved_mb(&launches, &p, launched + SETTLE_AFTER), 810);
        assert_eq!(decide_at(launched + SETTLE_AFTER), AdmissionDecision::Admit);
        let unsettled = AdmissionPolicy { settled_lane_mb: 0, ..p };
        assert_eq!(reserved_mb(&launches, &unsettled, launched + SETTLE_AFTER), 1350);
        let small = AdmissionPolicy { per_lane_reserve_mb: 100, ..p };
        assert_eq!(reserved_mb(&launches, &small, launched + SETTLE_AFTER), 0);
    }

    #[test]
    fn decide_with_zero_reserve_is_the_pre_320_instantaneous_check() {
        let p = policy_with_reserve(8, 500, 0);
        for running in 0..8 {
            assert_eq!(decide(running, &p, 5000), AdmissionDecision::Admit, "running={running}");
        }
    }

    #[test]
    fn decide_reserve_still_admits_when_memory_is_genuinely_plentiful() {
        let p = policy_with_reserve(8, 1500, 1200);
        // 64 GB machine: 7 running reserve 8400, 60000 - 8400 = 51600 >> floor.
        assert_eq!(decide(7, &p, 60000), AdmissionDecision::Admit);
    }

    #[test]
    fn a_reserve_larger_than_the_available_memory_waits() {
        assert_eq!(decide(10, &policy_with_reserve(20, 500, 1200), 5000), AdmissionDecision::WaitForMemory);
    }

    /// Issue #356: the count `lanes_that_fit` returns is exactly the
    /// number of consecutive admissions `decide` grants against the same
    /// available figure, so a plan sized by it starts in one go.
    #[test]
    fn lanes_that_fit_agrees_with_decide_and_treats_zero_reserve_or_floor_as_unbounded() {
        for (floor, reserve, available) in [(500, 1200, 5000), (500, 400, 5700), (1500, 400, 5600), (500, 1200, 600), (500, 1200, 100)] {
            let p = policy_with_reserve(usize::MAX, floor, reserve);
            let admitted = (0..64).take_while(|running| decide(*running, &p, available) == AdmissionDecision::Admit).count();
            assert_eq!(lanes_that_fit(&p, available), admitted.max(1), "floor={floor} reserve={reserve} available={available}");
        }
        assert_eq!(lanes_that_fit(&policy_with_reserve(8, 500, 1200), 5000), 4);
        assert_eq!(lanes_that_fit(&policy_with_reserve(8, 500, 400), 5700), 14);
        assert_eq!(lanes_that_fit(&policy_with_reserve(8, 500, 0), 5000), usize::MAX);
        assert_eq!(lanes_that_fit(&policy_with_reserve(8, 0, 1200), 5000), usize::MAX);
    }

    /// Issue #356: memory-bound, then core-bound, then clamped to 2..16.
    #[test]
    fn suggested_units_is_memory_bound_core_bound_and_clamped() {
        let acp = policy_with_reserve(8, 500, 400);
        assert_eq!(suggested_units(&acp, 5700, 12), 12, "14 fit by memory, 12 cores cap it");
        assert_eq!(suggested_units(&acp, 5700, 32), 14, "memory is the bound on a wide machine");
        assert_eq!(suggested_units(&acp, 2000, 12), 4, "2000 - 500 = 1500 headroom holds 3 reserves: 4 lanes");
        assert_eq!(suggested_units(&acp, 300, 12), MIN_AUTO_UNITS, "a starved machine still gets two units");
        assert_eq!(suggested_units(&acp, 64_000, 64), MAX_AUTO_UNITS, "a huge machine stops at the cap");
        assert_eq!(suggested_units(&policy_with_reserve(8, 0, 0), 64_000, 4), 4, "no memory bound: cores decide");
        assert_eq!(suggested_units(&acp, 64_000, 0), MIN_AUTO_UNITS, "zero cores reported is treated as one, then clamped up");
    }

    /// Issue #480: 3082 MB free under the default 1500 MB floor held two
    /// process lanes at 1200 each; `run`'s reserve holds four.
    #[test]
    fn run_process_lanes_reserve_the_agent_and_not_its_checks() {
        let units = |reserve| suggested_units(&policy_with_reserve(usize::MAX, 1500, reserve), 3082, 12);
        assert_eq!(units(AdmissionPolicy::default_per_lane_reserve_mb(crate::LaneRuntime::Process)), 2);
        assert_eq!(units(AdmissionPolicy::default_run_lane_reserve_mb(crate::LaneRuntime::Process)), 4);
        assert_eq!(AdmissionPolicy::default_run_lane_reserve_mb(crate::LaneRuntime::Acp), AdmissionPolicy::ACP_LANE_RESERVE_MB);
    }

    #[test]
    fn decide_admits_when_a_slot_is_free_and_memory_is_above_the_floor() {
        assert_eq!(decide(0, &policy(2, 1500), 4000), AdmissionDecision::Admit);
        assert_eq!(decide(1, &policy(2, 1500), 1500), AdmissionDecision::Admit);
    }

    #[test]
    fn decide_waits_for_a_slot_before_it_even_looks_at_memory() {
        assert_eq!(decide(2, &policy(2, 1500), 8000), AdmissionDecision::WaitForSlot);
    }

    #[test]
    fn decide_waits_for_memory_below_the_floor_even_with_a_free_slot() {
        assert_eq!(decide(0, &policy(2, 1500), 600), AdmissionDecision::WaitForMemory);
    }

    #[test]
    fn decide_treats_a_zero_floor_as_no_memory_check() {
        assert_eq!(decide(0, &policy(2, 0), 0), AdmissionDecision::Admit);
    }

    #[test]
    fn decide_never_deadlocks_on_a_zero_cap() {
        // A cap of 0 would otherwise mean nothing ever runs; it is read as 1.
        assert_eq!(decide(0, &policy(0, 0), 0), AdmissionDecision::Admit);
        assert_eq!(decide(1, &policy(0, 0), 0), AdmissionDecision::WaitForSlot);
    }

    #[test]
    fn acquire_never_lets_more_than_max_concurrent_run_at_once() {
        let admission = Arc::new(Admission::new(policy(2, 0)));
        let running = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let handles: Vec<_> = (0..6)
            .map(|_| {
                let admission = Arc::clone(&admission);
                let running = Arc::clone(&running);
                let peak = Arc::clone(&peak);
                std::thread::spawn(move || {
                    let _slot = admission.acquire(|_| {});
                    let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(40));
                    running.fetch_sub(1, Ordering::SeqCst);
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(peak.load(Ordering::SeqCst), 2, "peak concurrency must equal the cap, not exceed it");
    }

    #[test]
    fn acquire_spaces_admissions_by_the_stagger() {
        let admission = Admission::new(AdmissionPolicy {
            max_concurrent: 4,
            min_free_mem_mb: 0,
            stagger: Duration::from_millis(120),
            per_lane_reserve_mb: 0,
            settled_lane_mb: 0,
        });
        let start = Instant::now();
        let _a = admission.acquire(|_| {});
        let _b = admission.acquire(|_| {});
        let _c = admission.acquire(|_| {});
        assert!(start.elapsed() >= Duration::from_millis(240), "three admissions need two stagger gaps, took {:?}", start.elapsed());
    }

    #[test]
    fn acquire_reports_why_it_is_waiting() {
        let admission = Admission::new(policy(1, 0));
        let held = admission.acquire(|_| {});
        let reasons = Arc::new(Mutex::new(Vec::new()));
        let reasons_for_thread = Arc::clone(&reasons);
        let admission_ref = &admission;
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let _slot = admission_ref.acquire(|msg| reasons_for_thread.lock().unwrap().push(msg.to_string()));
            });
            std::thread::sleep(Duration::from_millis(60));
            drop(held);
        });
        let reasons = reasons.lock().unwrap();
        assert!(reasons.iter().any(|r| r.contains("1 of 1 agent slots in use")), "got: {reasons:?}");
    }

    /// Issue #482: a lane that arrives early still waits for the lanes
    /// before it, and one that fails before launch does not hold up the
    /// rest.
    #[test]
    fn an_ordered_batch_launches_in_index_order_and_skips_a_dropped_place() {
        let admission = Admission::in_order(policy(4, 0), 3);
        let order = Mutex::new(Vec::new());
        let (first, second, third) = (admission.place(Some(0)), admission.place(Some(1)), admission.place(Some(2)));
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let _slot = third.acquire_unless(|_| {}, || false);
                order.lock().unwrap().push(2);
            });
            std::thread::sleep(Duration::from_millis(60));
            assert!(order.lock().unwrap().is_empty(), "the third lane must wait for the first two");
            let _slot = first.acquire_unless(|_| {}, || false);
            order.lock().unwrap().push(0);
            std::thread::sleep(Duration::from_millis(60));
            assert_eq!(*order.lock().unwrap(), [0], "the second lane has not launched yet");
            drop(second);
        });
        assert_eq!(*order.lock().unwrap(), [0, 2]);
    }

    #[test]
    fn acquire_unless_leaves_the_line_without_a_slot_when_cancelled() {
        let admission = Admission::new(policy(1, 0));
        let held = admission.acquire(|_| {});
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| admission.acquire_unless(|_| {}, || cancelled.load(std::sync::atomic::Ordering::SeqCst)).is_none());
            std::thread::sleep(Duration::from_millis(60));
            cancelled.store(true, std::sync::atomic::Ordering::SeqCst);
            admission.recheck();
            assert!(waiter.join().unwrap(), "a cancelled waiter must not be admitted");
        });
        assert_eq!(admission.state.lock().unwrap().launches.len(), 1, "only the held slot is counted");
        drop(held);
        assert!(admission.acquire_unless(|_| {}, || false).is_some());
    }
}
