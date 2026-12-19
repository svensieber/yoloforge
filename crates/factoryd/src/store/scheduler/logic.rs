//! Scheduler decisions without storage, clocks or services.
//! The Store supplies facts; this module owns the decision used in production.
use super::*;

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
}

/// The runner whose build slots would be least used with one more command;
/// with equal use the stronger one. Work thus spreads in proportion to the
/// machines, also once all of them are full.
pub(super) fn strongest(runners: impl IntoIterator<Item = (RunnerId, Hardware, usize)>) -> Option<RunnerId> {
    runners.into_iter().min_by(|(a_id, a_hardware, a_active), (b_id, b_hardware, b_active)| {
        let (a, b) = (a_hardware.power(), b_hardware.power());
        // (active + 1) / slots, compared exactly. Unknown hardware has no slots and ranks last.
        ((*a_active as u128 + 1) * u128::from(b.0)).cmp(&((*b_active as u128 + 1) * u128::from(a.0)))
            .then(b.cmp(&a)).then(a_active.cmp(b_active)).then(a_id.cmp(b_id))
    }).map(|(id, _, _)| id)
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
    fn stateless_runner_load_share_precedes_power_and_breaks_ties_stably() {
        let [first, second, weak] = [RunnerId::new(), RunnerId::new(), RunnerId::new()];
        let gib = 1024 * 1024 * 1024;
        let workstation = Hardware { cpus: 16, memory: 32 * gib };
        let remote = Hardware { cpus: 32, memory: 4 * gib };
        assert_eq!(strongest([(weak, remote, 0), (first, workstation, 7)]), Some(first));
        // 2 GiB per CPU leave the remote two slots, an eighth of the workstation's:
        // it takes the next command once the workstation is half used,
        // and overload still spreads eight to one.
        assert_eq!(strongest([(weak, remote, 0), (first, workstation, 8)]), Some(weak));
        assert_eq!(strongest([(weak, remote, 0), (first, workstation, 15)]), Some(weak));
        assert_eq!(strongest([(weak, remote, 3), (first, workstation, 20)]), Some(first));
        assert_eq!(strongest([(weak, remote, 3), (first, workstation, 32)]), Some(weak));
        assert_eq!(strongest([(first, workstation, 3), (second, workstation, 1)]), Some(second));
        assert_eq!(strongest([(second, workstation, 1), (first, workstation, 1)]), Some(first.min(second)));
        // A runner that has not reported its hardware yet takes work only when alone or least loaded among its kind.
        let unknown = Hardware::default();
        assert_eq!(strongest([(weak, unknown, 0), (first, workstation, 40)]), Some(first));
        assert_eq!(strongest([(first, unknown, 2), (second, unknown, 1)]), Some(second));
        // The MCP/source filter supplies only compatible candidates, irrespective of power.
        assert_eq!(strongest([(weak, remote, 0)]), Some(weak));
        assert_eq!(strongest([]), None);
    }

    // Independent decision tables, not copies of the implementation predicates.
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
