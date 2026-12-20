//! Scheduler decisions without storage, clocks or services.
//! The Store supplies facts; this module owns the decision used in production.
use super::*;

/// Reevaluate transient waits before attempting runner/source selection.
/// Concrete errors and queued modes with their own continuation context survive.
pub(super) fn capacity_wait(status: TicketState) -> bool {
    matches!(status, TicketState::Backlog | TicketState::Ready | TicketState::WaitingCapacity
        | TicketState::WaitingSource | TicketState::WaitingSynchronization | TicketState::WaitingRunner)
}

#[derive(Clone, Copy, Default)]
pub(super) struct Hardware {
    pub cpus: u32,
    pub memory: u64,
}

impl Hardware {
    fn power(self) -> (u64, u64, u32) {
        // Approximate build capacity: allow about 2 GiB per logical CPU.
        // Unlike CPU utilization or free RAM, this score does not fluctuate with load.
        let memory_slots = (self.memory / (2 * 1024 * 1024 * 1024)).max(1);
        let cpu_slots = if self.cpus == 0 { u64::from(self.memory > 0) } else { u64::from(self.cpus) };
        (cpu_slots.min(memory_slots), self.memory, self.cpus)
    }

    /// Unknown hardware has no slot to count on, so it never counts as free.
    fn has_free_slot(self, active: usize) -> bool {
        (active as u64) < self.power().0
    }
}

/// CPU is a bounded, continuous penalty, not an eligibility gate: up to +50%
/// on proportional command occupancy at 100% host CPU. Keep full weight for
/// 10s, then fade linearly to zero at 30s to avoid a stale-sample cliff.
/// Missing, invalid and future samples are neutral. No running work is moved.
/// Units are 0.001 percentage points, making the comparison integer-only.
pub(super) fn cpu_pressure(percent: Option<f64>, captured_ms: Option<u64>, now: u64) -> u64 {
    let Some((percent, age)) = percent.zip(captured_ms.and_then(|ms| now.checked_sub(ms))) else { return 0; };
    if !percent.is_finite() || !(0.0..=100.0).contains(&percent) { return 0; }
    let weight = 30_000u64.saturating_sub(age).min(20_000);
    ((percent * 1000.0).round() as u64) * weight / 20_000
}

/// PR #17: choose the lowest projected (active + 1) / hardware slots across
/// all projects, including overload. CPU scales that score by 1..1.5.
/// Equal scores prefer hardware power, then command count and stable ID.
pub(super) fn strongest(runners: impl IntoIterator<Item = (RunnerId, Hardware, usize, u64)>) -> Option<RunnerId> {
    runners.into_iter().min_by(|(a_id, a_hardware, a_active, a_cpu), (b_id, b_hardware, b_active, b_cpu)| {
        let (a, b) = (a_hardware.power(), b_hardware.power());
        ((*a_active as u128 + 1) * u128::from(b.0) * u128::from(200_000 + (*a_cpu).min(100_000)))
            .cmp(&((*b_active as u128 + 1) * u128::from(a.0) * u128::from(200_000 + (*b_cpu).min(100_000))))
            .then(b.cmp(&a)).then(a_active.cmp(b_active)).then(a_id.cmp(b_id))
    }).map(|(id, _, _, _)| id)
}

/// Like `strongest`, but first among the runners with a free slot that lack the
/// fewest MCPs the Intent needs. MCPs are optional tools: without such a runner
/// the load alone decides, and the Intent starts without them.
pub(super) fn strongest_with_mcps(runners: Vec<(RunnerId, Hardware, usize, u64)>, missing: &BTreeMap<RunnerId, usize>) -> Option<RunnerId> {
    let lacks = |id: &RunnerId| missing.get(id).copied().unwrap_or(0);
    let most = runners.iter().map(|(id, ..)| lacks(id)).max()?;
    let free = |(_, hardware, active, _): &&(RunnerId, Hardware, usize, u64)| hardware.has_free_slot(*active);
    let fewest = runners.iter().filter(free).map(|(id, ..)| lacks(id)).min().unwrap_or(most);
    if fewest == most { return strongest(runners); }
    strongest(runners.iter().filter(free).filter(|(id, ..)| lacks(id) == fewest).copied())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RestartDisposition {
    Safe,
    FencePending,
    Reject,
}

pub(super) struct RestartFacts {
    pub kind: CommandKind,
    pub state: CommandState,
    pub baseline: bool,
    pub stopped: bool,
    pub current_execution: bool,
    pub reboot_stopped: bool,
    pub runtime_bound: bool,
}

pub(super) fn restart_disposition(facts: RestartFacts) -> RestartDisposition {
    if facts.baseline || facts.stopped
        || (facts.kind == CommandKind::PrepareWorkspace
            && matches!(facts.state, CommandState::Succeeded | CommandState::Failed))
    {
        return RestartDisposition::Safe;
    }
    if facts.current_execution
        && (facts.kind == CommandKind::RunAgent
            || facts.kind == CommandKind::PrepareWorkspace && facts.state == CommandState::Pending)
        && matches!(facts.state, CommandState::Pending | CommandState::Accepted)
        && (facts.state == CommandState::Pending || facts.reboot_stopped)
        && !facts.runtime_bound
    {
        RestartDisposition::FencePending
    } else {
        RestartDisposition::Reject
    }
}

pub(super) fn offline_restart_eligible(draft: bool, assigned: bool, status: TicketState) -> bool {
    !draft && assigned
        && matches!(status.lifecycle(), TicketState::InProgress | TicketState::RecoveryQueued)
}

pub(super) fn repository_source_available(
    repository: &str,
    explicit_path: bool,
    registration: Option<(bool, bool)>,
    setup_owner_matches: bool,
) -> bool {
    if !super::is_local_repository(repository) || explicit_path {
        return true;
    }
    match registration {
        Some((local_source, server_runner)) => local_source && !server_runner,
        None => setup_owner_matches,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stateless_full_implementer_capacity_replaces_previous_transient_waits() {
        for status in [TicketState::Backlog, TicketState::Ready, TicketState::WaitingCapacity,
            TicketState::WaitingSource, TicketState::WaitingSynchronization, TicketState::WaitingRunner] {
            assert!(capacity_wait(status), "{status:?}");
        }
        for status in [TicketState::SourceGitConflict, TicketState::SourceUnavailable,
            TicketState::RunnerUnavailable, TicketState::ModelProblem, TicketState::TokenLimit,
            TicketState::DiscussionQueued, TicketState::ImplementationQueued,
            TicketState::ReworkQueued, TicketState::InProgress, TicketState::Draft, TicketState::Done] {
            assert!(!capacity_wait(status), "{status:?}");
        }
    }

    #[test]
    fn stateless_runner_load_share_precedes_power_and_breaks_ties_stably() {
        let [first, second, weak] = [RunnerId::new(), RunnerId::new(), RunnerId::new()];
        let gib = 1024 * 1024 * 1024;
        let workstation = Hardware { cpus: 16, memory: 32 * gib };
        let remote = Hardware { cpus: 32, memory: 4 * gib };
        assert_eq!(strongest([(weak, remote, 0, 0), (first, workstation, 7, 0)]), Some(first));
        assert_eq!(strongest([(weak, remote, 0, 0), (first, workstation, 8, 0)]), Some(weak));
        assert_eq!(strongest([(weak, remote, 0, 0), (first, workstation, 15, 0)]), Some(weak));
        assert_eq!(strongest([(weak, remote, 3, 0), (first, workstation, 20, 0)]), Some(first));
        assert_eq!(strongest([(weak, remote, 3, 0), (first, workstation, 32, 0)]), Some(weak));
        assert_eq!(strongest([(first, workstation, 3, 0), (second, workstation, 1, 0)]), Some(second));
        assert_eq!(strongest([(second, workstation, 1, 0), (first, workstation, 1, 0)]), Some(first.min(second)));
        let unknown = Hardware::default();
        assert_eq!(strongest([(weak, unknown, 0, 0), (first, workstation, 40, 0)]), Some(first));
        assert_eq!(strongest([(first, unknown, 2, 0), (second, unknown, 1, 0)]), Some(second));
        // The MCP/source filter supplies only compatible candidates, irrespective of power.
        assert_eq!(strongest([(weak, remote, 0, 100_000)]), Some(weak));
        assert_eq!(strongest([]), None);
    }

    #[test]
    fn stateless_needed_mcps_prefer_a_runner_only_while_it_has_a_free_slot() {
        let [blender, idle, other] = [RunnerId::new(), RunnerId::new(), RunnerId::new()];
        let four = Hardware { cpus: 4, memory: 8 * 1024 * 1024 * 1024 };
        let missing = |pairs: &[(RunnerId, usize)]| pairs.iter().copied().collect::<BTreeMap<_, _>>();
        let choose = |blender_active, idle_active, missing: &BTreeMap<_, _>|
            strongest_with_mcps(vec![(blender, four, blender_active, 0), (idle, four, idle_active, 0)], missing);
        let only_blender = missing(&[(blender, 0), (idle, 1)]);
        assert_eq!(choose(3, 0, &only_blender), Some(blender));
        // Full: the load decides as without MCPs, also when every runner is full.
        assert_eq!(choose(4, 0, &only_blender), Some(idle));
        assert_eq!(choose(9, 5, &only_blender), Some(idle));
        assert_eq!(choose(5, 9, &only_blender), Some(blender));
        // No difference in MCPs, or none needed: exactly the choice by load.
        assert_eq!(choose(3, 0, &BTreeMap::new()), Some(idle));
        assert_eq!(choose(3, 0, &missing(&[(blender, 1), (idle, 1)])), Some(idle));
        // Partly equipped runners come before those that lack more.
        let ranked = missing(&[(blender, 0), (other, 1), (idle, 2)]);
        let three = |blender_active| vec![(blender, four, blender_active, 0), (other, four, 3, 0), (idle, four, 0, 0)];
        assert_eq!(strongest_with_mcps(three(0), &ranked), Some(blender));
        assert_eq!(strongest_with_mcps(three(4), &ranked), Some(other));
        // Unknown hardware is never preferred for its MCPs, but like a runner without them never excluded.
        assert_eq!(strongest_with_mcps(vec![(blender, Hardware::default(), 0, 0), (idle, four, 0, 0)], &only_blender), Some(idle));
        assert_eq!(strongest_with_mcps(vec![(blender, Hardware::default(), 7, 0)], &only_blender), Some(blender));
        assert_eq!(strongest_with_mcps(vec![(idle, four, 9, 0)], &only_blender), Some(idle));
        assert_eq!(strongest_with_mcps(vec![], &only_blender), None);
    }

    // Independent decision tables, not copies of the implementation predicates.
    #[test]
    fn stateless_runner_cpu_changes_proportional_selection_not_just_ties() {
        let [busy, idle] = [RunnerId::new(), RunnerId::new()];
        let hardware = Hardware { cpus: 8, memory: 16 * 1024 * 1024 * 1024 };
        let pressure = |percent| cpu_pressure(Some(percent), Some(100_000), 100_000);
        for (high, low) in [(100.0, 0.0), (80.0, 20.0), (50.0, 49.0)] {
            let candidates = [(busy, hardware, 3, pressure(high)), (idle, hardware, 3, pressure(low))];
            assert_eq!(strongest(candidates), Some(idle));
            assert_eq!(strongest(candidates.into_iter().rev()), Some(idle));
        }
        // Fewer commands alone would prefer busy; external CPU reverses it.
        assert_eq!(strongest([(busy, hardware, 3, 0), (idle, hardware, 4, 0)]), Some(busy));
        assert_eq!(strongest([(busy, hardware, 3, pressure(100.0)), (idle, hardware, 4, pressure(0.0))]), Some(idle));
        // Hardware capacity still matters, even at full CPU.
        let small = Hardware { cpus: 2, memory: hardware.memory };
        assert_eq!(strongest([(busy, hardware, 0, pressure(100.0)), (idle, small, 0, 0)]), Some(busy));
        // CPU is never a hard exclusion or a reason to block automatic work.
        assert_eq!(strongest([(busy, hardware, 100, pressure(100.0))]), Some(busy));
    }

    #[test]
    fn stateless_runner_cpu_sample_freshness_and_invalid_values_are_neutral() {
        let now = 100_000;
        for (age, expected) in [(0, 80_000), (10_000, 80_000), (20_000, 40_000),
            (29_999, 4), (30_000, 0), (90_000, 0)] {
            assert_eq!(cpu_pressure(Some(80.0), Some(now-age), now), expected);
        }
        for value in [None, Some(f64::NAN), Some(f64::INFINITY), Some(-1.0), Some(100.1)] {
            assert_eq!(cpu_pressure(value, Some(now), now), 0);
        }
        assert_eq!(cpu_pressure(Some(80.0), None, now), 0);
        assert_eq!(cpu_pressure(Some(80.0), Some(now+1), now), 0);
        let [first, second] = [RunnerId::new(), RunnerId::new()];
        let hardware = Hardware { cpus: 8, memory: 16 * 1024 * 1024 * 1024 };
        assert_eq!(strongest([(first, hardware, 4, cpu_pressure(None, Some(now), now)),
            (second, hardware, 2, cpu_pressure(Some(100.0), Some(1), now))]), Some(second));
    }

    #[test]
    fn stateless_runner_shared_projects_preserve_eight_to_one_distribution_without_cpu() {
        let [large, small] = [RunnerId::new(), RunnerId::new()];
        let large_hardware = Hardware { cpus: 16, memory: 32 * 1024 * 1024 * 1024 };
        let small_hardware = Hardware { cpus: 32, memory: 4 * 1024 * 1024 * 1024 };
        let live = BTreeMap::from([(large, (large_hardware, true, 0)), (small, (small_hardware, true, 0))]);
        let mut counts = BTreeMap::new();
        // Three projects successively submit 30 commands. The production selector
        // receives the same global occupancy, never a per-project reset.
        for _project in 0..3 {
            for _command in 0..30 {
                let selected = strongest_runner(vec![large, small], &live, &counts).unwrap();
                *counts.entry(selected).or_default() += 1;
            }
        }
        assert_eq!(counts[&large], 80);
        assert_eq!(counts[&small], 10);
        // Existing eligibility filters remain authoritative despite CPU/capacity.
        assert_eq!(strongest_runner(vec![small], &live, &counts), Some(small));
        assert_eq!(strongest_runner(vec![], &live, &counts), None);
    }

    #[test]
    fn stateless_restart_fences_every_command_state_and_runtime_combination() {
        for kind in [CommandKind::RunAgent, CommandKind::PrepareWorkspace, CommandKind::Checkpoint] {
            for state in [CommandState::Pending, CommandState::Accepted, CommandState::Succeeded,
                          CommandState::Failed] {
                for current_execution in [false, true] {
                    for reboot_stopped in [false, true] {
                        for runtime_bound in [false, true] {
                            let expected = match (kind, state, current_execution, reboot_stopped, runtime_bound) {
                                (CommandKind::PrepareWorkspace, CommandState::Succeeded | CommandState::Failed, ..) =>
                                    RestartDisposition::Safe,
                                (CommandKind::RunAgent | CommandKind::PrepareWorkspace, CommandState::Pending, true, _, false) |
                                (CommandKind::RunAgent, CommandState::Accepted, true, true, false) =>
                                    RestartDisposition::FencePending,
                                _ => RestartDisposition::Reject,
                            };
                            assert_eq!(restart_disposition(RestartFacts {
                                kind, state, baseline: false, stopped: false, current_execution,
                                reboot_stopped, runtime_bound,
                            }), expected, "{kind:?} {state:?} current={current_execution} reboot={reboot_stopped} bound={runtime_bound}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn stateless_verified_baselines_and_stopped_commands_need_no_pending_fence() {
        for (baseline, stopped) in [(true, false), (false, true), (true, true)] {
            assert_eq!(restart_disposition(RestartFacts {
                kind: CommandKind::RunAgent, state: CommandState::Failed,
                baseline, stopped, current_execution: false,
                reboot_stopped: false, runtime_bound: true,
            }), RestartDisposition::Safe);
        }
    }

    #[test]
    fn stateless_offline_restart_requires_assigned_active_work_not_drafts_or_finished_work() {
        for (status, active) in [
            (TicketState::Backlog, false), (TicketState::Ready, false),
            (TicketState::InProgress, true), (TicketState::RecoveryQueued, true),
            (TicketState::Done, false), (TicketState::Cancelled, false),
        ] {
            for draft in [false, true] {
                for assigned in [false, true] {
                    assert_eq!(offline_restart_eligible(draft, assigned, status),
                        active && !draft && assigned, "{status:?} draft={draft} assigned={assigned}");
                }
            }
        }
    }

    #[test]
    fn stateless_remote_runners_cannot_inherit_another_hosts_checkout() {
        for repository in ["/desktop/repo", r"C:\desktop\repo", "D:/desktop/repo", r"\\host\share\repo"] {
            for (registration, owner, expected) in [
                (Some((true, false)), false, true),
                (Some((false, false)), true, false),
                (Some((true, true)), true, false),
                (Some((false, true)), true, false),
                (None, false, false), (None, true, true),
            ] {
                assert_eq!(repository_source_available(repository, false, registration, owner),
                    expected, "{repository} {registration:?} owner={owner}");
                assert!(repository_source_available(repository, true, registration, owner));
            }
        }
        for repository in ["https://example.org/repo.git", "git@example.org:repo.git"] {
            assert!(repository_source_available(repository, false, Some((false, true)), false));
        }
    }
}
