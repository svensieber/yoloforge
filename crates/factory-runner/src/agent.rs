//! Persist intent before external writes. Reconcile delivery with immutable native IDs.
use crate::{
    journal::{Journal, Record},
    Args,
};
use anyhow::{ensure, Context, Result};
use factory_core::*;
use factory_opencode::OpenCodeClient;
use factory_protocol::client::FactoryClient;
use factory_protocol::directs::allows_failed_predecessor;
use factory_protocol::{queued_prompt_message_id, ObserveAgent, QueuedSessionPrompt, SessionPromptQueuePoll, SessionPromptSteeringPoll,
    PromptDelivery, PromptDeliveryState, PromptDeliveryPoll};
use serde::{Deserialize, Serialize};

#[cfg(test)]
#[path = "agent/session_interrupt_tests.rs"]
mod session_interrupt_tests;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Execution {
    /// Ephemeral operation telemetry. Durable execution identity remains in
    /// the journal; the Factory stores the most recent reported operation.
    #[serde(skip)]
    pub(crate) recovery: Option<factory_protocol::AgentRecoveryAction>,
    #[serde(default)]
    pub(crate) model: Option<(String, String)>,
    #[serde(default)]
    pub(crate) runtime: Option<crate::containment::Identity>,
    pub(crate) workspace: Workspace,
    pub(crate) endpoint: String,
    pub(crate) session_attempted: bool,
    pub(crate) prompt_attempted: bool,
    #[serde(default)]
    pub(crate) interrupt_attempted: bool,
    #[serde(default)]
    pub(crate) previous_assistant: Option<String>,
    // Durable registration backoff only, not MCP transport-readiness polling.
    #[serde(default)]
    pub(crate) mcp_retry_after_ms: u64,
    // Legacy journal value; runtime integrations are registered at submission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) remote_mcp_registration: Option<RegistrationId>,
    #[serde(default)]
    pub(crate) idle_without_result_since_ms: Option<u64>,
    /// Historical observation evidence, preserving presence and exact digest case.
    #[serde(default, rename = "idle_result_fingerprint",
        skip_serializing_if = "LegacyIdleResultFingerprint::is_absent")]
    pub(crate) legacy_idle_result_fingerprint: LegacyIdleResultFingerprint,
    #[serde(default)]
    pub(crate) queued_prompt: Option<(u64, RequestId)>,
    #[serde(default)]
    pub(crate) queued_input_prompt: Option<(RequestId, String)>,
    /// Exact enriched text is durable before sending; old executions retain legacy receipts.
    #[serde(default)]
    pub(crate) input_prompt: Option<String>,
    #[serde(default)]
    pub(crate) input_batches: std::collections::BTreeMap<String, Vec<PromptFile>>,
    #[serde(default)]
    pub(crate) inputs_cleaned: bool,
    #[serde(default)]
    pub(crate) input_cleanup_after_ms: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum LegacyIdleResultFingerprint {
    #[default]
    Absent,
    Null,
    Digest(String),
}
impl LegacyIdleResultFingerprint {
    pub(crate) fn is_absent(&self) -> bool { matches!(self, Self::Absent) }
    pub(crate) fn digest(&self) -> Option<&str> {
        match self { Self::Digest(value) => Some(value), _ => None }
    }
}
impl Serialize for LegacyIdleResultFingerprint {
    fn serialize<S: serde::Serializer>(&self, s:S) -> Result<S::Ok,S::Error> {
        match self { Self::Digest(value) => s.serialize_str(value), _ => s.serialize_unit() }
    }
}
impl<'de> Deserialize<'de> for LegacyIdleResultFingerprint {
    fn deserialize<D: serde::Deserializer<'de>>(d:D) -> Result<Self,D::Error> {
        struct FingerprintVisitor;
        impl<'de> serde::de::Visitor<'de> for FingerprintVisitor {
            type Value = LegacyIdleResultFingerprint;
            fn expecting(&self, f:&mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("agent.idle_result_fingerprint null or exactly 64 ASCII hex characters; add a lossless typed adapter before retrying other shapes")
            }
            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value,E> {
                Ok(LegacyIdleResultFingerprint::Null)
            }
            fn visit_str<E: serde::de::Error>(self, value:&str) -> Result<Self::Value,E> {
                if value.len()==64 && value.bytes().all(|b|b.is_ascii_hexdigit()) {
                    Ok(LegacyIdleResultFingerprint::Digest(value.into()))
                } else {
                    Err(E::custom("agent.idle_result_fingerprint requires exactly 64 ASCII hex characters; add a lossless typed adapter before retrying"))
                }
            }
        }
        d.deserialize_any(FingerprintVisitor)
    }
}

impl Execution {
    pub(crate) fn matches_session_directory(&self, command: &RunnerCommand, session: &serde_json::Value) -> bool {
        let Some(directory) = session["location"]["directory"].as_str() else { return false; };
        if directory == self.workspace.path { return true; }
        command.agent_spec.as_ref().is_some_and(|spec| factory_protocol::directs::is_manual_role(&spec.role))
            && same_checkout_path(directory, &self.workspace.path)
    }
}

fn same_checkout_path(a: &str, b: &str) -> bool {
    use std::path::Path;
    let (a, b) = (Path::new(a), Path::new(b));
    a.is_absolute() && b.is_absolute()
        && a.canonicalize().ok().zip(b.canonicalize().ok()).is_some_and(|(a, b)| a == b)
}

#[test]
fn release_session_directory_accepts_equivalent_absolute_paths_only() {
    let checkout = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let path = checkout.path().to_str().unwrap();
    let alias = checkout.path().join(".");
    assert!(same_checkout_path(path, alias.to_str().unwrap()));
    assert!(!same_checkout_path(path, other.path().to_str().unwrap()));
    assert!(!same_checkout_path(path, "."));
    assert!(!same_checkout_path(path, checkout.path().join("missing").to_str().unwrap()));
}

fn queues_followups(command: &RunnerCommand) -> bool {
    implementer_needs_review_snapshot(command) || command.agent_spec.as_ref().is_some_and(|spec| spec.manual_turn || spec.discussion
        || factory_protocol::directs::is_manual_role(&spec.role))
}

async fn poll_followup(
    factory: &FactoryClient, registration: RegistrationId, record: &Record, seal: bool,
) -> Result<Option<QueuedSessionPrompt>> {
    let command = &record.command;
    if !queues_followups(command) {
        return Ok(None);
    }
    Ok(factory.poll_session_prompt_queue(command.runner_id, registration, command.id, &SessionPromptQueuePoll {
        ownership_epoch: command.ownership_epoch,
        after: record.agent.as_ref().and_then(|e| e.queued_prompt).map_or(0, |(sequence, _)| sequence),
        seal,
    }).await?)
}

pub(crate) async fn seal_followups(factory: &FactoryClient, registration: RegistrationId, record: &Record) -> Result<bool> {
    Ok(poll_followup(factory, registration, record, true).await?.is_none())
}

async fn deliver_followup(client: &OpenCodeClient, session: &str, next: &QueuedSessionPrompt, prompt: &str) -> Result<()> {
    let input = &next.input;
    let id = queued_prompt_message_id(input.request_id);
    // A receipt may have been lost after OpenCode took custody of the prompt.
    // Reconcile both native projections before retrying the same message ID.
    let inbox = client.session_items(session, "inbox").await?;
    let pending = inbox.as_array().unwrap().iter().find(|item| item["id"] == id);
    let message = if pending.is_none() { client.message(session, &id).await? } else { None };
    let payload = if let Some(item) = pending {
        ensure!(item["type"] == "user" && matches!(item["delivery"].as_str(),Some("queue"|"steer")), "OpenCode inbox delivery differs");
        Some(&item["payload"])
    } else if let Some(message) = &message {
        ensure!(message["type"] == "user", "OpenCode message type differs");
        Some(message)
    } else {
        None
    };
    if let Some(payload) = payload {
        ensure!((payload["text"] == prompt || payload["text"] == input.prompt)
            && (input.images.is_empty() || payload["metadata"]["factory_images"] == image_digest(&input.images))
            && (input.files.is_empty() || payload["metadata"]["factory_files"] == files_digest(&input.files)),
            "Queued OpenCode prompt differs");
    } else {
        // A normal follow-up starts after the current turn, not between its model calls.
        client.prompt_with_materialized_files(session, &id, prompt, &input.images, &input.files, true).await?;
    }
    Ok(())
}

async fn steer_followup(client: &OpenCodeClient, session: &str, request: RequestId) -> Result<()> {
    let id = queued_prompt_message_id(request);
    let inbox = client.session_items(session, "inbox").await?;
    if let Some(item) = inbox.as_array().unwrap().iter().find(|item| item["id"] == id) {
        ensure!(item["type"] == "user", "OpenCode inbox item is not a user prompt");
        if item["delivery"] == "steer" {
            return Ok(()); // A previous PATCH succeeded but its receipt was lost.
        }
        ensure!(item["delivery"] == "queue", "OpenCode inbox delivery differs");
        // Native steering wakes execution and is consumed at the next model
        // boundary. Never hard-interrupt the model or an in-flight tool here.
        if client.steer_inbox_prompt(session, &id).await? {
            return Ok(());
        }
    }
    // The queued item can be delivered normally just before the PATCH.
    ensure!(client.message(session, &id).await?.is_some_and(|item| item["type"] == "user"),
        "OpenCode steering not confirmed; the original prompt remains queued");
    Ok(())
}

// Queue admission is not execution. OpenCode can stop with queued input still
// in its durable inbox (including across either process restarting). Only wake
// an idle session, and only its oldest Factory user item; never interrupt a turn.
async fn resume_followups(client: &OpenCodeClient, session: &str, waiting: usize) -> Result<bool> {
    client.resume_interactive_inbox(session, waiting,
        |id| id.starts_with("msg_factory_queue_")).await
}

async fn process_steering(
    factory: &FactoryClient, registration: RegistrationId, record: &Record,
    client: &OpenCodeClient, session: &str,
) -> bool {
    let Some((after, _)) = record.agent.as_ref().and_then(|e| e.queued_prompt) else { return true };
    let command = &record.command;
    let delivery: Result<bool> = async {
        let poll = PromptDeliveryPoll { ownership_epoch: command.ownership_epoch, after, observations: Vec::new() };
        let states = factory.poll_prompt_delivery(command.runner_id,registration,command.id,&poll).await?;
        let mut observations=Vec::new();
        for mut state in states.iter().filter(|s|s.sequence<=after && !matches!(s.actual.as_str(),"delivered"|"cancelled")).cloned() {
            let result: Result<()> = async {
                if state.interrupt_dispatched && state.pending || state.actual=="interrupting" {
                    // This durable dispatch marker precedes the native POST.
                    // Never repeat a hard interruption after a process/receipt
                    // loss: the resumed work might already be a different step.
                    state.pending=false;
                    state.error=Some("Interruption dispatch stopped before its final state read; steering input is retained. Choose interrupt again if needed.".into());
                    reconcile_prompt_delivery(client,session,&mut state).await?;
                } else if should_dispatch_prompt_interrupt(&state) {
                    state.error=None;
                    state.requested=PromptDelivery::Steer;
                    let result=reconcile_prompt_delivery(client,session,&mut state).await;
                    state.requested=PromptDelivery::Interrupt;
                    result?;
                    if state.actual=="steer" && client.active(session).await? {
                        state.actual="interrupting".into();
                        state.pending=true;
                        state.interrupt_dispatched=true;
                        let confirmed=factory.poll_prompt_delivery(command.runner_id,registration,command.id,
                            &PromptDeliveryPoll { observations:vec![state.clone()],..poll.clone() }).await?;
                        ensure!(confirmed.iter().any(|s|s.operation_id==state.operation_id && s.actual=="interrupting"),
                            "Interruption dispatch ownership changed");
                        let inbox=client.session_items(session,"inbox").await?;
                        let id=queued_prompt_message_id(state.prompt_request_id);
                        let interruption=if inbox.as_array().unwrap().iter().any(|m|m["id"]==id) {
                            client.interrupt_and_resume(session).await
                        }else {Ok(false)};
                        state.pending=false;
                        state.actual="steer".into();
                        state.error=interruption.err().map(|error|format!("Native interruption failed: {error:#}. Steering input is retained."));
                        reconcile_prompt_delivery(client,session,&mut state).await?;
                    }
                } else {
                    if state.pending { state.error=None; }
                    reconcile_prompt_delivery(client,session,&mut state).await?;
                }
                Ok(())
            }.await;
            match result {
                Ok(())=>{},
                Err(error)=>{
                    state.error=Some(format!("{error:#}"));
                    state.pending=state.actual!="interrupting";
                },
            }
            observations.push(state);
        }
        let latest=if !observations.is_empty() {
            factory.poll_prompt_delivery(command.runner_id,registration,command.id,
                &PromptDeliveryPoll { observations,..poll }).await?
        }else{states};
        Ok(prompt_delivery_allows_wake(&latest,after))
    }.await;
    let can_wake=match delivery {
        Ok(can_wake)=>can_wake,
        Err(error)=>{eprintln!("Prompt delivery reconciliation for {}: {error:#}",command.id);false},
    };
    let poll = |settled| async move {
        factory.poll_session_prompt_steering(command.runner_id, registration, command.id,
            &SessionPromptSteeringPoll { ownership_epoch: command.ownership_epoch, after, settled }).await
    };
    let result: Result<()> = async {
        let Some(request) = poll(None).await? else { return Ok(()) };
        steer_followup(client, session, request).await?;
        poll(Some(request)).await?;
        Ok(())
    }.await;
    if let Err(error) = result {
        // A failed promotion must not stop normal queue delivery or the current turn.
        eprintln!("Prompt steering for {} will be retried while running: {error:#}", command.id);
    }
    can_wake
}

fn should_dispatch_prompt_interrupt(state: &PromptDeliveryState) -> bool {
    state.pending && state.requested==PromptDelivery::Interrupt && !state.interrupt_dispatched
        && state.actual!="interrupting"
}

fn prompt_delivery_allows_wake(states: &[PromptDeliveryState], after: u64) -> bool {
    !states.iter().any(|s|s.sequence<=after && s.requested==PromptDelivery::Cancel
        && !matches!(s.actual.as_str(),"delivered"|"cancelled"))
}

async fn reconcile_prompt_delivery(
    client: &OpenCodeClient, session: &str, state: &mut PromptDeliveryState,
) -> Result<()> {
    let id=queued_prompt_message_id(state.prompt_request_id);
    let inbox=client.session_items(session,"inbox").await?;
    let item=inbox.as_array().unwrap().iter().find(|item|item["id"]==id);
    let mut applied=!state.pending;
    if let Some(item)=item {
        ensure!(item["type"]=="user","Native inbox item is not a user prompt");
        let actual=item["delivery"].as_str().context("Native inbox delivery missing")?;
        ensure!(matches!(actual,"queue"|"steer"),"Unexpected native inbox delivery");
        state.actual=actual.into();
        if state.pending {
            if state.requested==PromptDelivery::Cancel {
                client.cancel_inbox_prompt(session,&id).await?;
            } else {
                if actual!=state.requested.native() {
                    applied=client.set_inbox_prompt_delivery(session,&id,state.requested.native()).await?;
                } else {applied=true;}
            }
        }
    }
    // Both PATCH and DELETE can race native consumption. History wins and is
    // never deleted. No absence path is allowed to re-submit this prompt.
    let inbox=client.session_items(session,"inbox").await?;
    if let Some(item)=inbox.as_array().unwrap().iter().find(|item|item["id"]==id) {
        state.actual=item["delivery"].as_str().context("Native delivery missing")?.into();
        state.pending &= state.requested==PromptDelivery::Cancel || state.actual!=state.requested.native();
    } else if client.message(session,&id).await?.is_some_and(|m|m["type"]=="user") {
        state.actual="delivered".into();
        state.pending=false;
        if state.requested==PromptDelivery::Cancel {
            state.error=Some("Prompt already delivered; withdrawal was not applied".into());
        } else if !applied && state.operation_id!=state.prompt_request_id {
            state.error=Some("Prompt is already delivered; its delivery mode can no longer be changed".into());
        }
    } else if state.requested==PromptDelivery::Cancel {
        state.actual="cancelled".into();
        state.pending=false;
        state.error=None;
    } else {
        anyhow::bail!("Native inbox item and message are missing; retrying the state read without resubmission");
    }
    Ok(())
}

const INACTIVE_RESULT_GRACE_MS: u64 = 10_000;

// Only isolated, tool-denied automatic evaluations may be repeated.
// Never apply this to workers, discussions, or continuation sessions.
pub(crate) fn restartable_controller(spec: &AgentSpec) -> bool {
    matches!(spec.role.as_str(), "reviewer" | "orchestrator" | "orchestrator-question"
        | "supervisor" | "memorizer" | "orchestrator-memory") && spec.read_only && !spec.discussion
        && spec.continuation.is_none() && !spec.manual_turn
}

fn restore_controller_workspace(command: &RunnerCommand, execution_exists: bool, has_plan: bool) -> bool {
    command.kind == CommandKind::RunAgent && !execution_exists && !has_plan
        && command.agent_spec.as_ref().is_some_and(restartable_controller)
}

#[test]
fn missing_controller_workspace_is_restored_only_before_a_fresh_automatic_turn() {
    let mut command: RunnerCommand = serde_json::from_value(serde_json::json!({
        "id": CommandId::new(), "stream_id": StreamId::new(), "runner_id": RunnerId::new(),
        "ownership_epoch": 1, "kind": "run_agent", "state": "accepted", "created_unix_ms": 1,
        "agent_spec": {"role": "reviewer", "read_only": true, "prompt": "review",
            "profile": ExecutionProfile::default()}
    })).unwrap();
    assert!(restore_controller_workspace(&command, false, false));
    assert!(!restore_controller_workspace(&command, true, false));
    assert!(!restore_controller_workspace(&command, false, true));
    for role in ["direct", "implementer", ""] {
        command.agent_spec.as_mut().unwrap().role = role.into();
        assert!(!restore_controller_workspace(&command, false, false));
    }
    let spec = command.agent_spec.as_mut().unwrap();
    spec.role = "reviewer".into();
    spec.continuation = Some(SessionContinuation {
        root_command_id: CommandId::new(), previous_command_id: CommandId::new(),
    });
    assert!(!restore_controller_workspace(&command, false, false));
    command.agent_spec.as_mut().unwrap().continuation = None;
    command.agent_spec.as_mut().unwrap().manual_turn = true;
    assert!(!restore_controller_workspace(&command, false, false));
    command.agent_spec.as_mut().unwrap().manual_turn = false;
    command.agent_spec.as_mut().unwrap().discussion = true;
    assert!(!restore_controller_workspace(&command, false, false));
    command.agent_spec.as_mut().unwrap().discussion = false;
    command.agent_spec.as_mut().unwrap().read_only = false;
    assert!(!restore_controller_workspace(&command, false, false));
}

fn pristine_worker(spec: &AgentSpec, execution: &Execution, session: &serde_json::Value) -> bool {
    matches!(spec.role.as_str(), "" | "implementer") && !spec.read_only
        && !spec.discussion && !spec.manual_turn && spec.continuation.is_none()
        && execution.previous_assistant.is_none() && execution.queued_prompt.is_none()
        && execution.queued_input_prompt.is_none() && !execution.interrupt_attempted
        && !execution.inputs_cleaned && execution.legacy_idle_result_fingerprint.digest().is_none()
        && ["/cost", "/tokens/input", "/tokens/output", "/tokens/reasoning",
            "/tokens/cache/read", "/tokens/cache/write"].iter()
            .all(|path| session.pointer(path).and_then(serde_json::Value::as_f64) == Some(0.0))
}

fn reconciles_prompt_admission(command: &RunnerCommand) -> bool {
    command.agent_spec.as_ref().is_some_and(|spec|
        factory_protocol::directs::is_manual_role(&spec.role))
        || factory_protocol::interactive::background_archive(command)
        || is_implementer(command) && is_intent_recovery(command)
}

fn record_idle_observation(journal: &Journal, record: &mut Record, idle: bool) -> Result<bool> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_millis() as u64;
    let execution = record.agent.as_mut().context("Execution record missing")?;
    let previous = execution.idle_without_result_since_ms;
    let observed = idle.then(|| previous.filter(|since| *since <= now).unwrap_or(now));
    if observed != previous {
        execution.idle_without_result_since_ms = observed;
        tokio::task::block_in_place(|| journal.save(record))?;
    }
    Ok(observed.is_some_and(|since| now.saturating_sub(since) >= INACTIVE_RESULT_GRACE_MS))
}

fn progress(
    command: &RunnerCommand,
    phase: AgentPhase,
    summary: impl Into<String>,
) -> AgentProgress {
    AgentProgress {
        session_id: command.session_id(),
        message_id: agent_message_id(command.id),
        phase,
        summary: summary.into(),
    }
}

fn validate_projected_prompt(message: &serde_json::Value, text: &str, spec: &AgentSpec) -> Result<()> {
    ensure!(message["text"] == text && message["type"] == "user", "Projected prompt differs");
    ensure!(spec.images.is_empty() || message["metadata"]["factory_images"] == image_digest(&spec.images),
        "Projected image prompt differs");
    ensure!(spec.files.is_empty() || message["metadata"]["factory_files"] == files_digest(&spec.files),
        "Projected file prompt differs");
    Ok(())
}

pub(crate) use factory_protocol::directs::SESSION_CREATED_WITHOUT_PROMPT;

pub(crate) fn failure_action(error:&anyhow::Error)->factory_protocol::AgentRecoveryAction {
    use factory_protocol::AgentRecoveryAction::*;
    for cause in error.chain() {
        if let Some(io)=cause.downcast_ref::<std::io::Error>() {
            return match io.kind() {
                std::io::ErrorKind::StorageFull|std::io::ErrorKind::QuotaExceeded=>StorageFull,
                std::io::ErrorKind::PermissionDenied=>PermissionDenied,
                std::io::ErrorKind::TimedOut|std::io::ErrorKind::ConnectionReset
                    |std::io::ErrorKind::ConnectionRefused|std::io::ErrorKind::BrokenPipe=>ReconnectOpenCode,
                // A missing managed file is an internal data failure, not a
                // request for the user to upload it again.
                _=>InternalError,
            };
        }
        if cause.downcast_ref::<reqwest::Error>().is_some_and(|e|e.is_connect()||e.is_timeout()) {
            return ReconnectOpenCode;
        }
    }
    InternalError
}

#[test]
fn errors_are_classified_by_typed_causes_not_error_text() {
    use factory_protocol::AgentRecoveryAction::*;
    for (kind,expected) in [
        (std::io::ErrorKind::StorageFull,StorageFull),
        (std::io::ErrorKind::PermissionDenied,PermissionDenied),
        (std::io::ErrorKind::NotFound,InternalError),
        (std::io::ErrorKind::ConnectionReset,ReconnectOpenCode),
    ] {
        let error=anyhow::Error::new(std::io::Error::new(kind,"arbitrary text")).context("workspace operation");
        assert_eq!(failure_action(&error),expected);
    }
    assert_eq!(failure_action(&anyhow::anyhow!("Storage full is only text")),InternalError);
}

#[cfg(test)]
async fn step(journal: &Journal, record: &mut Record, args: &Args, factory: Option<(&FactoryClient, RegistrationId)>) -> Result<AgentProgress> {
    // Keep the large native-reconciliation future off nested test stack frames.
    Box::pin(step_with_startup(journal, record, args, factory, &Default::default(), &mut None)).await
}

#[derive(Default)]
struct PromptAdmission {
    staging: std::sync::atomic::AtomicBool,
    cancelled: std::sync::atomic::AtomicBool,
}

pub async fn step_with_startup(journal: &Journal, record: &mut Record, args: &Args, factory: Option<(&FactoryClient, RegistrationId)>,
    startup: &crate::startup::Updates, checked: &mut Option<OpenCodeClient>) -> Result<AgentProgress> {
    let command = record.command.clone();
    if let Some((factory, registration)) = factory.filter(|_| command.agent_spec.as_ref()
        .is_some_and(|s| factory_core::factory_agent_name(&s.role).is_none())) {
        let poll = factory_protocol::SessionInterruptPoll { ownership_epoch: command.ownership_epoch, settled: None, native_session_present:None };
        let cancelled_before = tokio::task::block_in_place(||journal.initial_prompt_cancelled(command.id))?;
        let generation = tokio::task::block_in_place(||journal.session_interrupt_generation(command.id))?;
        // Check before doing *any* preparation, including OpenCode discovery.
        let request = factory.poll_session_interrupt(command.runner_id, registration, command.id, &poll).await?;
        let request = if let Some(request) = request { Some(request) } else {
            // A slow readiness/model/MCP/session request must not hold up ESC.
            // Dropping the preparation future also prevents its later prompt write.
            let stop = async {
                loop {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    if tokio::task::block_in_place(||journal.session_interrupt_generation(command.id))? != generation
                        || !cancelled_before && tokio::task::block_in_place(||journal.initial_prompt_cancelled(command.id))? {
                        return Ok::<_,anyhow::Error>(None);
                    }
                    if let Some(request) = factory.poll_session_interrupt(command.runner_id, registration, command.id, &poll).await? {
                        return Ok(Some(request));
                    }
                }
            };
            let admission = PromptAdmission::default();
            let running = advance_with_startup(journal, record, args, Some((factory,registration)), startup, checked, Some(&admission));
            tokio::pin!(running);
            tokio::select! {
                biased;
                request = stop => {
                    let request = request?;
                    admission.cancelled.store(true, std::sync::atomic::Ordering::SeqCst);
                    // A POST already on the wire cannot be undone by dropping
                    // reqwest. It is staged with resume=false: drain its receipt
                    // before deleting that exact item, never wake it afterwards.
                    if admission.staging.load(std::sync::atomic::Ordering::SeqCst) {
                        tokio::task::block_in_place(|| journal.cancel_initial_prompt(command.id))?;
                        let _ = running.await;
                    }
                    request
                },
                progress = &mut running => return progress,
            }
        };
        if let Some(request) = request {
            return apply_session_interrupt(journal, record, args, factory, registration, request, checked).await;
        }
        let initial = tokio::task::block_in_place(||journal.initial_prompt_cancelled(command.id))?
            && record.agent.as_ref().is_none_or(|a|a.queued_prompt.is_none());
        let done = initial && poll_followup(factory,registration,record,false).await?.is_none();
        return Ok(progress(&command,if done {AgentPhase::Failed} else {AgentPhase::Running},
            "Current prompt cancelled; queued prompts retained"));
    }
    advance_with_startup(journal, record, args, factory, startup, checked, None).await
}

async fn apply_session_interrupt(journal: &Journal, record: &mut Record, args: &Args,
    factory: &FactoryClient, registration: RegistrationId, request: RequestId,
    checked: &Option<OpenCodeClient>) -> Result<AgentProgress> {
    let command = record.command.clone();
    let Some(_claim) = journal.claim_interrupt(command.id) else {
        return Ok(progress(&command, AgentPhase::Running, "Cancelling current prompt"));
    };
    if factory.poll_session_interrupt(command.runner_id,registration,command.id,
        &factory_protocol::SessionInterruptPoll {ownership_epoch:command.ownership_epoch,settled:None,native_session_present:None}).await? != Some(request) {
        return Ok(progress(&command, AgentPhase::Running, "Prompt cancellation already processed"));
    }
    let initial = record.agent.as_ref().is_none_or(|a| a.queued_prompt.is_none());
    if initial {
        // Independent of the execution record: it also fences a stop before a
        // workspace/session exists, and survives Runner and Factory restarts.
        tokio::task::block_in_place(|| journal.cancel_initial_prompt(command.id))?;
    }
    let mut native_session_present = (!record.recovery_required).then_some(false);
    let execution = record.agent.as_ref();
    if execution.is_some_and(|a|a.session_attempted||a.prompt_attempted) || record.recovery_required {
        let client = match checked {
            Some(client) => client.clone(),
            None => OpenCodeClient::from_registration(args.opencode_registration.as_ref()
                .context("OpenCode registration missing while cancelling the prompt")?)?,
        };
        ensure!(execution.is_none_or(|a|a.endpoint == client.endpoint()), "OpenCode interrupt endpoint changed");
        let session_id = command.session_id();
        native_session_present = Some(false);
        if let Some(session) = client.session(&session_id).await? {
            native_session_present = Some(true);
            ensure!(session["id"] == session_id
                && session["metadata"]["factory_command"] == command.session_root().to_string()
                && execution.is_none_or(|a|a.matches_session_directory(&command, &session)), "OpenCode interrupt identity changed");
            if initial {
                client.cancel_inbox_prompt(&session_id, &agent_message_id(command.id)).await?;
            }
            let busy = session.pointer("/time/busy").and_then(serde_json::Value::as_f64);
            let pinned = tokio::task::block_in_place(|| journal.pin_session_interrupt(command.id, request, busy))?;
            if let Some(pinned) = pinned {
                client.interrupt_turn_if_current(&session_id, pinned).await?;
            } else {
                // Idle/pre-delivery and native versions without time.busy must
                // not turn a requested stop into a successful no-op.
                client.interrupt_turn(&session_id).await?;
            }
        }
    }
    factory.poll_session_interrupt(command.runner_id, registration, command.id,
        &factory_protocol::SessionInterruptPoll { ownership_epoch: command.ownership_epoch, settled: Some(request), native_session_present }).await?;
    if initial && poll_followup(factory, registration, record, false).await?.is_none() {
        return Ok(progress(&command, AgentPhase::Failed, "Prompt cancelled by user"));
    }
    Ok(progress(&command, AgentPhase::Running, "Current turn cancelled; queued prompts retained"))
}

/// Independent of command/workspace claims and the maintenance queue. A form
/// reply, archive transfer, pause or readiness request cannot starve this lane.
pub(crate) async fn interrupts(factory: &FactoryClient, journal: &Journal, args: &Args,
    registration: RegistrationId) -> Result<()> {
    loop {
        for id in factory.pending_session_interrupts(args.id,registration).await? {
            let Some(mut record) = tokio::task::block_in_place(||journal.record(id))? else { continue; };
            if !factory_protocol::session_interruptible(&record.command) { continue; }
            let args = crate::setup::effective(args,&record.command)?;
            let poll = factory_protocol::SessionInterruptPoll {ownership_epoch:record.command.ownership_epoch,settled:None,native_session_present:None};
            if let Some(request) = factory.poll_session_interrupt(args.id,registration,id,&poll).await? {
                if let Err(error) = apply_session_interrupt(journal,&mut record,&args,factory,registration,request,&None).await {
                    eprintln!("Prompt cancellation {id} will be retried: {error:#}");
                }
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

async fn advance_with_startup(journal: &Journal, record: &mut Record, args: &Args, factory: Option<(&FactoryClient, RegistrationId)>,
    startup: &crate::startup::Updates, checked: &mut Option<OpenCodeClient>, admission: Option<&PromptAdmission>) -> Result<AgentProgress> {
    ensure!(!record.inputs_purged, "Ein gelöschter Auftrag darf nicht erneut ausgeführt werden");
    // Keep the last confirmed question snapshot across polls and restarts.
    // An empty native projection is not evidence that the user answered.
    let command = record.command.clone();
    let initial_cancelled = tokio::task::block_in_place(|| journal.initial_prompt_cancelled(command.id))?;
    if initial_cancelled && record.agent.as_ref().is_none_or(|a| a.queued_prompt.is_none()) {
        let next = if let Some((factory, registration)) = factory {
            poll_followup(factory, registration, record, false).await?
        } else { None };
        if next.is_none() {
            return Ok(progress(&command, AgentPhase::Failed, "Prompt cancelled by user"));
        }
    }
    // Historical MCP retry deadlines never hold a saved user message.
    if let Some(execution) = record.agent.as_mut() { execution.mcp_retry_after_ms = 0; }
    // Provision Runner main before OpenCode startup. A concrete repository
    // failure is reported once, never a request for a personal checkout path.
    if record.agent.is_none() && factory_protocol::directs::is_chat(&command) {
        let prepared = async {
            let root = args.workspace_root.as_deref().context("Workspace root missing")?;
            if let Some((client, registration)) = factory {
                crate::project_sync::ensure_chat_repository(client, registration, journal, &command, root).await?;
            }
            tokio::task::block_in_place(|| crate::workspace::chat_workspace(journal, &command, root))
        }.await;
        if let Err(error) = prepared {
            return Ok(progress(&command, AgentPhase::Failed,
                format!("{}{error:#}", factory_protocol::directs::DIRECTORY_START_FAILED)));
        }
    }
    if !args.allows_local_models() && command.agent_spec.as_ref().is_some_and(|spec|
        spec.profile.provider_id == factory_protocol::models::CLAUDE_AGENT_ACCESS) {
        return Ok(progress(&command, AgentPhase::Failed, "Claude Agent requires a local Runner without container containment"));
    }
    let Some(path) = args.opencode_registration.as_ref() else {
        if record.agent.is_some() {
            return Err(factory_opencode::ObservationReadFailed("OpenCode-Registrierung fehlt; Beobachtung wird erneut versucht, der letzte bestätigte Ausführungszustand bleibt erhalten".into()).into());
        }
        return Ok(progress(
            &command,
            AgentPhase::Failed,
            "OpenCode registration not configured",
        ));
    };
    if checked.as_ref().is_some_and(|client| !client.matches_registration(path)) {
        *checked = None;
    }
    if checked.is_none() {
        let client = OpenCodeClient::from_registration(path)
            .map_err(|error| factory_opencode::ObservationReadFailed(format!("OpenCode-Registrierung nicht lesbar ({error}); letzter bestätigter Ausführungszustand bleibt erhalten")))?;
        // A failed observation is not a native execution outcome and does not
        // authorize replaying a prompt.
        if record.agent.as_ref().is_none_or(|a| !a.prompt_attempted) {
            startup.show("opencode", "");
        }
        match client.status().await {
            OpenCodeStatus::Ready { .. } => *checked = Some(client),
            OpenCodeStatus::Unavailable => return Err(factory_opencode::ObservationReadFailed(
                "OpenCode-Erreichbarkeitstest fehlgeschlagen; Beobachtung wird erneut versucht, letzter bestätigter Ausführungszustand bleibt erhalten".into()).into()),
            OpenCodeStatus::Unsupported { version } if startup.enabled() && record.agent.as_ref().is_none_or(|a| !a.prompt_attempted) =>
                return Ok(progress(&command, AgentPhase::Failed, format!("OpenCode {version} wird nicht unterstützt; benötigt wird OpenCode V2 ab 2.0.27"))),
            status => return Err(factory_opencode::ObservationReadFailed(format!("OpenCode-Service derzeit nicht nutzbar ({status:?}); letzter bestätigter Ausführungszustand bleibt erhalten")).into()),
        }
    }
    let client = checked.as_ref().expect("OpenCode checked for this start pass");
    if record.agent.is_none() {
        // The Factory's preparation receipt can outlive this runner's local
        // workspace journal. Restore only fresh, tool-denied controller turns;
        // never recreate a worker's checkout or a continuation session.
        if command.agent_spec.as_ref().is_some_and(restartable_controller)
            && restore_controller_workspace(&command, false, crate::workspace::has_plan(journal, &command)?)
        {
            match crate::setup::prepare(journal, record, args, startup).await {
                CommandOutput::Workspace { .. } => {}
                CommandOutput::WorkspaceError { workspace_error } => {
                    return Ok(progress(&command, AgentPhase::Failed,
                        format!("Controller-Arbeitsbereich konnte nicht wiederhergestellt werden: {workspace_error}")));
                }
                _ => anyhow::bail!("Unexpected controller workspace preparation result"),
            }
        }
        if let Some(base) = reviewed_integration_base(&command) {
            let (client, registration) = factory.context("Factory connection required for integration")?;
            let repo = tokio::task::block_in_place(|| crate::publication::reviewed_repository(journal, record))?;
            crate::project_sync::fetch_integration_commit(client, command.runner_id, registration, &command, &repo, base, None).await?;
        }
        let existing = tokio::task::block_in_place(|| crate::publication::execution_workspace(journal, record, args, true));
        let workspace = match existing {
            Ok(workspace) => workspace,
            Err(error) => {
                eprintln!("Workspace verification for {} failed: {error:#}", command.id);
                if factory_protocol::directs::is_chat(&command) {
                    return Ok(progress(&command, AgentPhase::Failed,
                        format!("{}{error:#}", factory_protocol::directs::DIRECTORY_START_FAILED)));
                }
                if command.agent_spec.as_ref().is_some_and(|spec| spec.role == MERGER_ROLE) {
                    return Ok(progress(&command, AgentPhase::Failed, &format!("Merger konnte nicht starten: {error}")));
                }
                if command.agent_spec.as_ref().is_some_and(|spec|spec.role==factory_protocol::releases::AGENT_ROLE) {
                    return Ok(progress(&command,AgentPhase::Failed,factory_protocol::releases::AGENT_CHECKOUT_UNAVAILABLE));
                }
                return Err(error).context("Der verwaltete Arbeitsbereich konnte nicht geöffnet werden");
            }
        };
        if personal_merger(&command).is_some() {
            let (client, registration) = factory.context("Factory connection required for integration")?;
            crate::project_sync::fetch_personal_candidate(client, command.runner_id, registration, &command,
                std::path::Path::new(&workspace.path)).await?;
        }
        if command.agent_spec.as_ref().is_some_and(|spec|spec.role==factory_protocol::releases::AGENT_ROLE) {
            if let Some((factory,registration))=factory {
                if let Some(run)=factory.runner_project_check_runs(command.runner_id,registration,command.id).await?.into_iter()
                    .find(|run|matches!(run.state.as_str(),"failed"|"script_error")) {
                    // Import only Git objects. The user's live checkout and
                    // index stay untouched; the Engineer can inspect git show.
                    crate::project_sync::fetch_integration_commit(factory,command.runner_id,registration,
                        &command,std::path::Path::new(&workspace.path),&run.commit,None).await?;
                }
            }
        }
        if let Some(base)=project_merger_base(&command) {
            let (client,registration)=factory.context("Factory connection required for project Merger")?;
            let repo=tokio::task::block_in_place(||crate::workspace::common_dir(std::path::Path::new(&workspace.path)))?;
            crate::project_sync::fetch_integration_commit(client,command.runner_id,registration,&command,&repo,base,None).await?;
        }
        if let Some(spec) = command.workspace_spec.as_ref()
            .filter(|spec| spec.branch != factory_protocol::releases::AGENT_WORKSPACE
                && !factory_protocol::directs::is_chat(&command)) {
            tokio::task::block_in_place(|| crate::managed_opencode::register_build_cache(args,
                spec.project_id, std::path::Path::new(&workspace.path)))?;
        }
        let runtime = match crate::containment::bind(
            args,
            &command,
            client.endpoint(),
            &workspace.path,
        )
        .await
        {
            Ok(runtime) => runtime,
            Err(_) => {
                return Ok(progress(
                    &command,
                    AgentPhase::Unknown,
                    "Dedicated runtime not verified; no session or prompt created",
                ))
            }
        };
        record.agent = Some(Execution {
            recovery:None,
            model: None,
            runtime,
            workspace,
            endpoint: client.endpoint().into(),
            session_attempted: false,
            prompt_attempted: false,
            interrupt_attempted: false,
            previous_assistant: None,
            mcp_retry_after_ms: 0,
            remote_mcp_registration: None,
            idle_without_result_since_ms: None,
            legacy_idle_result_fingerprint: LegacyIdleResultFingerprint::Absent,
            queued_prompt: None,
            queued_input_prompt: None,
            input_prompt: None,
            input_batches: Default::default(),
            inputs_cleaned: false,
            input_cleanup_after_ms: 0,
        });
        tokio::task::block_in_place(|| journal.save(record))?;
    }
    // Network/protocol uncertainty never releases this stream for another writer.
    if record.agent.as_ref().is_some_and(|a| a.runtime.is_some()) && !record.runtime_published {
        return Ok(progress(
            &command,
            AgentPhase::Starting,
            "Awaiting durable Factory runtime binding before agent writes",
        ));
    }
    if args.managed_opencode.is_some() {
        let execution = record.agent.as_ref().expect("execution initialized");
        if !execution.prompt_attempted {
            if let Err(e) = tokio::task::block_in_place(|| {
                crate::managed_opencode::validate_workspace_with_profile(
                    std::path::Path::new(&execution.workspace.path),
                    command.agent_spec.as_ref().is_some_and(|spec| spec.repo_skills.is_some() || !spec.factory_skills.is_empty() || !spec.local_mcps.is_empty() || !spec.remote_mcps.is_empty()),
                )
            }) {
                return Ok(progress(&command, AgentPhase::Failed, e.to_string().chars().take(240).collect::<String>()));
            }
        }
    }
    if let Some(ids) = command.agent_spec.as_ref().and_then(|spec| spec.repo_skills.as_deref()) {
        let execution = record.agent.as_ref().expect("execution initialized");
        if !execution.prompt_attempted {
            if args.managed_opencode.is_none() || execution.runtime.is_some() {
                return Ok(progress(&command, AgentPhase::Failed, "Repo-Skills benötigen den nativen verwalteten Runner"));
            }
            if let Err(error) = tokio::task::block_in_place(|| crate::repo_skills::verify(&execution.workspace, ids)) {
                return Ok(progress(&command, AgentPhase::Failed, error.to_string().chars().take(240).collect::<String>()));
            }
        }
    }
    // The Factory can reassign an accepted but not yet launched automatic run.
    // Serialize this start decision with the ownership check before any
    // OpenCode session creation or prompt submission.
    if let Some((factory, registration)) = factory {
        if record.agent.as_ref().is_some_and(|execution| !execution.session_attempted && !execution.prompt_attempted) {
            factory.observe_agent(args.id, registration, command.id, &ObserveAgent {
                ownership_epoch: command.ownership_epoch,
                progress: progress(&command, AgentPhase::Starting, AGENT_START_GRANT),
            }).await?;
        }
    }
    let result = advance(client, journal, record, args, factory, startup, admission).await;
    if result.is_err() { *checked = None; }
    match result {
        Ok(value) => Ok(value),
        Err(error) if error.downcast_ref::<factory_opencode::ObservationReadFailed>().is_some() =>
            Err(error.context("OpenCode-Beobachtung wird erneut versucht; letzter bestätigter Ausführungszustand bleibt erhalten")),
        Err(error) if command.agent_spec.as_ref().is_some_and(|spec| spec.continuation.is_some())
            && record.agent.as_ref().is_some_and(|execution| !execution.prompt_attempted) =>
        {
            eprintln!("OpenCode continuation {} stopped before prompt submission: {error:#}", command.id);
            Ok(progress(&command, AgentPhase::Failed,
                format!("{}\nUrsache: {error:#}", factory_protocol::releases::CONTINUATION_NOT_SENT)))
        }
        Err(error) => {
            eprintln!("OpenCode reconciliation for {}: {error:#}", command.id);
            Ok(progress(
            &command,
            AgentPhase::Unknown,
            format!("OpenCode: {error:#}"),
            ))
        }
    }
}

async fn continuation_busy(client: &OpenCodeClient, command: &RunnerCommand) -> Result<Option<AgentProgress>> {
    let session = command.session_id();
    Ok(client.active(&session).await?.then(|| progress(command, AgentPhase::Starting,
        format!("OpenCode bearbeitet den vorherigen Auftrag in {session}. Der Folgeprompt wurde noch nicht gesendet."))))
}

async fn refresh_session_questions(client: &OpenCodeClient, record: &mut Record) -> Result<usize> {
    let session = record.command.session_id();
    let mut questions = Vec::new();
    for (kind, resource) in [(QuestionKind::Form, "form"), (QuestionKind::Permission, "permission")] {
        let items = client.session_items(&session, resource).await?;
        for payload in items.as_array().context("Invalid native question list")? {
            questions.push(ExternalQuestion {
                kind,
                external_id: payload["id"].as_str().context("Question ID missing")?.into(),
                payload: payload.clone(),
            });
        }
    }
    crate::questions::retain_waiting_questions(record, client, &mut questions).await?;
    let waiting = questions.len();
    record.question_snapshot = Some(questions);
    Ok(waiting)
}

/// Read-only sampling. A failed read must leave the previous durable sample untouched.
pub async fn capture(record: &mut Record, args: &Args) -> Result<()> {
    crate::containment::ready(record, args).await?;
    let execution = record.agent.as_ref().context("No agent session yet")?;
    if !execution.prompt_attempted {
        return Ok(());
    }
    let client = OpenCodeClient::from_registration(
        args.opencode_registration
            .as_ref()
            .context("No OpenCode registration")?,
    )?;
    ensure!(
        execution.endpoint == client.endpoint(),
        "OpenCode endpoint changed"
    );
    let id = record.command.session_id();
    let session = client.session(&id).await?.context("Session missing")?;
    ensure!(
        session["id"] == id
            && session["metadata"]["factory_command"] == record.command.session_root().to_string()
            && execution.matches_session_directory(&record.command, &session),
        "Session identity changed"
    );
    let (messages, older_omitted, activity) = client.excerpt(&id, &agent_message_id(record.command.id)).await?;
    if messages.is_empty() {
        return Ok(());
    }
    let revision = record
        .excerpt
        .as_ref()
        .map_or(0, |v| v.revision.0)
        .checked_add(1)
        .context("Excerpt revision exhausted")?;
    let captured_unix_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_millis() as u64;
    record.excerpt = Some(SessionExcerpt {
        activity,
        session_title: session["title"]
            .as_str()
            .map(|v| {
                v.trim()
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(512)
                    .collect()
            })
            .filter(|v: &String| !v.is_empty()),
        session_id: id,
        revision: Revision(revision),
        captured_unix_ms,
        older_omitted,
        messages,
    });
    Ok(())
}

pub async fn pause(
    journal: &Journal,
    record: &mut Record,
    args: &Args,
) -> Result<(PauseState, String, bool)> {
    ensure!(
        record
            .agent
            .as_ref()
            .is_none_or(|a| a.runtime.is_none() || !a.prompt_attempted),
        "Contained execution requires freezer control, never native interrupt"
    );
    if record.agent.as_ref().is_none_or(|a| !a.prompt_attempted) {
        return Ok((
            PauseState::HeldBeforeExecution,
            "Held before prompt submission; no Factory execution started".into(),
            false,
        ));
    }
    let summary = "Der Session-Stopp wurde angefordert; der Runner liest den Session- und Inbox-Zustand erneut.";
    let Some(path) = args.opencode_registration.as_ref() else {
        anyhow::bail!("Die lokale OpenCode-Registrierung fehlt und der Runner kann den angeforderten Session-Stopp derzeit nicht ausführen.");
    };
    let client = OpenCodeClient::from_registration(path)?;
    ensure!(
        matches!(client.status().await, OpenCodeStatus::Ready { .. }),
        "Supported OpenCode service unavailable"
    );
    let execution = record.agent.as_ref().unwrap();
    ensure!(
        execution.endpoint == client.endpoint(),
        "OpenCode endpoint changed"
    );
    let session = client.session(&record.command.session_id()).await?;
    if session.is_none() {
        let id = record.command.session_id();
        ensure!(!client.active(&id).await?, "OpenCode-Session fehlt, aber ihre Ausführung ist noch aktiv");
        if args.managed_opencode.is_some() {
            ensure!(!client.native_recovery_pending(&id).await?,
                "OpenCode stellt die fehlende Session noch wieder her");
        }
        // The stop condition is satisfied, not a native interrupted outcome.
        // Like an interrupted session this retains the scheduling reservation
        // and never claims freezer/process-tree quiescence or replays a prompt.
        return Ok((PauseState::SessionInterrupted,
            "Die OpenCode-Session ist nicht mehr vorhanden und nicht aktiv; der Auftrag bleibt pausiert. Es wurde kein Prompt erneut gesendet.".into(), false));
    }
    ensure!(
        session
            .as_ref()
            .is_some_and(|s| s["metadata"]["factory_command"]
                == record.command.session_root().to_string()
                && execution.matches_session_directory(&record.command, s)),
        "Session identity changed"
    );
    // This is a durable stream hold, not a one-shot ESC against an old turn.
    // A lost stop request or native process restart must not leave the held
    // session executing forever merely because dispatch was once attempted.
    // The caller rechecks the current control before every pass; idle/settled
    // sessions are never interrupted again, and failures remain retryable.
    if client.active(&record.command.session_id()).await? {
        if !record.agent.as_ref().unwrap().interrupt_attempted {
            record.agent.as_mut().unwrap().interrupt_attempted = true;
            tokio::task::block_in_place(|| journal.save(record))?;
        }
        client.interrupt(&record.command.session_id()).await?;
    }
    // Reconcile even after a lost interrupt response or runner restart. Never
    // infer process-tree quiescence from the native session's terminal outcome.
    let id = record.command.session_id();
    let observed = client.session(&id).await?;
    let execution = record.agent.as_ref().unwrap();
    let spec = record
        .command
        .agent_spec
        .as_ref()
        .context("Agent specification missing")?;
    if observed.is_some_and(|s| {
        s["outcome"] == "interrupted"
            && s["id"] == id
            && s["metadata"]["factory_command"] == record.command.session_root().to_string()
            && execution.matches_session_directory(&record.command, &s)
            && s["model"]["providerID"] == spec.profile.provider_id
            && s["model"]["id"] == spec.profile.model_id
    }) && client
        .message(&id, &agent_message_id(record.command.id))
        .await?
        .is_some_and(|m|validate_projected_prompt(&m,execution.input_prompt.as_deref().unwrap_or(&spec.prompt),spec).is_ok())
        && !client.active(&id).await?
        && client
            .session_items(&id, "inbox")
            .await?
            .as_array()
            .is_some_and(|items| items.is_empty())
    {
        return Ok((
            PauseState::SessionInterrupted,
            "Die Session wurde unterbrochen; der Arbeitsbereich bleibt bis zur ausdrücklichen Fortsetzung gesperrt.".into(),
            true,
        ));
    }
    Ok((PauseState::InterruptUnverified, summary.into(), true))
}

async fn advance(
    client: &OpenCodeClient,
    journal: &Journal,
    record: &mut Record,
    args: &Args,
    factory: Option<(&FactoryClient, RegistrationId)>,
    startup: &crate::startup::Updates,
    admission: Option<&PromptAdmission>,
) -> Result<AgentProgress> {
    let command = record.command.clone();
    let initial_cancelled = tokio::task::block_in_place(|| journal.initial_prompt_cancelled(command.id))?;
    crate::containment::ready(record, args).await?;
    let spec = command
        .agent_spec
        .as_ref()
        .context("Agent specification missing")?;
    let manual_session = factory_protocol::directs::is_manual_role(&spec.role);
    let interactive_admission = reconciles_prompt_admission(&command);
    let mcp_names = crate::local_mcp::runtime_names(spec, args.id,
        args.managed_opencode.is_some(), args.containment.is_some());
    let skill_names = spec.factory_skills.iter().map(FactorySkillRef::runtime_id).collect::<Vec<_>>();
    let mut permissions = factory_opencode::session_permissions(spec.read_only, spec.repo_skills.as_deref(), &skill_names, &mcp_names, args.managed_opencode.is_some());
    if spec.discussion {
        permissions = Some(factory_opencode::discussion_permissions());
    }
    let legacy_read_only = permissions.clone();
    if args.managed_opencode.is_some() && (spec.read_only || spec.discussion)
        && spec.role != factory_protocol::directs::ROLE {
        let rules = permissions.as_mut().and_then(|rules| rules.as_array_mut()).context("Missing read-only permissions")?;
        rules.push(project_knowledge_permission());
        for action in &factory_protocol::settings_values::TOOLS[..2] {
            rules.push(serde_json::json!({"action":action,"resource":"*","effect":"allow"}));
        }
        for action in ["factory_list_runners", "factory_runner_logs"] {
            rules.push(serde_json::json!({"action":action,"resource":"*","effect":"allow"}));
        }
    }
    if args.managed_opencode.is_some() && spec.role == factory_protocol::directs::ROLE {
        let rules = permissions.get_or_insert_with(|| serde_json::json!([]));
        rules.as_array_mut().context("Session permissions must be an array")?
            .extend(chat_analysis_permissions());
    }
    if args.managed_opencode.is_some() && agent_can_handoff(&command) {
        let rules = permissions.get_or_insert_with(|| serde_json::json!([]));
        rules.as_array_mut().context("Session permissions must be an array")?
            .push(serde_json::json!({"action":FACTORY_HANDOFF_ACTION,"resource":"*","effect":"ask"}));
    }
    if spec.role == factory_protocol::directs::ROLE || reviewed_merger(&command) {
        if permissions.is_none() {
            permissions = Some(serde_json::json!([]));
        }
        let rules = permissions.as_mut().and_then(|rules| rules.as_array_mut())
            .context("Session permissions must be an array")?;
        if reviewed_merger(&command) {
            rules.push(serde_json::json!({"action":"question","resource":"*","effect":"deny"}));
        }
        if spec.role == factory_protocol::directs::ROLE {
            rules.push(serde_json::json!({"action":factory_protocol::directs::INTENT_APPROVAL,"resource":"*","effect":"ask"}));
            rules.push(serde_json::json!({"action":factory_protocol::directs::PROPOSE_FINISH,"resource":"*","effect":"ask"}));
        }
    }
    if spec.profile.provider_id.trim().is_empty() || spec.profile.model_id.trim().is_empty() {
        record.agent.as_mut().unwrap().recovery=Some(factory_protocol::AgentRecoveryAction::ModelMissing);
        return Ok(progress(&command, AgentPhase::Unknown, "Explicit project provider and model required; default model fallback is forbidden. No session or prompt sent."));
    }
    let configured = (
        spec.profile.provider_id.clone(),
        spec.profile.model_id.clone(),
    );
    if record
        .agent
        .as_ref()
        .and_then(|a| a.model.as_ref())
        .is_some_and(|model| model != &configured)
    {
        if record.agent.as_ref().is_some_and(|a|!a.prompt_attempted&&!a.session_attempted) {
            // Before creating a native session the immutable command is the
            // sole authority. No old turn or user work can be overwritten.
            record.agent.as_mut().unwrap().model=Some(configured.clone());
            tokio::task::block_in_place(||journal.save(record))?;
        } else {
            record.agent.as_mut().unwrap().recovery=Some(factory_protocol::AgentRecoveryAction::ModelMismatch);
            return Ok(progress(&command,AgentPhase::Unknown,
                "Das gespeicherte Ausführungsmodell widerspricht dem unveränderlichen Auftrag; die bestehende Session bleibt erhalten."));
        }
    }
    if record
        .agent
        .as_ref()
        .context("Agent journal missing")?
        .model
        .is_none()
    {
        record.agent.as_mut().unwrap().model = Some(configured);
        tokio::task::block_in_place(|| journal.save(record))?;
    }
    let execution = record
        .agent
        .as_ref()
        .context("Agent journal missing")?
        .clone();
    ensure!(
        execution.endpoint == client.endpoint(),
        "OpenCode endpoint changed"
    );
    let session_id = command.session_id();
    let (provider, model) = execution.model.as_ref().context("Selected model missing")?;
    let message_id = agent_message_id(command.id);
    record.agent.as_mut().unwrap().recovery=Some(factory_protocol::AgentRecoveryAction::ReconnectOpenCode);
    let session = client.session(&session_id).await?;
    record.agent.as_mut().unwrap().recovery=None;
    let Some(session) = session else {
        record.agent.as_mut().unwrap().recovery=Some(factory_protocol::AgentRecoveryAction::WaitForSession);
        if execution.prompt_attempted && worker_session_recovery_scope(&command) {
            if client.active(&session_id).await?
                || args.managed_opencode.is_some() && client.native_recovery_pending(&session_id).await? {
                return Ok(progress(&command, AgentPhase::Finalizing,
                    "OpenCode stellt die laufende native Ausführung wieder her; kein Ersatzkontext und kein Prompt gesendet."));
            }
            // A confirmed absence is terminal, not a reconnect retry. Keep both
            // admission flags: Factory must reconcile retained work in a NEW
            // command/context, never resubmit this command's input.
            return Ok(progress(&command, AgentPhase::Failed, WORKER_SESSION_LOST));
        }
        if spec.role == factory_protocol::releases::AGENT_ROLE && spec.continuation.is_some()
            && !execution.prompt_attempted {
            return Ok(progress(&command, AgentPhase::Failed, factory_protocol::releases::AGENT_SESSION_MISSING));
        }
        ensure!(
            spec.continuation.is_none(),
            "Continuation session missing; never recreate it"
        );
        if execution.session_attempted {
            record.question_snapshot = Some(Vec::new());
        }
        ensure!(
            !execution.session_attempted || !execution.prompt_attempted || restartable_controller(spec),
            "OpenCode-Session fehlt; erneutes Senden eines Worker-Prompts ist gesperrt"
        );
        // A successful GET returned 404 (not a failed observation). An unsent
        // prompt has executed no work; a tool-denied review cannot change the
        // checkout. Rebuild only those deterministic sessions. Attempt flags remain monotonic, including
        // during recovery; never erase a delivery boundary from the journal.
        if execution.session_attempted {
            ensure!(!client.active(&session_id).await?, "Automatic controller session is still active");
        }
        record.agent.as_mut().unwrap().session_attempted = true;
        record.agent.as_mut().unwrap().recovery=Some(factory_protocol::AgentRecoveryAction::RestoreSession);
        tokio::task::block_in_place(|| journal.save(record))?;
        startup.show("session", "");
        client
            .create_session(
                &session_id,
                &execution.workspace.path,
                &command.id.to_string(),
                provider,
                model,
                permissions.clone(),
                spec.role == factory_protocol::directs::ROLE,
            )
            .await?;
        record.agent.as_mut().unwrap().recovery=None;
        return Ok(progress(
            &command,
            AgentPhase::Starting,
            SESSION_CREATED_WITHOUT_PROMPT,
        ));
    };
    let model_matches = session["model"]["providerID"] == *provider && session["model"]["id"] == *model;
    ensure!(
        session["id"] == session_id
            && session["metadata"]["factory_command"] == command.session_root().to_string()
            && (model_matches || spec.continuation.is_some() && !execution.prompt_attempted),
        "Session identity changed"
    );
    if !execution.matches_session_directory(&command, &session) {
        if spec.continuation.is_some() && !execution.prompt_attempted {
            eprintln!("OpenCode continuation {}: session directory no longer matches the pinned worktree", command.id);
            if spec.role == factory_protocol::releases::AGENT_ROLE
                && session["location"]["directory"].as_str().is_some_and(|path| std::path::Path::new(path).is_absolute())
                && !client.active(&session_id).await?
            {
                return Ok(progress(&command, AgentPhase::Failed, factory_protocol::releases::AGENT_LOCATION_CHANGED));
            }
            return Ok(progress(&command, AgentPhase::Failed, WORKSPACE_IDENTITY_FAILURE));
        }
        anyhow::bail!("OpenCode session directory no longer matches the pinned worktree");
    }
    if initial_cancelled && !execution.prompt_attempted {
        record.agent.as_mut().unwrap().prompt_attempted = true;
        tokio::task::block_in_place(|| journal.save(record))?;
        return Ok(progress(&command, AgentPhase::Running, "Cancelled prompt skipped; preparing queued input"));
    }
    let mut scoped_mcp_update = false;
    if args.managed_opencode.is_some() {
        if let Some((factory, registration)) = factory {
            crate::managed_opencode::sync_project_knowledge(args, factory, registration, &command).await?;
            crate::managed_opencode::sync_values_grant(args, factory, registration, &command).await?;
        }
    }
    if !execution.prompt_attempted {
        let observed = session.get("permissions").filter(|value| !value.is_null());
        let scope = managed_mcp_denials();
        let guarded = observed.and_then(|rules| rules.as_array()).is_some_and(|rules| rules.starts_with(&scope));
        if guarded && args.managed_opencode.is_some() && !spec.read_only && !spec.discussion {
            prepend_mcp_denials(&mut permissions, &scope);
        }
        if !spec.discussion && (args.managed_opencode.is_some() || spec.repo_skills.is_some() || !skill_names.is_empty() || !mcp_names.is_empty())
            && permissions.as_ref() != observed
        {
            let mcp_change = if let Some(continuation) = &spec.continuation {
                let previous = journal.record(continuation.previous_command_id)?;
                let prior = previous.as_ref().filter(|prior| prior.command.session_root() == command.session_root()
                    && prior.command.stream_id == command.stream_id && prior.command.runner_id == command.runner_id
                    && prior.command.ownership_epoch == command.ownership_epoch
                    && (prior.archive.finished || prior.reported && (factory_protocol::directs::is_chat(&prior.command)
                        || journal.has_conversation_archive(prior.command.id))))
                    .and_then(|prior| prior.command.agent_spec.as_ref());
                if let Some(prior) = prior.filter(|prior| !prior.read_only && !spec.read_only) {
                    let old = crate::local_mcp::runtime_names(prior, args.id,
                        args.managed_opencode.is_some(), args.containment.is_some());
                    mcp_permission_change(&old, &mcp_names, observed, permissions.as_ref())
                } else { false }
            } else { false };
            if args.managed_opencode.is_some() && mcp_change {
                if !guarded { prepend_mcp_denials(&mut permissions, &scope); }
                scoped_mcp_update = true;
            } else if legacy_chat_permissions(spec, observed, permissions.as_ref()) {
                client.set_session_permissions(&session_id, permissions.as_ref().context("Chat permissions missing")?).await?;
            } else if args.managed_opencode.is_some() && (continuation_permission_upgrade(spec, &skill_names, &mcp_names, observed)
                || spec.read_only && spec.continuation.is_some() && legacy_read_only.as_ref() == observed) {
                client.set_session_permissions(&session_id, permissions.as_ref().context("Managed permissions missing")?).await?;
            } else {
                return Ok(progress(&command, AgentPhase::Failed, "OpenCode meldet abweichende Integrationsfreigaben; kein Prompt gesendet"));
            }
        }
        if !spec.factory_skills.is_empty() {
            let (factory, registration) = factory.context("Factory-Skill-Verbindung fehlt")?;
            ensure!(args.managed_opencode.is_some() && !spec.read_only && execution.runtime.is_none(), "Factory-Skills benötigen verwaltete OpenCode-Ausführung");
            let registration_path = args.opencode_registration.as_deref().context("OpenCode-Registrierung fehlt")?;
            let mut expected = Vec::with_capacity(spec.factory_skills.len());
            for (reference, id) in spec.factory_skills.iter().zip(&skill_names) {
                let bundle = factory.factory_skill_bundle(command.runner_id,registration,command.id,reference).await?;
                let path = match tokio::task::block_in_place(|| crate::factory_skills::install(registration_path,&bundle)) {
                    Ok(path) => path,
                    Err(_) => return Ok(progress(&command,AgentPhase::Failed,"Factory-Skill konnte nicht unverändert bereitgestellt werden")),
                };
                expected.push((id,path));
            }
            let catalog = client.repo_skill_paths(&execution.workspace.path).await?;
            let entries = catalog.as_array().context("Skill-Katalog fehlt")?;
            if expected.iter().any(|(id,path)| !entries.iter().any(|entry|
                entry["id"] == **id && entry["path"].as_str().is_some_and(|source| std::path::Path::new(source) == path)
            )) {
                return Ok(progress(&command,AgentPhase::Starting,"Wartet auf Factory-Skill-Katalog in OpenCode"));
            }
        }
        if let Some(ids) = &spec.repo_skills {
            if !ids.is_empty() {
                let catalog = client.repo_skill_paths(&execution.workspace.path).await?;
                let entries = catalog.as_array().context("Skill-Katalog fehlt")?;
                for id in ids {
                    let path = std::path::Path::new(&execution.workspace.path)
                        .join(".opencode/skills").join(id).join("SKILL.md");
                    if !entries.iter().any(|entry| entry["id"] == *id
                        && entry["path"].as_str().is_some_and(|source| std::path::Path::new(source) == path)) {
                        return Ok(progress(&command, AgentPhase::Failed, format!("Repo-Skill {id} fehlt in OpenCode oder stammt aus einer anderen Quelle")));
                    }
                }
            }
        }
        if let Some(continuation) = &spec.continuation {
            let previous = journal
                .record(continuation.previous_command_id)?
                .context("Continuation predecessor journal missing")?;
            let prior = previous
                .agent
                .as_ref()
                .context("Predecessor execution missing")?;
            let reviewer = spec.role == "reviewer";
            let same_review = same_review_intent(spec, &previous.command);
            let recovering_failure = allows_failed_predecessor(spec, &previous.command, &previous.result)
                || same_review && matches!(&previous.result, Some(CommandOutput::Agent { agent }) if agent.phase == AgentPhase::Failed);
            ensure!(
                previous.command.stream_id == command.stream_id
                    && previous.command.runner_id == command.runner_id
                    && previous.command.ownership_epoch == command.ownership_epoch
                    && previous.command.session_root() == command.session_root()
                    && (!reviewer || same_review)
                    && (matches!(previous.result,Some(CommandOutput::Agent {ref agent}) if matches!(agent.phase, AgentPhase::Succeeded | AgentPhase::Interrupted))
                        || session_stopped_without_result(&previous.result)
                        || recovering_failure)
                    && prior.endpoint == execution.endpoint
                    && same_continuation_workspace(&spec.role, &prior.workspace, &execution.workspace)
                    && prior.runtime == execution.runtime,
                "Continuation predecessor identity or completion differs"
            );
            let locally_captured = factory_protocol::interactive::background_archive(&previous.command)
                && previous.reported && journal.has_conversation_archive(previous.command.id);
            if !previous.archive.finished && !locally_captured && spec.discussion && spec.manual_turn
                // Older journals did not persist the discussion flag. The
                // server validates it on the pinned predecessor at admission.
                && previous.command.agent_spec.as_ref().is_some_and(|prior| prior.read_only)
                && matches!(&previous.result, Some(CommandOutput::Agent { agent }) if agent.phase == AgentPhase::Succeeded)
            {
                if let Some((factory, registration)) = factory {
                    crate::archive::backfill_record(factory, journal, args, registration, previous).await?;
                }
                return Ok(progress(&command, AgentPhase::Starting,
                    "Antwort eingereiht; die vorherige Antwort wird noch archiviert."));
            }
            let unsent = !prior.prompt_attempted
                && previous.command.agent_spec.as_ref().is_some_and(|spec| spec.continuation.is_some())
                && matches!(&previous.result, Some(CommandOutput::Agent { agent })
                    if agent.summary.starts_with(factory_protocol::releases::CONTINUATION_NOT_SENT));
            let native_chat = factory_protocol::directs::is_chat(&previous.command) && previous.reported;
            ensure!(previous.archive.finished || locally_captured || native_chat || unsent,
                "Continuation predecessor has neither a local capture nor a delivered archive");
            let waiting = refresh_session_questions(client, record).await?;
            tokio::task::block_in_place(|| journal.save(record))?;
            if let Some(progress) = continuation_busy(client, &command).await? {
                // The predecessor can be active precisely because a native
                // factory_handoff permission is awaiting its automatic reply.
                // Keep delivering questions while the next prompt is unsent;
                // otherwise both sides wait forever.
                return Ok(progress);
            }
            if waiting > 0 {
                return Ok(progress(&command, AgentPhase::Starting,
                    format!("OpenCode hat {waiting} offene Fragen oder Tool-Freigaben in {session_id}. Der Folgeprompt wurde noch nicht gesendet.")));
            }
            for kind in ["inbox", "form", "permission"] {
                ensure!(
                    client
                        .session_items(&session_id, kind)
                        .await?
                        .as_array()
                        .context("Invalid session items")?
                        .iter().all(|item| !blocks_session_completion(kind, item)),
                    "Session has pending work before continuation"
                );
            }
            let messages = client
                .session_items(&session_id, "message?type=assistant&order=desc&limit=1")
                .await?;
            let previous_assistant = messages
                .as_array()
                .context("Invalid assistant messages")?
                .first()
                .and_then(|m| m["id"].as_str())
                .map(String::from);
            ensure!(
                previous_assistant.is_some()
                    || matches!(&previous.result, Some(CommandOutput::Agent { agent }) if agent.phase == AgentPhase::Interrupted)
                    || session_stopped_without_result(&previous.result)
                    || recovering_failure,
                "Previous assistant missing"
            );
            record.agent.as_mut().unwrap().previous_assistant = previous_assistant;
            if scoped_mcp_update {
                client.set_session_permissions(&session_id, permissions.as_ref().context("Managed permissions missing")?).await?;
            }
            if !model_matches {
                let prior_spec = previous.command.agent_spec.as_ref().context("Previous model missing")?;
                ensure!(session["model"]["providerID"] == prior_spec.profile.provider_id
                    && session["model"]["id"] == prior_spec.profile.model_id,
                    "OpenCode model is neither the previous nor the selected model");
                client.set_session_model(&session_id, provider, model).await?;
            }
        }
        if spec.discussion && session.get("permissions") != permissions.as_ref() {
            ensure!(spec.continuation.is_some(), "OpenCode did not apply discussion permissions");
            client.set_session_permissions(&session_id, permissions.as_ref().context("Missing discussion rules")?).await?;
        }
        if spec.read_only && !spec.discussion {
            // The preflight above has either verified these exact rules or
            // replaced the verified legacy read-only rules for this continuation.
            ensure!(permissions.as_ref() == session.get("permissions")
                || args.managed_opencode.is_some() && spec.continuation.is_some()
                    && legacy_read_only.as_ref() == session.get("permissions"), "Read-only tool permissions changed");
        }
        // Older Runners archived each review as a one-shot decision. Reopen
        // only after checking the exact predecessor and read-only permissions.
        if spec.role == "reviewer" && spec.continuation.is_some()
            && session["time"]["archived"].as_u64().is_some_and(|time| time > 0)
        {
            client.set_session_archived(&session_id, false).await?;
        }
        let current = tokio::task::block_in_place(|| crate::publication::execution_workspace(journal, record, args, false));
        let current = match current {
            Ok(current) => current,
            Err(error) if spec.role == factory_protocol::releases::AGENT_ROLE => {
                eprintln!("Release Agent checkout verification for {} failed: {error:#}", command.id);
                return Ok(progress(&command, AgentPhase::Failed, factory_protocol::releases::AGENT_CHECKOUT_UNAVAILABLE));
            }
            Err(error) => return Err(error),
        };
        if !same_continuation_workspace(&spec.role, &execution.workspace, &current) {
            if spec.role == factory_protocol::releases::AGENT_ROLE {
                return Ok(progress(&command, AgentPhase::Failed, factory_protocol::releases::AGENT_CHECKOUT_UNAVAILABLE));
            }
            anyhow::bail!("Workspace identity changed before prompt");
        }
        // Mark cache ownership before filesystem writes, including partial preparation failures.
        let input_prompt = if agent_can_handoff(&command) {
            format!("{}\n{}", spec.prompt, factory_core::prompts::implementer_handoff(spec.manual_turn))
        } else if spec.role==factory_protocol::releases::AGENT_ROLE {
            let project=command.workspace_spec.as_ref().context("Project Engineer workspace missing")?.project_id;
            let cache=crate::project_checks::cache(args.workspace_root.as_deref().context("Runner workspace missing")?,project)?;
            format!("Runner-owned project tool/build cache: {}. Validation and Release receive this path as \
                FACTORY_PROJECT_CACHE. Install tools only in this cache or other project-local caches; \
                do not hardcode this machine-specific path into committed scripts.\n\n{}",
                crate::workspace::git_path(&cache)?,spec.prompt)
        } else { spec.prompt.clone() };
        record.agent.as_mut().unwrap().input_prompt = Some(input_prompt.clone());
        tokio::task::block_in_place(|| journal.save(record))?;
        let prompt = match tokio::task::block_in_place(|| {
            crate::input_files::restore_for_command(journal, std::path::Path::new(&current.path), &command)?;
            crate::input_files::prepare_for_command(std::path::Path::new(&current.path), &command, &input_prompt, &spec.files)
        }) {
            Ok(prompt) => prompt,
            Err(error) => {
                eprintln!("Input preparation for {} failed: {error:#}", command.id);
                return Err(error).context("Die Anhänge konnten im verwalteten Arbeitsbereich nicht bereitgestellt werden");
            }
        };
        if !mcp_names.is_empty() {
            // Optional authorization and transport run independently of delivery.
            startup.show("harness", "");
            // Preserve the exact prepared message before any registration write.
            record.agent.as_mut().unwrap().input_prompt = Some(prompt.clone());
            tokio::task::block_in_place(|| journal.save(record))?;
            register_prompt_mcps(client, record, factory).await?;
        }
        startup.show("send", "");
        admit_prepared_prompt_cancellable(client, journal, record, &prompt, factory, admission).await?;
        if interactive_admission {
            // The POST receipt is for the inbox, not delivery. Check the exact
            // message now, so a running turn needn't wait for another Runner poll.
            if let Some(message) = client.message(&session_id, &message_id).await? {
                validate_projected_prompt(&message, &prompt, spec)?;
                crate::startup::report_delivery(&mut record.command, &message, factory).await?;
                return Ok(progress(&command, AgentPhase::Running, "OpenCode received the prompt"));
            }
            return Ok(progress(&command, AgentPhase::Starting, factory_protocol::directs::PROMPT_DELIVERY_WAIT));
        }
        return Ok(progress(
            &command,
            if restartable_controller(spec) {
                AgentPhase::Starting
            } else { AgentPhase::Running },
            "Prompt durably admitted",
        ));
    }
    let message = client.message(&session_id, &message_id).await?;
    let prompt_created = message
        .as_ref()
        .and_then(|m| m.pointer("/time/created"))
        .and_then(|v| v.as_f64());
    let mut prompt_queued = false;
    let mut queued_created = None;
    let admitted = if initial_cancelled {
        true // Only other, unchanged prompts may now use this session.
    } else if let Some(message) = &message {
        validate_projected_prompt(message, execution.input_prompt.as_deref().unwrap_or(&spec.prompt), spec)?;
        crate::startup::report_delivery(&mut record.command, message, factory).await?;
        true
    } else {
        let inbox = client.session_items(&session_id, "inbox").await?;
        let pending = inbox
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == message_id);
        if let Some(pending) = pending {
            prompt_queued = true;
            queued_created = pending.pointer("/time/created").and_then(serde_json::Value::as_f64);
            ensure!(
                pending["payload"]["text"] == execution.input_prompt.as_deref().unwrap_or(&spec.prompt),
                "Inbox prompt differs"
            );
            ensure!(
                spec.images.is_empty()
                    || pending["payload"]["metadata"]["factory_images"]
                        == image_digest(&spec.images),
                "Inbox image prompt differs"
            );
            ensure!(
                spec.files.is_empty()
                    || pending["payload"]["metadata"]["factory_files"] == files_digest(&spec.files),
                "Inbox file prompt differs"
            );
        }
        false
    };
    let cancelling = tokio::task::block_in_place(|| journal.failed_inbox_cancellation_requested(command.id))?;
    if cancelling || execution.queued_prompt.is_none() && prompt_queued
        && failed_prompt_outcome(&session, queued_created, false)
        && !client.active(&session_id).await?
    {
        // Persist the cancellation outbox before touching native state. A crash
        // after DELETE must still finish this same command, never replay it.
        if !cancelling {
            tokio::task::block_in_place(|| journal.request_failed_inbox_cancellation(command.id))?;
        }
        client.cancel_inbox_prompt(&session_id, &message_id).await?;
        let inbox = client.session_items(&session_id, "inbox").await?;
        let delivered = client.message(&session_id, &message_id).await?;
        let queued = inbox.as_array().unwrap().iter().any(|item| item["id"] == message_id);
        match failed_inbox_resolution(queued, delivered.is_some()) {
            FailedInboxResolution::Delivered => {
                validate_projected_prompt(delivered.as_ref().unwrap(),
                    execution.input_prompt.as_deref().unwrap_or(&spec.prompt), spec)?;
                tokio::task::block_in_place(|| journal.clear_failed_inbox_cancellation(command.id))?;
                return Ok(progress(&command, AgentPhase::Running, "OpenCode delivered the prompt before inbox cancellation"));
            }
            FailedInboxResolution::Pending => return Ok(progress(&command, AgentPhase::Starting,
                "OpenCode failed before prompt delivery; cancelling its pending inbox item")),
            FailedInboxResolution::Cancelled => return Ok(progress(&command, AgentPhase::Failed,
                "OpenCode failed before prompt delivery; pending inbox item cancelled; prompt and worktree retained")),
        }
    }
    let waiting = refresh_session_questions(client, record).await?;
    if admitted {
        if let Some((factory, registration)) = factory {
            if !process_steering(factory,registration,record,client,&session_id).await {
                return Ok(progress(&command,AgentPhase::Running,
                    "Queue-Aktionen werden mit Factory und OpenCode abgeglichen; automatisches Starten wartet auf die Serverantwort"));
            }
            if let Some(next) = poll_followup(factory, registration, record, false).await? {
                let after=record.agent.as_ref().and_then(|e|e.queued_prompt).map_or(0,|(sequence,_)|sequence);
                let deliveries=factory.poll_prompt_delivery(command.runner_id,registration,command.id,
                    &PromptDeliveryPoll {ownership_epoch:command.ownership_epoch,after,observations:vec![]}).await?;
                if deliveries.iter().any(|s|s.sequence==next.sequence && s.requested==PromptDelivery::Cancel) {
                    // A withdrawal accepted before native admission must not
                    // submit the input merely to delete it afterwards. Persist
                    // the cursor first; reconciliation still checks for a native
                    // item left behind by a previously lost admission receipt.
                    record.agent.as_mut().unwrap().queued_prompt=Some((next.sequence,next.input.request_id));
                    record_idle_observation(journal,record,false)?;
                    tokio::task::block_in_place(||journal.save(record))?;
                    process_steering(factory,registration,record,client,&session_id).await;
                    return Ok(progress(&command,AgentPhase::Running,"Withdrawing the waiting prompt without resubmission"));
                }
                let current = tokio::task::block_in_place(|| crate::publication::execution_workspace(journal, record, args, false))?;
                ensure!(current == execution.workspace, "Workspace identity changed before queued prompt");
                if !next.input.files.is_empty() {
                    record.agent.as_mut().unwrap().input_batches.entry(files_digest(&next.input.files))
                        .or_insert_with(|| next.input.files.clone());
                    record.agent.as_mut().unwrap().inputs_cleaned = false;
                    tokio::task::block_in_place(|| journal.save(record))?;
                }
                let prepared = match tokio::task::block_in_place(|| {
                    crate::input_files::restore_for_command(journal, std::path::Path::new(&current.path), &command)?;
                    crate::input_files::prepare_for_command(std::path::Path::new(&current.path), &command, &next.input.prompt, &next.input.files)
                }) {
                    Ok(prompt) => prompt,
                    Err(error) => {
                        eprintln!("Queued input preparation for {} failed: {error:#}", command.id);
                        return Ok(progress(&command, AgentPhase::Unknown,
                            "Runner-Anhänge nicht verfügbar. Freien Speicher und Zugriffsrechte prüfen; Factory versucht die Bereitstellung erneut. Veränderte Kopien müssen vor einem Neustart gesichert werden."));
                    }
                };
                let prompt = record.agent.as_ref().unwrap().queued_input_prompt.as_ref()
                    .filter(|(request, _)| *request == next.input.request_id)
                    .map(|(_, text)| text.clone()).unwrap_or(prepared);
                record.agent.as_mut().unwrap().queued_input_prompt = Some((next.input.request_id, prompt.clone()));
                tokio::task::block_in_place(|| journal.save(record))?;
                record.agent.as_mut().unwrap().recovery=Some(factory_protocol::AgentRecoveryAction::DeliverFollowup);
                if let Err(error) = deliver_followup(client, &session_id, &next, &prompt).await {
                    record_idle_observation(journal, record, false)?;
                    return Ok(progress(&command, AgentPhase::Running,
                        format!("OpenCode-Zwischenprompt wird erneut zugestellt: {error:#}")));
                }
                record.agent.as_mut().unwrap().recovery=None;
                record.agent.as_mut().unwrap().queued_prompt = Some((next.sequence, next.input.request_id));
                record_idle_observation(journal, record, false)?;
                tokio::task::block_in_place(|| journal.save(record))?;
                process_steering(factory, registration, record, client, &session_id).await;
                return Ok(progress(&command, AgentPhase::Running, "Follow-up admitted to the OpenCode queue"));
            }
        }
    }
    if execution.queued_prompt.is_some() {
        record.agent.as_mut().unwrap().recovery = Some(factory_protocol::AgentRecoveryAction::DeliverFollowup);
        match resume_followups(client, &session_id, waiting).await {
            Ok(true) => {
                record.agent.as_mut().unwrap().recovery = None;
                record_idle_observation(journal, record, false)?;
                let summary = if waiting > 0 {
                    format!("Zwischenprompt wartet auf {waiting} offene OpenCode-Fragen/Berechtigungen")
                } else { "Zwischenprompt wird automatisch in derselben OpenCode-Session fortgesetzt".into() };
                return Ok(progress(&command, AgentPhase::Running, summary));
            }
            Ok(false) => record.agent.as_mut().unwrap().recovery = None,
            Err(error) => {
                record_idle_observation(journal, record, false)?;
                return Ok(progress(&command, AgentPhase::Running,
                    format!("OpenCode-Zwischenprompt wird erneut zugestellt: {error:#}")));
            }
        }
    }
    if queues_followups(&command) && prompt_queued {
        if tokio::task::block_in_place(||journal.initial_prompt_cancelled(command.id))? {
            client.cancel_inbox_prompt(&session_id,&message_id).await?;
            return Ok(progress(&command,AgentPhase::Running,"Cancelled prompt removed; queued prompts retained"));
        }
        client.resume_interactive_inbox(&session_id,waiting,|id| id==message_id).await?;
        record_idle_observation(journal, record, false)?;
        return Ok(progress(&command, if waiting>0 {AgentPhase::WaitingInput} else {AgentPhase::Starting},
            factory_protocol::directs::PROMPT_QUEUED_WAIT));
    }
    // Native recovery owns already delivered turns for EVERY role. An idle
    // projection while its durable claim is retained is not a stopped command
    // and must not trigger Factory's legacy implementation-continuation path.
    // Contained/external servers do not expose this managed-host contract.
    if args.managed_opencode.is_some() && execution.runtime.is_none() && admitted
        && client.native_recovery_pending(&session_id).await?
    {
        record_idle_observation(journal, record, false)?;
        return Ok(progress(&command, if waiting > 0 { AgentPhase::WaitingInput } else { AgentPhase::Finalizing },
            if waiting > 0 { "OpenCode wartet auf offene Fragen/Berechtigungen" }
            else { "OpenCode bindet den unterbrochenen Auftrag nativ wieder an; kein erneutes Senden" }));
    }
    // A provider/configuration failure can terminate before an assistant
    // message exists. Old native forms must not keep that failed turn in
    // WaitingInput forever. Bind the terminal receipt to this delivered prompt,
    // never to an older run or a follow-up still waiting in the inbox.
    if admitted && execution.queued_prompt.is_none()
        && failed_prompt_outcome(&session, prompt_created, prompt_queued)
        && !client.active(&session_id).await?
    {
        let messages = client.session_items(&session_id, "message?type=assistant&order=desc&limit=1").await?;
        let summary = if messages.as_array().and_then(|items| items.first()).filter(|message|
            message.pointer("/time/created").and_then(serde_json::Value::as_f64).zip(prompt_created)
                .is_some_and(|(reply, prompt)| reply >= prompt)).is_some_and(transient_provider_failure) {
            PROVIDER_INTERRUPTED_SUMMARY
        } else { "OpenCode execution failed; inspect session history" };
        record_idle_observation(journal, record, false)?;
        return Ok(progress(&command, AgentPhase::Failed, summary));
    }
    if waiting > 0 {
        record_idle_observation(journal, record, false)?;
        if interactive_admission && !admitted {
            return Ok(progress(&command, AgentPhase::Starting, factory_protocol::directs::PROMPT_HISTORY_WAIT));
        }
        return Ok(progress(
            &command,
            AgentPhase::WaitingInput,
            format!("{waiting} pending OpenCode questions/permissions; session {session_id}"),
        ));
    }
    if client.active(&session_id).await? {
        record_idle_observation(journal, record, false)?;
        if interactive_admission && !admitted {
            return Ok(progress(&command, AgentPhase::Starting, factory_protocol::directs::PROMPT_HISTORY_WAIT));
        }
        return Ok(progress(
            &command,
            AgentPhase::Running,
            "OpenCode execution active",
        ));
    }
    if prompt_queued {
        record_idle_observation(journal, record, false)?;
        return Ok(progress(&command, AgentPhase::Starting, factory_protocol::directs::PROMPT_QUEUED_WAIT));
    }
    if !admitted && restartable_controller(spec) {
        record.agent.as_mut().unwrap().recovery=Some(factory_protocol::AgentRecoveryAction::WaitForPromptReceipt);
        ensure!(session.get("permissions") == permissions.as_ref(),
            "Automatic controller recovery requires native tool-denied permissions");
        if record_idle_observation(journal, record, true)? {
            record_idle_observation(journal, record, false)?;
            // Repeat only the immutable, tool-denied review with its SAME
            // message ID. A lost reply is reconciled on the next step.
            record.agent.as_mut().unwrap().recovery=Some(factory_protocol::AgentRecoveryAction::DeliverPrompt);
            send_current_prompt(client,journal,&command,execution.input_prompt.as_deref().unwrap_or(&spec.prompt),
                factory,admission).await?;
            record.agent.as_mut().unwrap().recovery=None;
            return Ok(progress(&command, AgentPhase::Starting, "Controller-Prompt erneut bereitgestellt"));
        }
        return Ok(progress(&command, AgentPhase::Unknown,
            "Controller-Prompt fehlt in der inaktiven Session; automatische Wiederherstellung"));
    }
    if !admitted && interactive_admission {
        // A persisted HTTP attempt is not native admission. In particular a
        // continuation has older history, so pristine-worker recovery cannot
        // recover it. Reconcile again immediately before retrying the SAME ID.
        record.agent.as_mut().unwrap().recovery=Some(factory_protocol::AgentRecoveryAction::DeliverPrompt);
        let restored = if let Some(admission) = admission {
            admission.staging.store(true, std::sync::atomic::Ordering::SeqCst);
            client.reconcile_staged_prompt(&session_id, &message_id,
                execution.input_prompt.as_deref().unwrap_or(&spec.prompt), &spec.images, &spec.files, true).await
        } else {
            client.reconcile_materialized_prompt(&session_id, &message_id,
                execution.input_prompt.as_deref().unwrap_or(&spec.prompt), &spec.images, &spec.files).await
        };
        if admission.is_some() && tokio::task::block_in_place(||journal.initial_prompt_cancelled(command.id))? {
            client.cancel_inbox_prompt(&session_id,&message_id).await?;
            return Ok(progress(&command,AgentPhase::Running,"Cancelled prompt removed; queued prompts retained"));
        }
        record_idle_observation(journal, record, false)?;
        return match restored {
            Ok(delivered) => {
                record.agent.as_mut().unwrap().recovery=None;
                Ok(progress(&command, AgentPhase::Starting, if delivered {
                    factory_protocol::directs::PROMPT_DELIVERY_WAIT
                } else {
                    "OpenCode bearbeitet noch einen Turn; der gespeicherte Prompt wird danach erneut zugestellt"
                }))
            }
            Err(error) => Ok(progress(&command, AgentPhase::Starting,
                format!("Prompt-Zustellung fehlgeschlagen: {error:#}. Automatische Wiederholung mit derselben Nachrichten-ID; Text und Anhänge bleiben gespeichert."))),
        };
    }
    if !admitted {
        record.agent.as_mut().unwrap().recovery=Some(factory_protocol::AgentRecoveryAction::WaitForPromptReceipt);
        if pristine_worker(spec, &execution, &session)
            && client.session_items(&session_id, "message?limit=1").await?.as_array().unwrap().is_empty()
            && client.session_items(&session_id, "inbox").await?.as_array().unwrap().is_empty()
            && client.session_log_is_empty(&session_id).await?
        {
            if record_idle_observation(journal, record, true)? {
                record_idle_observation(journal, record, false)?;
                // Creation at sequence zero is allowed; later durable events
                // exclude this initial-delivery recovery.
                // Keep both the session and immutable message ID; never reset attempt flags.
                record.agent.as_mut().unwrap().recovery=Some(factory_protocol::AgentRecoveryAction::DeliverPrompt);
                send_current_prompt(client,journal,&command,execution.input_prompt.as_deref().unwrap_or(&spec.prompt),
                    factory,admission).await?;
                record.agent.as_mut().unwrap().recovery=None;
                return Ok(progress(&command, AgentPhase::Starting, "Initialer Prompt in leerer OpenCode-Session erneut bereitgestellt"));
            }
            return Ok(progress(&command, AgentPhase::Starting, "Initialer Prompt fehlt; automatische Zustellung nach kurzer Wartefrist"));
        }
        record_idle_observation(journal, record, false)?;
    }
    ensure!(
        admitted,
        "OpenCode hat den Prompt weder als Nachricht noch in seiner Inbox gespeichert"
    );
    let prompt_created = if let Some((_, request)) = execution.queued_prompt {
        let id = queued_prompt_message_id(request);
        // Inbox first: OpenCode can deliver an item between these reads.
        let inbox = client.session_items(&session_id, "inbox").await?;
        // A steered prompt can overtake older queued prompts. Keep the command
        // alive until those prompts are also delivered, not just the last admission.
        if inbox.as_array().unwrap().iter().any(|item| item["id"].as_str()
            .is_some_and(|id| id.starts_with("msg_factory_queue_"))) {
            return Ok(progress(&command, AgentPhase::Running, "Follow-up queued in OpenCode"));
        }
        let latest = client.message(&session_id, &id).await?.context("Queued prompt no longer in OpenCode inbox or history")?;
        Some(latest.pointer("/time/created").and_then(|v| v.as_f64()).context("Queued prompt time missing")?)
    } else {
        prompt_created
    };
    let messages = client
        .session_items(&session_id, "message?type=assistant&order=desc&limit=1")
        .await?;
    let session = if execution.queued_prompt.is_some() {
        // The first session/active reads may predate delivery of the last inbox
        // item. Re-read both after observing its projected message and reply.
        if client.active(&session_id).await? {
            record_idle_observation(journal, record, false)?;
            return Ok(progress(&command, AgentPhase::Running, "OpenCode execution active"));
        }
        client.session(&session_id).await?.context("OpenCode session missing after queued prompt")?
    } else {
        session
    };
    let last = messages.as_array().unwrap().first();
    let current_reply = (spec.continuation.is_none() && execution.queued_prompt.is_none())
        || last.is_some_and(
                |m| m["id"].as_str() != execution.previous_assistant.as_deref()
                    && m.pointer("/time/created")
                        .and_then(|v| v.as_f64())
                        .zip(prompt_created)
                        .is_some_and(|(reply, prompt)| reply >= prompt)
            );
    if current_reply && session["outcome"] == "failed" {
        if client.active(&session_id).await? {
            return Ok(progress(&command, AgentPhase::Running, "OpenCode execution active"));
        }
        if last.is_some_and(transient_provider_failure) {
            return Ok(progress(&command, AgentPhase::Failed,
                PROVIDER_INTERRUPTED_SUMMARY));
        }
        return Ok(progress(
            &command,
            AgentPhase::Failed,
            "OpenCode execution failed; inspect session history",
        ));
    }
    if let Some(last) = last.filter(|_| current_reply) {
        if session["outcome"] == "succeeded"
            && last["finish"] == "stop"
            && last
                .pointer("/time/completed")
                .is_some_and(|v| v.is_number())
        {
            let summary = last["content"]
                .as_array()
                .context("Assistant content missing")?
                .iter()
                .filter(|p| p["type"] == "text")
                .filter_map(|p| p["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n");
            if !final_response_follows_form(last, &summary, crate::questions::last_form_reply_boundary(record)) {
                return settle_inactive(journal, record, client, &command).await;
            }
            // Session and message reads are not atomic. A turn can resume
            // between the first active read and this terminal response.
            if client.active(&session_id).await? {
                return Ok(progress(&command, AgentPhase::Running, "OpenCode execution active"));
            }
            if !factory_protocol::directs::is_chat(&command)
                && (manual_session || spec.manual_turn || spec.discussion) {
                let session = client.session(&session_id).await?.context("OpenCode session missing")?;
                let signal = factory_opencode::turn_signal::TurnSignal::parse(&session["metadata"]["factory_turn_signal"]);
                let mut valid = None;
                if let Some(signal) = signal {
                    if let Some(source) = client.message(&session_id, &signal.message_id).await? {
                        if prompt_created.is_some_and(|prompt| signal.belongs_to_turn(&source, prompt, last)) {
                            valid = Some(signal);
                        }
                    }
                }
                match valid {
                    // Attention metadata describes what the user should do
                    // next, not whether OpenCode is still executing this
                    // turn. Both valid signals end an inactive, completed
                    // response. Native forms/permissions are handled above
                    // and continue to keep their actual waiter alive.
                    Some(_) => {}
                    None => {
                        let reply_id = last["id"].as_str().context("Assistant message ID missing")?;
                        let repair_id = format!("msg_factory_signal_{}", reply_id.trim_start_matches("msg_"));
                        client.prompt(&session_id, &repair_id,
                            "Factory turn metadata is missing or invalid. Correct it now using factory_turn_signal (idle or needs_input with a short reason). needs_input includes necessary answers, decisions, approvals and offered actions such as Intent/Release creation. Do not execute offered actions, repeat, shorten or replace your previous answer; it remains visible. This is a protocol repair in the same conversation, not a new user task.").await?;
                        return Ok(progress(&command, AgentPhase::Running, "Turn-Metadaten werden automatisch nachgeliefert"));
                    }
                }
            }
            // Byte-bound the wire result without splitting UTF-8 characters.
            let mut end = summary.len().min(24000);
            while !summary.is_char_boundary(end) {
                end -= 1;
            }
            return Ok(progress(
                &command,
                AgentPhase::Succeeded,
                summary[..end].to_string(),
            ));
        }
    }
    settle_inactive(journal, record, client, &command).await
}

async fn register_prompt_mcps(client: &OpenCodeClient, record: &mut Record,
    factory: Option<(&FactoryClient, RegistrationId)>) -> Result<()>
{
    record.agent.as_mut().context("Agent journal missing")?.mcp_retry_after_ms = 0;
    let execution = record.agent.as_ref().context("Agent journal missing")?;
    // Admission may already have succeeded even when its HTTP reply was lost.
    // Never re-register or reset the durable delivery boundary in that case.
    if execution.prompt_attempted { return Ok(()); }
    crate::local_mcp::configure(client, &execution.workspace.path, factory, &record.command).await?;
    Ok(())
}

#[cfg(test)]
async fn admit_prepared_prompt(client: &OpenCodeClient, journal: &Journal, record: &mut Record, prompt: &str) -> Result<()> {
    admit_prepared_prompt_cancellable(client, journal, record, prompt, None, None).await
}

async fn admit_prepared_prompt_cancellable(client: &OpenCodeClient, journal: &Journal, record: &mut Record,
    prompt: &str, factory: Option<(&FactoryClient, RegistrationId)>, admission: Option<&PromptAdmission>) -> Result<()> {
    let execution = record.agent.as_mut().context("Agent journal missing")?;
    if execution.prompt_attempted { return Ok(()); }
    execution.input_prompt = Some(prompt.to_owned());
    execution.prompt_attempted = true;
    execution.recovery = Some(factory_protocol::AgentRecoveryAction::DeliverPrompt);
    tokio::task::block_in_place(|| journal.save(record))?;
    send_current_prompt(client,journal,&record.command,prompt,factory,admission).await?;
    record.agent.as_mut().unwrap().recovery = None;
    Ok(())
}

async fn send_current_prompt(client: &OpenCodeClient, journal: &Journal, command: &RunnerCommand,
    prompt: &str, factory: Option<(&FactoryClient, RegistrationId)>, admission: Option<&PromptAdmission>) -> Result<()> {
    let spec = command.agent_spec.as_ref().context("Agent spec missing")?;
    let session = command.session_id();
    let message = agent_message_id(command.id);
    if let Some(admission) = admission {
        admission.staging.store(true, std::sync::atomic::Ordering::SeqCst);
        client.stage_materialized_prompt(&session, &message, prompt, &spec.images, &spec.files).await?;
        if admission.cancelled.load(std::sync::atomic::Ordering::SeqCst)
            || tokio::task::block_in_place(||journal.initial_prompt_cancelled(command.id))? {
            client.cancel_inbox_prompt(&session,&message).await?;
            return Ok(());
        }
        if let Some((factory, registration)) = factory {
            if factory.poll_session_interrupt(command.runner_id,registration,command.id,
                &factory_protocol::SessionInterruptPoll {ownership_epoch:command.ownership_epoch,settled:None,native_session_present:None}).await?.is_some() {
                return Ok(()); // The next priority pass settles and removes this item.
            }
        }
        // Wake only after the staging receipt and the final cancellation read.
        client.steer_inbox_prompt(&session, &message).await?;
        admission.staging.store(false, std::sync::atomic::Ordering::SeqCst);
    } else {
        client.prompt_with_materialized_files(&session, &message, prompt, &spec.images, &spec.files, false).await?;
    }
    Ok(())
}

fn same_review_intent(spec: &AgentSpec, previous: &RunnerCommand) -> bool {
    spec.role == "reviewer" && spec.read_only && !spec.discussion && !spec.manual_turn
        && spec.review_of.is_some() && previous.agent_spec.as_ref().is_some_and(|prior|
            prior.role == spec.role && prior.read_only && !prior.discussion && !prior.manual_turn
                && prior.review_of == spec.review_of)
}

#[test]
fn manual_continue_after_provider_failure_preserves_role_and_completion_guards() {
    let mut previous: RunnerCommand = serde_json::from_value(serde_json::json!({
        "id":CommandId::new(), "stream_id":StreamId::new(), "runner_id":RunnerId::new(),
        "ownership_epoch":1, "kind":"run_agent", "state":"failed", "created_unix_ms":1,
        "agent_spec":{"prompt":"Original request", "profile":ExecutionProfile::default()}
    })).unwrap();
    let result = Some(CommandOutput::Agent { agent: AgentProgress {
        session_id: previous.session_id(), message_id: agent_message_id(previous.id),
        phase: AgentPhase::Failed, summary: "OpenCode execution failed; inspect session history".into(),
    }});
    let mut spec = previous.agent_spec.clone().unwrap();
    spec.prompt = "continue".into();
    spec.manual_turn = true;
    assert!(allows_failed_predecessor(&spec, &previous, &result));
    assert!(!allows_failed_predecessor(&spec, &previous, &None));
    spec.manual_turn = false;
    assert!(!allows_failed_predecessor(&spec, &previous, &result));
    spec.prompt = INTENT_RECOVERY_PROMPT.into();
    assert!(allows_failed_predecessor(&spec, &previous, &result));
    previous.agent_spec.as_mut().unwrap().role = MERGER_ROLE.into();
    assert!(!allows_failed_predecessor(&spec, &previous, &result));
    previous.agent_spec.as_mut().unwrap().role.clear();
    previous.agent_spec.as_mut().unwrap().read_only = true;
    assert!(!allows_failed_predecessor(&spec, &previous, &result));
}

fn failed_prompt_outcome(session: &serde_json::Value, prompt_created: Option<f64>, queued: bool) -> bool {
    if queued || session["outcome"] != "failed" { return false; }
    let idle = session.pointer("/time/idle").and_then(serde_json::Value::as_f64);
    prompt_created.zip(idle).is_some_and(|(prompt, idle)| idle >= prompt
        && session.pointer("/time/busy").and_then(serde_json::Value::as_f64).is_none_or(|busy| busy <= idle))
}

#[derive(Debug, PartialEq, Eq)]
enum FailedInboxResolution { Pending, Delivered, Cancelled }

fn failed_inbox_resolution(queued: bool, delivered: bool) -> FailedInboxResolution {
    if delivered { FailedInboxResolution::Delivered }
    else if queued { FailedInboxResolution::Pending }
    else { FailedInboxResolution::Cancelled }
}

#[test]
fn failed_inbox_cancellation_reconciles_delivery_races_and_never_replays_the_prompt() {
    assert_eq!(failed_inbox_resolution(true, false), FailedInboxResolution::Pending);
    assert_eq!(failed_inbox_resolution(false, false), FailedInboxResolution::Cancelled);
    for queued in [true, false] {
        assert_eq!(failed_inbox_resolution(queued, true), FailedInboxResolution::Delivered);
    }
    let session = serde_json::json!({"outcome":"failed","time":{"busy":10,"idle":20}});
    assert!(failed_prompt_outcome(&session, Some(11.0), false), "failure after inbox admission");
    assert!(!failed_prompt_outcome(&session, Some(21.0), false), "a newer queued prompt must not inherit an older failure");
}

#[test]
fn failed_turn_without_an_assistant_ends_only_its_delivered_prompt() {
    let mut session = serde_json::json!({"outcome":"failed","time":{"busy":10,"idle":20}});
    assert!(failed_prompt_outcome(&session, Some(10.0), false));
    assert!(!failed_prompt_outcome(&session, Some(21.0), false));
    assert!(!failed_prompt_outcome(&session, Some(10.0), true));
    assert!(!failed_prompt_outcome(&session, None, false));
    session["time"]["busy"] = serde_json::json!(30);
    assert!(!failed_prompt_outcome(&session, Some(10.0), false), "a newer execution must not inherit the previous failure");
    session["time"]["busy"] = serde_json::json!(10);
    for outcome in ["succeeded", "interrupted"] {
        session["outcome"] = serde_json::json!(outcome);
        assert!(!failed_prompt_outcome(&session, Some(10.0), false));
    }
}

fn transient_provider_failure(message: &serde_json::Value) -> bool {
    let error = &message["error"];
    let text = error["message"].as_str().or_else(|| error.as_str()).unwrap_or_default();
    if matches!(error["status"].as_u64(),Some(502|503|504))
        && error["type"].as_str().is_some_and(|kind|kind.starts_with("provider.")) {
        return true;
    }
    text.contains("Provider request failed with HTTP")
        && (text.contains("HTTP 404: 404 page not found")
            || [502, 503, 504].iter().any(|status| text.contains(&format!("HTTP {status}:"))))
}

#[test]
fn rollout_provider_errors_are_recoverable_but_model_and_auth_errors_are_not() {
    assert!(transient_provider_failure(&serde_json::json!({"error":{
        "type":"provider.internal","status":503,"message":"Factory model access not ready"}})));
    for text in ["Provider request failed with HTTP 404: 404 page not found",
        "Provider request failed with HTTP 503: unavailable"] {
        assert!(transient_provider_failure(&serde_json::json!({"error":{"message":text}})));
    }
    for text in ["Provider request failed with HTTP 404: model not found",
        "Provider request failed with HTTP 401: unauthorized", "Tool returned HTTP 503: unavailable"] {
        assert!(!transient_provider_failure(&serde_json::json!({"error":{"message":text}})));
    }
}

async fn settle_inactive(
    journal: &Journal, record: &mut Record, client: &OpenCodeClient, command: &RunnerCommand,
) -> Result<AgentProgress> {
    // A confirmed answer can briefly disappear before execution becomes active.
    if crate::questions::recently_answered(record) {
        record_idle_observation(journal, record, false)?;
        return Ok(progress(command, AgentPhase::Running, "OpenCode resuming after a confirmed answer"));
    }
    if record_idle_observation(journal, record, true)? {
        let session = command.session_id();
        if command.agent_spec.as_ref().is_some_and(|spec|
            factory_protocol::directs::is_manual_role(&spec.role) || spec.manual_turn) {
            let message = record.agent.as_ref().and_then(|e| e.queued_prompt)
                .map_or_else(||agent_message_id(command.id),|(_,request)|queued_prompt_message_id(request));
            use factory_opencode::InteractiveTurn;
            match client.observe_interactive_turn(&session, &message).await? {
                InteractiveTurn::Interrupted | InteractiveTurn::Stopped => return Ok(progress(command, AgentPhase::Failed,
                    format!("{SESSION_STOPPED_PREFIX}\nOpenCode execution stopped; session, history and worktree retained. Queued prompts continue automatically."))),
                InteractiveTurn::Failed => return Ok(progress(command, AgentPhase::Failed,
                    "OpenCode execution failed; session and worktree retained")),
                InteractiveTurn::NeedsInput => return Ok(progress(command, AgentPhase::WaitingInput,
                    "OpenCode is waiting for an answer")),
                InteractiveTurn::Working => return Ok(progress(command, AgentPhase::Running,
                    "OpenCode execution active")),
                InteractiveTurn::Recovering | InteractiveTurn::Delivering =>
                    return Ok(progress(command, AgentPhase::Finalizing,
                    "Reconciling the native turn result; automatic retry")),
                // Native success alone cannot bypass the Runner's attention /
                // handoff contract. Its bounded settlement below still applies.
                InteractiveTurn::Succeeded => {}
            }
        }
        for kind in ["inbox", "form", "permission"] {
            // A synthetic steer notification is background context, not a
            // pending user prompt. It cannot keep an idle turn alive forever.
            if client.session_items(&session, kind).await?
                .as_array().context("Invalid session items")?.iter().any(|item|
                    blocks_session_completion(kind, item))
            {
                record_idle_observation(journal, record, false)?;
                return Ok(progress(command, AgentPhase::Finalizing,
                    "OpenCode has pending session items; checking their status"));
            }
        }
        if client.active(&session).await? {
            record_idle_observation(journal, record, false)?;
            return Ok(progress(command, AgentPhase::Running, "OpenCode execution active"));
        }
        return Ok(progress(command, AgentPhase::Failed,
            format!("{SESSION_STOPPED_PREFIX}\nOpenCode session stopped without a final response; worktree retained.")));
    }
    Ok(progress(command, AgentPhase::Finalizing, "OpenCode session is idle; checking for a final response"))
}
fn same_continuation_workspace(role: &str, prior: &Workspace, current: &Workspace) -> bool {
    // The Release Agent uses the live checkout. Its base_commit is the HEAD
    // observed at the start of each turn, not a pinned worktree base.
    if role == factory_protocol::releases::AGENT_ROLE {
        prior.path == current.path && prior.branch == current.branch
    } else {
        prior == current
    }
}

#[test]
fn release_continuation_accepts_a_new_head_in_the_same_checkout() {
    let prior = Workspace { path: "/repo".into(), branch: "main".into(), base_commit: "old".into() };
    let mut current = Workspace { base_commit: "new".into(), ..prior.clone() };
    let role = factory_protocol::releases::AGENT_ROLE;
    assert!(same_continuation_workspace(role, &prior, &current));
    assert!(!same_continuation_workspace("implementer", &prior, &current));
    current.branch = "other".into();
    assert!(!same_continuation_workspace(role, &prior, &current));
    current.branch = prior.branch.clone();
    current.path = "/other".into();
    assert!(!same_continuation_workspace(role, &prior, &current));
}

fn blocks_session_completion(kind: &str, item: &serde_json::Value) -> bool {
    kind != "inbox" || item["type"] != "synthetic" || item["delivery"] != "steer"
}

#[test]
fn synthetic_steer_does_not_block_completion_or_continuation() {
    assert!(!blocks_session_completion("inbox", &serde_json::json!({"type":"synthetic","delivery":"steer"})));
    assert!(blocks_session_completion("inbox", &serde_json::json!({"type":"user","delivery":"steer"})));
    assert!(blocks_session_completion("inbox", &serde_json::json!({"type":"synthetic","delivery":"queue"})));
    assert!(blocks_session_completion("form", &serde_json::json!({})));
}
fn final_response_follows_form(message: &serde_json::Value, summary: &str, boundary: Option<u64>) -> bool {
    boundary.is_none_or(|boundary| {
        !summary.trim().is_empty() && message.pointer("/time/created").and_then(|v| v.as_f64())
            .is_some_and(|created| created >= boundary as f64)
    })
}

fn managed_mcp_denials() -> Vec<serde_json::Value> {
    ["yf-", "yfr-"].into_iter().flat_map(|prefix| [
        serde_json::json!({"action":format!("{prefix}*_*"),"resource":"*","effect":"deny"}),
        serde_json::json!({"action":"opencode_list_mcp_resources","resource":format!("{prefix}*"),"effect":"deny"}),
        serde_json::json!({"action":"opencode_read_mcp_resource","resource":format!("{prefix}*"),"effect":"deny"}),
    ]).collect()
}

fn project_knowledge_permission() -> serde_json::Value {
    serde_json::json!({"action":factory_protocol::project_knowledge::TOOL,"resource":"*","effect":"allow"})
}

fn chat_analysis_permissions() -> Vec<serde_json::Value> {
    factory_protocol::settings_values::ANALYSIS_TOOLS.iter()
        .copied()
        .chain(factory_protocol::settings_values::TOOLS[..2].iter().copied())
        .chain([factory_protocol::project_knowledge::TOOL, "factory_list_runners", "factory_runner_logs"])
        .map(|action| serde_json::json!({"action":action,"resource":"*","effect":"allow"})).collect()
}

fn prepend_mcp_denials(permissions: &mut Option<serde_json::Value>, scope: &[serde_json::Value]) {
    let mut rules = scope.to_vec();
    if let Some(serde_json::Value::Array(existing)) = permissions.take() { rules.extend(existing); }
    *permissions = Some(serde_json::Value::Array(rules));
}

fn mcp_permission_change(old: &[String], new: &[String], observed: Option<&serde_json::Value>, desired: Option<&serde_json::Value>) -> bool {
    fn split(names: &[String], rules: Option<&serde_json::Value>) -> Option<Vec<serde_json::Value>> {
        let scope = factory_opencode::session_permissions(false, None, &[], names, false);
        let rules = match rules { Some(rules) => rules.as_array()?.as_slice(), None => &[] };
        let denials = managed_mcp_denials();
        let mut rules = rules.strip_prefix(denials.as_slice()).unwrap_or(rules).to_vec();
        if let Some(scope) = scope.as_ref().and_then(|rules| rules.as_array()) {
            for rule in scope {
                let position = rules.iter().position(|candidate| candidate == rule)?;
                rules.remove(position);
            }
        }
        Some(rules)
    }
    old != new && split(old,observed).zip(split(new,desired)).is_some_and(|(old,new)| old == new)
}

fn legacy_chat_permissions(spec: &AgentSpec, observed: Option<&serde_json::Value>, desired: Option<&serde_json::Value>) -> bool {
    if spec.role != factory_protocol::directs::ROLE || spec.continuation.is_none() || spec.read_only { return false; }
    let Some(mut legacy) = desired.and_then(|rules| rules.as_array()).cloned() else { return false; };
    // Upgrade only exact generated Chat rules, preserving all other boundaries.
    for rule in chat_analysis_permissions() {
        if let Some(position) = legacy.iter().position(|candidate| *candidate == rule) {
            legacy.remove(position);
        }
    }
    if observed == Some(&serde_json::Value::Array(legacy.clone())) { return true; }
    let Some(mut legacy) = desired.and_then(|rules| rules.as_array()).cloned() else { return false; };
    let Some(position) = legacy.iter().position(|rule| rule["action"] == factory_protocol::directs::INTENT_APPROVAL) else { return false; };
    // Older Chat sessions denied the native question tool. Recognize only that
    // exact generated ruleset; retain every other tool and MCP boundary.
    legacy.insert(position, serde_json::json!({"action":"question","resource":"*","effect":"deny"}));
    if observed == Some(&serde_json::Value::Array(legacy.clone())) { return true; }
    for rule in chat_analysis_permissions() {
        if let Some(position) = legacy.iter().position(|candidate| *candidate == rule) {
            legacy.remove(position);
        }
    }
    observed == Some(&serde_json::Value::Array(legacy))
}

fn continuation_permission_upgrade(
    spec: &AgentSpec,
    skills: &[String],
    mcps: &[String],
    observed: Option<&serde_json::Value>,
) -> bool {
    if spec.continuation.is_none() || spec.read_only {
        return false;
    }
    let matches = |expected: Option<serde_json::Value>| {
        expected.as_ref() == observed
            || (expected.is_none() && observed.is_some_and(|v| v.as_array().is_some_and(Vec::is_empty)))
    };
    // Only add the scoped handoff action to an exactly known existing ruleset;
    // never replace arbitrary user permissions or upgrade another agent role.
    if spec.factory_handoff && !spec.discussion && matches!(spec.role.as_str(), "" | "implementer")
        && matches(factory_opencode::session_permissions(
        false, spec.repo_skills.as_deref(), skills, mcps, true,
    )) {
        return true;
    }
    if skills.is_empty() && matches(factory_opencode::session_permissions(
        false, spec.repo_skills.as_deref(), &[], mcps, false,
    )) {
        return true;
    }
    // An older session may not yet have a repo allowlist. Only replace a
    // verified known old ruleset, and only with an empty repo allowlist.
    spec.repo_skills.as_ref().is_some_and(Vec::is_empty)
        && (matches(factory_opencode::session_permissions(false, None, skills, mcps, true))
            || (skills.is_empty()
                && matches(factory_opencode::session_permissions(false, None, &[], mcps, false))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn active_predecessor_is_not_failed_interrupted_or_given_another_prompt() {
        use axum::{routing::get, Json, Router};
        use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
        let command: RunnerCommand = serde_json::from_value(serde_json::json!({
            "id":CommandId::new(), "stream_id":StreamId::new(), "runner_id":RunnerId::new(),
            "ownership_epoch":1, "kind":"run_agent", "state":"accepted", "created_unix_ms":1,
            "agent_spec":{"prompt":"Continue existing work", "profile":ExecutionProfile::default()}
        })).unwrap();
        let session = command.session_id();
        let active = Arc::new(AtomicBool::new(true));
        let observed = active.clone();
        let permission = serde_json::json!({"id":"per_handoff","action":FACTORY_HANDOFF_ACTION,
            "source":{"type":"tool","messageID":"msg_previous","id":"call_handoff"},
            "resources":["call_handoff"],"metadata":{"factory_handoff":{}}});
        let endpoint = format!("/api/session/{session}");
        let app = Router::new().route(&format!("{endpoint}/form"),
            get(|| async { Json(serde_json::json!({"data":[]})) }))
        .route(&format!("{endpoint}/permission"),
            get(move || { let permission = permission.clone();
                async move { Json(serde_json::json!({"data":[permission]})) } }))
        .route("/api/session/active", get(move || {
            let data = if observed.load(Ordering::SeqCst) {
                serde_json::json!({session.clone(): {}})
            } else { serde_json::json!({}) };
            async move { Json(serde_json::json!({"data":data})) }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = OpenCodeClient::from_credentials(
            format!("http://{}", listener.local_addr().unwrap()), "test".into()).unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(&dir.path().join("journal.db"), "http://localhost:7432", command.runner_id).unwrap();
        let mut record = journal.receive(command.clone()).unwrap();
        for _ in 0..3 {
            let result = continuation_busy(&client, &command).await.unwrap().unwrap();
            assert_eq!(result.phase, AgentPhase::Starting);
            assert!(result.summary.contains(&command.session_id()));
            assert_eq!(refresh_session_questions(&client, &mut record).await.unwrap(), 1);
            let question = &record.question_snapshot.as_ref().unwrap()[0];
            assert_eq!(question.payload["action"], FACTORY_HANDOFF_ACTION);
            assert_eq!(question.payload["source"]["messageID"], "msg_previous");
            assert!(record.agent.is_none(), "No prompt/session admission may be fabricated");
        }
        active.store(false, Ordering::SeqCst);
        assert!(continuation_busy(&client, &command).await.unwrap().is_none());
        assert_eq!(refresh_session_questions(&client, &mut record).await.unwrap(), 1,
            "A native restart must not hide the permission that still needs its automatic reply");
        server.abort();
    }

    #[test]
    fn mcp_change_requires_known_prior_scope_and_preserves_other_rules() {
        let names = |name: &str| vec![name.to_owned()];
        let old = names("old");
        let new = names("new");
        let extra = serde_json::json!({"action":"shell","resource":"*","effect":"ask"});
        let permissions = |names: &[String]| {
            let mut rules = factory_opencode::session_permissions(false,None,&[],names,true).unwrap();
            rules.as_array_mut().unwrap().push(extra.clone());
            rules
        };
        assert!(mcp_permission_change(&old,&new,Some(&permissions(&old)),Some(&permissions(&new))));
        assert!(mcp_permission_change(&old,&[],Some(&permissions(&old)),Some(&permissions(&[]))));
        let mut guarded = Some(permissions(&old));
        prepend_mcp_denials(&mut guarded, &managed_mcp_denials());
        assert!(mcp_permission_change(&old,&[],guarded.as_ref(),Some(&permissions(&[]))));
        assert!(!mcp_permission_change(&old,&new,Some(&permissions(&new)),Some(&permissions(&new))));
        let mut unrelated = permissions(&old);
        unrelated.as_array_mut().unwrap().pop();
        assert!(!mcp_permission_change(&old,&new,Some(&unrelated),Some(&permissions(&new))));
    }
    use axum::{
        extract::{Request, State},
        response::IntoResponse,
        Json, Router,
    };
    use serde_json::json;
    use std::{
        path::PathBuf,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
    };

    #[tokio::test]
    async fn followup_factory_queue_fences_completion_and_reuses_the_saved_cursor() {
        use axum::{http::StatusCode, routing::post};
        let next = QueuedSessionPrompt { sequence: 17, input: factory_protocol::PromptSession {
            request_id: RequestId::new(), prompt: "Arrived at turn completion".into(),
            images: vec![], files: vec![],
        }};
        let expected = next.clone();
        let fail = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let fail_request = fail.clone();
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let app = Router::new().route("/v1/runners/{runner}/commands/{command}/prompt-queue",
            post(move |Json(poll): Json<SessionPromptQueuePoll>| {
                let expected = expected.clone();
                let failed = fail_request.swap(false, Ordering::SeqCst);
                observed.fetch_add(1, Ordering::SeqCst);
                async move {
                    if failed { return StatusCode::SERVICE_UNAVAILABLE.into_response(); }
                    assert_eq!(poll.ownership_epoch, 1);
                    assert!(poll.after == 0 || poll.after == expected.sequence);
                    // This is the transaction boundary: an arrival before the
                    // seal must be returned even when sealing was requested.
                    Json(if poll.after == 0 { Some(expected) } else { None }).into_response()
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let factory = FactoryClient::new(&format!("http://{}", listener.local_addr().unwrap()), &"t".repeat(32)).unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut record: Record = serde_json::from_value(json!({
            "command": {
                "id":CommandId::new(), "stream_id":StreamId::new(), "runner_id":RunnerId::new(),
                "ownership_epoch":1, "kind":"run_agent", "state":"accepted", "created_unix_ms":1,
                "agent_spec":{"prompt":"Original request", "manual_turn":true, "profile":ExecutionProfile::default()}
            },
            "ack_request":RequestId::new(), "result_request":RequestId::new(), "result":null, "reported":false,
            "agent": {
                "workspace":{"path":"/prepared","branch":"factory/test","base_commit":"a".repeat(40)},
                "endpoint":"http://localhost", "session_attempted":true, "prompt_attempted":true
            }
        })).unwrap();
        let registration = RegistrationId::new();
        assert!(seal_followups(&factory, registration, &record).await.is_err(),
            "A failed poll must not authorize completion");
        assert!(!seal_followups(&factory, registration, &record).await.unwrap(),
            "An accepted prompt racing with completion keeps the command alive");
        let queued = poll_followup(&factory, registration, &record, false).await.unwrap().unwrap();
        assert_eq!(queued.input.request_id, next.input.request_id, "Retry returns the same request");
        record.agent.as_mut().unwrap().queued_prompt = Some((queued.sequence, queued.input.request_id));
        // The serialized execution is the journal's restart state. Inbox
        // delivery remains independently recoverable by the native wake test.
        let restarted: Record = serde_json::from_slice(&serde_json::to_vec(&record).unwrap()).unwrap();
        assert!(poll_followup(&factory, registration, &restarted, false).await.unwrap().is_none());
        assert!(seal_followups(&factory, registration, &restarted).await.unwrap());
        assert_eq!(calls.load(Ordering::SeqCst), 5);
        server.abort();
    }

    #[tokio::test]
    async fn followup_resumes_after_turn_end_and_restart_without_resubmitting() {
        use axum::{extract::Path, http::StatusCode, routing::{get, patch, post}};
        #[derive(Default)]
        struct Native {
            active: bool,
            inbox: Vec<serde_json::Value>,
            delivered: Vec<serde_json::Value>,
            patches: usize,
            wakes: usize,
            fail_before: bool,
            fail_after: bool,
            deliver_race: bool,
        }
        let first = queued_prompt_message_id(RequestId::new());
        let second = queued_prompt_message_id(RequestId::new());
        let native = Arc::new(std::sync::Mutex::new(Native {
            active: true,
            inbox: vec![
                json!({"id":"msg_unrelated","type":"user","delivery":"queue"}),
                json!({"id":first,"type":"user","delivery":"queue","payload":{"text":"first"}}),
                json!({"id":second,"type":"user","delivery":"queue","payload":{"text":"second"}}),
            ],
            ..Default::default()
        }));
        let app = Router::new()
            .route("/api/session/active", get({
                let native = native.clone();
                move || { let active = native.lock().unwrap().active; async move {
                    Json(json!({"data":if active { json!({"ses_test":{}}) } else { json!({}) }}))
                }}
            }))
            .route("/api/session/ses_test/inbox", get({
                let native = native.clone();
                move || { let inbox = native.lock().unwrap().inbox.clone(); async move {
                    Json(json!({"data":inbox}))
                }}
            }))
            .route("/api/session/ses_test/form", get(||async {Json(json!({"data":[]}))}))
            .route("/api/session/ses_test/permission", get(||async {Json(json!({"data":[]}))}))
            .route("/api/session/ses_test/prompt", post({
                let native = native.clone();
                move |Json(body): Json<serde_json::Value>| async move {
                    let mut state = native.lock().unwrap();
                    let item = state.inbox.iter().find(|item| item["id"] == body["id"])
                        .expect("Wake must reconcile an existing prompt").clone();
                    assert_eq!(item["payload"]["text"], body["text"]);
                    assert_eq!(body["resume"], true);
                    state.wakes += 1;
                    state.active = true;
                    Json(json!({"data":item}))
                }
            }))
            .route("/api/session/ses_test/message/{id}", get({
                let native = native.clone();
                move |Path(id): Path<String>| { let item = native.lock().unwrap().delivered.iter()
                    .find(|m| m["id"] == id).cloned(); async move {
                    match item {
                        Some(item) => Json(json!({"data":item})).into_response(),
                        None => StatusCode::NOT_FOUND.into_response(),
                    }
                }}
            }))
            .route("/api/session/ses_test/inbox/{id}", patch({
                let native = native.clone();
                move |Path(id): Path<String>, Json(body): Json<serde_json::Value>| async move {
                    assert_eq!(body, json!({"delivery":"steer"}));
                    let mut state = native.lock().unwrap();
                    assert!(!state.active, "Normal Send must not steer an active turn");
                    state.patches += 1;
                    if std::mem::take(&mut state.fail_before) { return StatusCode::SERVICE_UNAVAILABLE; }
                    let index = state.inbox.iter().position(|m| m["id"] == id).unwrap();
                    if state.inbox[index]["delivery"] == "steer" { return StatusCode::CONFLICT; }
                    if std::mem::take(&mut state.deliver_race) {
                        let item = state.inbox.remove(index);
                        state.delivered.push(item);
                        return StatusCode::NOT_FOUND;
                    }
                    state.inbox[index]["delivery"] = json!("steer");
                    if std::mem::take(&mut state.fail_after) { return StatusCode::SERVICE_UNAVAILABLE; }
                    state.active = true;
                    StatusCode::NO_CONTENT
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let registration = dir.path().join("registration.json");
        std::fs::write(&registration, json!({"url":format!("http://{}", listener.local_addr().unwrap()),
            "password":"test"}).to_string()).unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = OpenCodeClient::from_registration(&registration).unwrap();
        assert!(resume_followups(&client, "ses_test", 0).await.unwrap());
        assert_eq!(native.lock().unwrap().patches, 0, "Queue during the running turn");
        // The turn finishes after admission. The durable inbox, not a local
        // notification or the last assistant response, drives the next step.
        native.lock().unwrap().active = false;
        assert!(resume_followups(&client, "ses_test", 1).await.unwrap());
        assert_eq!(native.lock().unwrap().patches, 0, "Expose real forms without bypassing them");
        native.lock().unwrap().fail_before = true;
        assert!(resume_followups(&client, "ses_test", 0).await.is_err());
        native.lock().unwrap().fail_after = true;
        assert!(resume_followups(&client, "ses_test", 0).await.is_err());
        drop(client);
        let client = OpenCodeClient::from_registration(&registration).unwrap();
        assert!(resume_followups(&client, "ses_test", 0).await.unwrap());
        {
            let mut state = native.lock().unwrap();
            assert_eq!(state.patches, 2, "Only queue -> steer is a native transition");
            assert_eq!(state.wakes, 1, "A lost transition receipt resumes the existing prompt by ID");
            assert_eq!(state.inbox[1]["id"], first);
            assert_eq!(state.inbox[2]["delivery"], "queue", "Do not promote later prompts");
            let item = state.inbox.remove(1);
            state.delivered.push(item);
            state.active = false;
            state.deliver_race = true;
        }
        assert!(resume_followups(&client, "ses_test", 0).await.unwrap(),
            "Delivery between inbox read and PATCH is reconciled by the same message ID");
        assert!(!resume_followups(&client, "ses_test", 0).await.unwrap());
        assert_eq!(native.lock().unwrap().delivered.len(), 2);
        server.abort();
    }

    #[tokio::test]
    async fn followup_queues_by_default_and_only_explicit_steering_promotes_it() {
        use axum::{extract::Path, http::StatusCode, routing::{get, patch, post}};
        let dir = tempfile::tempdir().unwrap();
        let input = factory_protocol::PromptSession {
            request_id: RequestId::new(), prompt: "Follow up".into(), images: vec![],
            files: vec![PromptFile::from_bytes("clip.mkv".into(), b"Details").unwrap(),
                PromptFile::from_bytes("notes.txt".into(), b"Context").unwrap()],
        };
        let id = queued_prompt_message_id(input.request_id);
        let projected = Arc::new(std::sync::Mutex::new(None::<serde_json::Value>));
        let inbox = projected.clone();
        let update_inbox = projected.clone();
        let interrupts = Arc::new(AtomicUsize::new(0));
        let stop_count = interrupts.clone();
        let observed_stops = interrupts.clone();
        let other_id = queued_prompt_message_id(RequestId::new());
        let expected = id.clone();
        let app = Router::new()
            .route("/api/session/ses_test/inbox", get(move || {
                let mut data = vec![json!({"type":"user", "id":other_id, "delivery":"queue"})];
                data.extend(inbox.lock().unwrap().iter().cloned());
                async move { Json(json!({"data":data})) }
            }))
            .route("/api/session/ses_test/message/{id}", get(|| async { StatusCode::NOT_FOUND }))
            .route("/api/session/ses_test/interrupt", post(move |axum::extract::Query(query): axum::extract::Query<std::collections::BTreeMap<String, String>>| {
                assert_eq!(query.get("resume").map(String::as_str), Some("false"));
                stop_count.fetch_add(1, Ordering::SeqCst);
                async { Json(json!({"data":{"interrupted":true}})) }
            }))
            .route("/api/session/ses_test/inbox/{id}", patch(move |Path(id): Path<String>, Json(body): Json<serde_json::Value>| async move {
                let mut guard = update_inbox.lock().unwrap();
                let item = guard.as_mut().unwrap();
                assert_eq!(item["id"], id);
                assert_eq!(item["delivery"], "queue", "Do not repeat a confirmed promotion");
                assert_eq!(observed_stops.load(Ordering::SeqCst), 0, "Steering must not abort the current model or tool step");
                assert_eq!(body, json!({"delivery":"steer"}));
                item["delivery"] = body["delivery"].clone();
                StatusCode::SERVICE_UNAVAILABLE // Native state changed, but the reply was lost.
            }))
            .route("/api/session/ses_test/prompt", post(move |Json(body): Json<serde_json::Value>| async move {
                assert_eq!(body["id"], expected);
                assert_eq!(body["delivery"], "queue");
                assert_eq!(body["files"].as_array().unwrap().len(), 1);
                assert_eq!(body["files"][0]["name"], "notes.txt");
                assert!(body["text"].as_str().unwrap().contains("00.mkv"));
                assert!(body["metadata"]["factory_files"].is_string());
                let mut inbox = projected.lock().unwrap();
                assert!(inbox.is_none(), "An admitted prompt must not be submitted again");
                *inbox = Some(json!({"type":"user","id":expected,"delivery":"queue","payload":body}));
                StatusCode::SERVICE_UNAVAILABLE
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let registration = dir.path().join("registration.json");
        std::fs::write(&registration, json!({"url":format!("http://{}", listener.local_addr().unwrap()),"password":"test"}).to_string()).unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = OpenCodeClient::from_registration(&registration).unwrap();
        let next = QueuedSessionPrompt { sequence: 1, input };
        crate::workspace::git(dir.path(), &["init"]).unwrap();
        let command = CommandId::new();
        let prompt = crate::input_files::prepare(dir.path(), command, &next.input.prompt, &next.input.files).unwrap();
        assert!(deliver_followup(&client, "ses_test", &next, &prompt).await.is_err());
        deliver_followup(&client, "ses_test", &next, &prompt).await.unwrap();
        let inbox = client.session_items("ses_test", "inbox").await.unwrap();
        assert_eq!(inbox[0]["delivery"], "queue");
        assert_eq!(inbox[1]["delivery"], "queue", "Retrying normal Send must not promote the prompt");
        // Explicit steering remains separate from the prompt box's normal Send.
        assert!(steer_followup(&client, "ses_test", next.input.request_id).await.is_err());
        steer_followup(&client, "ses_test", next.input.request_id).await.unwrap();
        deliver_followup(&client, "ses_test", &next, &prompt).await.unwrap();
        let inbox = client.session_items("ses_test", "inbox").await.unwrap();
        assert_eq!(inbox[0]["delivery"], "queue", "The other prompt retains its normal delivery");
        assert_eq!(inbox[1]["delivery"], "steer");
        assert_eq!(interrupts.load(Ordering::SeqCst), 0, "Neither Send nor explicit steering may interrupt");
        server.abort();
    }

    #[tokio::test]
    async fn prompt_delivery_reconciles_identity_withdrawal_races_and_native_resume() {
        use axum::{extract::{Path,State,Query}, http::StatusCode, response::IntoResponse, routing::{get,patch,post}};
        #[derive(Default)]
        struct Native {
            inbox:Vec<serde_json::Value>, messages:Vec<serde_json::Value>,
            lose_patch:bool, consume_patch:bool, consume_delete:bool, interrupts:usize,
        }
        type Shared=Arc<std::sync::Mutex<Native>>;
        let native:Shared=Arc::default();
        let mut state=PromptDeliveryState {
            sequence:1,prompt:"same input".into(),attachments:vec!["notes.txt".into()],
            command_id:CommandId::new(),prompt_request_id:RequestId::new(),operation_id:RequestId::new(),
            requested:PromptDelivery::Steer,actual:"queue".into(),pending:true,error:None,interrupt_dispatched:false,
        };
        let id=queued_prompt_message_id(state.prompt_request_id);
        let other=queued_prompt_message_id(RequestId::new());
        native.lock().unwrap().inbox=vec![
            json!({"id":id,"type":"user","delivery":"queue","payload":{"text":"same input"}}),
            json!({"id":other,"type":"user","delivery":"queue"}),
        ];
        let app=Router::new()
            .route("/api/session/ses_test/inbox",get(|State(s):State<Shared>|async move{
                Json(json!({"data":s.lock().unwrap().inbox}))
            }))
            .route("/api/session/ses_test/message/{id}",get(|State(s):State<Shared>,Path(id):Path<String>|async move{
                let state=s.lock().unwrap();
                if let Some(message)=state.messages.iter().find(|m|m["id"]==id) {
                    Json(json!({"data":message})).into_response()
                }else{StatusCode::NOT_FOUND.into_response()}
            }))
            .route("/api/session/ses_test/inbox/{id}",patch(|State(s):State<Shared>,Path(id):Path<String>,Json(body):Json<serde_json::Value>|async move{
                let mut state=s.lock().unwrap();
                let Some(index)=state.inbox.iter().position(|m|m["id"]==id)else{return StatusCode::NOT_FOUND.into_response()};
                if state.consume_patch {
                    state.consume_patch=false;
                    let item=state.inbox.remove(index);state.messages.push(item);
                    return StatusCode::NOT_FOUND.into_response();
                }
                state.inbox[index]["delivery"]=body["delivery"].clone();
                if std::mem::take(&mut state.lose_patch) {StatusCode::SERVICE_UNAVAILABLE.into_response()}
                else {Json(json!({"data":state.inbox[index]})).into_response()}
            }).delete(|State(s):State<Shared>,Path(id):Path<String>|async move{
                let mut state=s.lock().unwrap();
                if let Some(index)=state.inbox.iter().position(|m|m["id"]==id){
                    let item=state.inbox.remove(index);
                    if std::mem::take(&mut state.consume_delete){state.messages.push(item);}
                }
                Json(json!({"data":true}))
            }))
            .route("/api/session/ses_test/interrupt",post(|State(s):State<Shared>,Query(query):Query<std::collections::BTreeMap<String,String>>|async move{
                assert_eq!(query.get("resume").map(String::as_str),Some("true"));
                let mut state=s.lock().unwrap();state.interrupts+=1;
                let mut i=0;
                while i<state.inbox.len(){
                    if state.inbox[i]["delivery"]=="steer" {let item=state.inbox.remove(i);state.messages.push(item);}
                    else {i+=1;}
                }
                Json(json!({"data":{"interrupted":true}}))
            })).with_state(native.clone());
        let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dir=tempfile::tempdir().unwrap();
        let registration=dir.path().join("registration.json");
        std::fs::write(&registration,json!({"url":format!("http://{}",listener.local_addr().unwrap()),"password":"test"}).to_string()).unwrap();
        let server=tokio::spawn(async move{axum::serve(listener,app).await.unwrap()});
        let client=OpenCodeClient::from_registration(&registration).unwrap();
        native.lock().unwrap().lose_patch=true;
        assert!(reconcile_prompt_delivery(&client,"ses_test",&mut state).await.is_err());
        reconcile_prompt_delivery(&client,"ses_test",&mut state).await.unwrap();
        assert_eq!(state.actual,"steer");assert!(!state.pending);
        assert_eq!(native.lock().unwrap().interrupts,0,"Steering never interrupts model/tools");
        assert_eq!(native.lock().unwrap().inbox[0]["id"],id);
        state.requested=PromptDelivery::Queue;state.pending=true;
        reconcile_prompt_delivery(&client,"ses_test",&mut state).await.unwrap();
        assert_eq!(state.actual,"queue");
        state.requested=PromptDelivery::Steer;state.pending=true;
        native.lock().unwrap().consume_patch=true;
        reconcile_prompt_delivery(&client,"ses_test",&mut state).await.unwrap();
        assert_eq!(state.actual,"delivered");assert!(state.error.is_some());
        assert_eq!(native.lock().unwrap().messages.len(),1);
        // A withdrawal racing consumption keeps the existing chat message.
        {
            let mut n=native.lock().unwrap();let item=n.messages.pop().unwrap();n.inbox.insert(0,item);n.consume_delete=true;
        }
        state.requested=PromptDelivery::Cancel;state.pending=true;
        reconcile_prompt_delivery(&client,"ses_test",&mut state).await.unwrap();
        assert_eq!(state.actual,"delivered");assert!(state.error.as_ref().unwrap().contains("withdrawal"));
        assert_eq!(native.lock().unwrap().messages.len(),1);
        {
            let mut n=native.lock().unwrap();let item=n.messages.pop().unwrap();n.inbox.insert(0,item);
        }
        state.pending=true;state.error=None;
        reconcile_prompt_delivery(&client,"ses_test",&mut state).await.unwrap();
        assert_eq!(state.actual,"cancelled");assert!(!state.pending);
        assert!(native.lock().unwrap().messages.is_empty());
        // A lost DELETE receipt is reconciled as withdrawn, never re-submitted.
        reconcile_prompt_delivery(&client,"ses_test",&mut state).await.unwrap();
        assert_eq!(state.actual,"cancelled");
        state.actual="preparing".into();state.pending=true;
        reconcile_prompt_delivery(&client,"ses_test",&mut state).await.unwrap();
        assert_eq!(state.actual,"cancelled","Withdrawal before native admission never submits the prompt");
        native.lock().unwrap().inbox.insert(0,json!({"id":id,"type":"user","delivery":"queue"}));
        state.requested=PromptDelivery::Steer;state.pending=true;
        reconcile_prompt_delivery(&client,"ses_test",&mut state).await.unwrap();
        client.interrupt_and_resume("ses_test").await.unwrap();
        assert_eq!(native.lock().unwrap().interrupts,1);
        assert_eq!(native.lock().unwrap().inbox[0]["id"],other,"Normal queue input stays waiting on resume");
        state.interrupt_dispatched=true;
        let restarted:PromptDeliveryState=serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
        assert!(restarted.interrupt_dispatched);
        assert_eq!(restarted.operation_id,state.operation_id);
        assert_eq!(queued_prompt_message_id(restarted.prompt_request_id),id);
        assert_eq!(native.lock().unwrap().messages.len(),1);
        server.abort();
    }

    #[test]
    fn prompt_delivery_withdrawal_blocks_wake_and_interrupt_dispatch_survives_restart() {
        let mut state=PromptDeliveryState {
            sequence:2,prompt:"same input".into(),attachments:vec![],command_id:CommandId::new(),
            prompt_request_id:RequestId::new(),operation_id:RequestId::new(),requested:PromptDelivery::Cancel,
            actual:"queue".into(),pending:true,error:Some("DELETE returned HTTP 503; retrying".into()),
            interrupt_dispatched:false,
        };
        assert!(!prompt_delivery_allows_wake(&[state.clone()],2),"Do not automatically execute input while withdrawal retries");
        assert!(prompt_delivery_allows_wake(&[state.clone()],1),"A not-yet-admitted withdrawal must reach the admission skip path");
        for actual in ["delivered","cancelled"] {
            state.actual=actual.into();
            assert!(prompt_delivery_allows_wake(&[state.clone()],2));
        }
        state.actual="steer".into();state.requested=PromptDelivery::Interrupt;
        assert!(should_dispatch_prompt_interrupt(&state));
        state.interrupt_dispatched=true;
        let restored:PromptDeliveryState=serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
        assert!(!should_dispatch_prompt_interrupt(&restored),"Never interrupt already resumed work again after restart");
        state.interrupt_dispatched=false;state.pending=false;
        assert!(!should_dispatch_prompt_interrupt(&state),"A completed one-shot action never becomes a persistent queue mode");
    }

    #[test]
    fn a_form_reply_cannot_complete_an_intent_with_an_old_or_empty_response() {
        let old = json!({"time":{"created":499,"completed":505}});
        let fresh = json!({"time":{"created":502,"completed":510}});
        assert!(!final_response_follows_form(&old, "Before the answer", Some(500)));
        assert!(!final_response_follows_form(&fresh, " \n", Some(500)));
        assert!(!final_response_follows_form(&json!({}), "No timestamp", Some(500)));
        assert!(final_response_follows_form(&fresh, "Continued after your answer", Some(500)));
        assert!(final_response_follows_form(&old, "No question in this turn", None));
    }

    #[test]
    fn archived_continuation_can_narrow_known_legacy_skill_permissions_only() {
        let mut spec = AgentSpec {
            factory_handoff: false,
            user_prompt: None,
            discussion: false,
            defer_publication: false,
            manual_turn: false,
            repo_skills: Some(vec![]), factory_skills: vec![], local_mcps: vec![], remote_mcps: vec![],
            files: vec![], images: vec![], role: String::new(), review_of: None, review_source: None, read_only: false,
            continuation: Some(SessionContinuation {
                root_command_id: CommandId::new(), previous_command_id: CommandId::new(),
            }),
            prompt: String::new(), profile: ExecutionProfile::default(),
        };
        let old = factory_opencode::session_permissions(false, None, &[], &[], true);
        assert!(continuation_permission_upgrade(&spec, &[], &[], old.as_ref()));
        assert!(continuation_permission_upgrade(&spec, &[], &[], None));
        let unrelated = json!([{"action":"shell","resource":"*","effect":"allow"}]);
        assert!(!continuation_permission_upgrade(&spec, &[], &[], Some(&unrelated)));
        let current = factory_opencode::session_permissions(false, Some(&[]), &[], &[], true);
        assert!(!continuation_permission_upgrade(&spec, &[], &[], current.as_ref()));
        spec.factory_handoff = true;
        assert!(continuation_permission_upgrade(&spec, &[], &[], current.as_ref()));
        assert!(!continuation_permission_upgrade(&spec, &[], &[], Some(&unrelated)));
        spec.factory_handoff = false;
        spec.repo_skills = Some(vec!["new-skill".into()]);
        assert!(!continuation_permission_upgrade(&spec, &[], &[], old.as_ref()));
        spec.continuation = None;
        assert!(!continuation_permission_upgrade(&spec, &[], &[], None));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn chat_directory_errors_are_terminal_before_native_startup_for_new_and_accepted_prompts() {
        use clap::Parser;
        let dir = tempfile::tempdir().unwrap();
        let runner = RunnerId::new();
        let missing = dir.path().join("missing-project");
        let root = dir.path().join("runner root");
        let journal = Journal::open(&dir.path().join("journal"), "http://127.0.0.1:1", runner).unwrap();
        // No service registration: the directory failure must not be hidden
        // behind OpenCode readiness, Factory preparation or a retry loop.
        let args = Args::try_parse_from(["factory-runner","--id",&runner.to_string(),"--name","test",
            "--workspace-root",root.to_str().unwrap()]).unwrap();
        for state in ["pending", "accepted"] {
            let command: RunnerCommand = serde_json::from_value(json!({
                "id":CommandId::new(),"stream_id":StreamId::new(),"runner_id":runner,
                "ownership_epoch":1,"kind":"run_agent","state":state,"created_unix_ms":1,
                "workspace_spec":{"project_id":ProjectId::new(),"branch":factory_protocol::directs::CHECKOUT_WORKSPACE,
                    "base_branch":"main","setup":{"runner_id":runner,"repository_source":"",
                        "repository_path":missing,"service_registration":""}},
                "agent_spec":{"role":factory_protocol::directs::ROLE,"prompt":"hello","profile":ExecutionProfile::default()}
            })).unwrap();
            let mut record = journal.receive(command).unwrap();
            let failed = step(&journal, &mut record, &args, None).await.unwrap();
            assert_eq!(failed.phase, AgentPhase::Failed);
            assert!(failed.summary.contains("Runner-Projektrepository fehlt"), "Report the missing Runner repository, not a personal path prerequisite");
            assert!(record.agent.is_none(), "No session or prompt may have been attempted");
            assert!(!missing.exists(), "Never create a replacement checkout");
            assert!(!crate::workspace::has_plan(&journal, &record.command).unwrap());
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn new_chat_resolves_runner_main_and_delivers_without_intent_preparation_or_factory_metadata() {
        use clap::Parser;
        use std::sync::Mutex;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("runner root");
        let runner = RunnerId::new();
        let project = ProjectId::new();
        let cache = crate::project_sync::repo(&root, project);
        crate::project_sync::init(&cache, "").unwrap();
        let tree = crate::workspace::git(&cache, &["mktree"]).unwrap();
        let commit = crate::workspace::git_env(&cache, &["commit-tree", &tree, "-m", "fixture"], &[
            ("GIT_AUTHOR_NAME", "Test"), ("GIT_AUTHOR_EMAIL", "test@example.invalid"),
            ("GIT_COMMITTER_NAME", "Test"), ("GIT_COMMITTER_EMAIL", "test@example.invalid"),
        ]).unwrap();
        crate::workspace::git(&cache, &["update-ref", "refs/heads/main", &commit]).unwrap();
        let command: RunnerCommand = serde_json::from_value(json!({
            "id":CommandId::new(),"stream_id":StreamId::new(),"runner_id":runner,
            "ownership_epoch":1,"kind":"run_agent","state":"pending","created_unix_ms":1,
            "workspace_spec":{"project_id":project,"branch":factory_protocol::directs::CHECKOUT_WORKSPACE,
                "base_branch":"main"},
            "agent_spec":{"role":factory_protocol::directs::ROLE,"prompt":"hello",
                "profile":{"provider_id":"openai","model_id":"test","toolchain":"","start_command":"","test_command":""},
                "local_mcps":[{"id":"not-allowed","name":"Optional","command":["missing"],"all_runners":false,"runners":[]}],
                "remote_mcps":[{"id":"invalid/id","name":"Historical MCP","revision":1}]}
        })).unwrap();
        let session_id = command.session_id();
        let message_id = agent_message_id(command.id);
        let session = Arc::new(Mutex::new(None::<serde_json::Value>));
        let prompts = Arc::new(AtomicUsize::new(0));
        let unexpected = Arc::new(Mutex::new(Vec::new()));
        let app = Router::new().fallback({
            let (session, prompts, unexpected) = (session.clone(), prompts.clone(), unexpected.clone());
            let (session_id, message_id) = (session_id.clone(), message_id.clone());
            move |request: Request| {
                let (session, prompts, unexpected) = (session.clone(), prompts.clone(), unexpected.clone());
                let (session_id, message_id) = (session_id.clone(), message_id.clone());
                async move {
                    let path = request.uri().path().to_owned();
                    if request.method() == axum::http::Method::POST {
                        let body = axum::body::to_bytes(request.into_body(), 16_384).await.unwrap();
                        let mut body: serde_json::Value = serde_json::from_slice(&body).unwrap();
                        if path == "/api/session" {
                            assert_eq!(body["id"], session_id);
                            assert!(session.lock().unwrap().is_none(), "Exactly one new session");
                            assert!(!body["permissions"].as_array().unwrap().iter().any(|rule|
                                rule["action"] == "question" && rule["effect"] == "deny"));
                            body["outcome"] = json!("succeeded");
                            *session.lock().unwrap() = Some(body);
                            return Json(json!({"data":{"id":session_id}})).into_response();
                        }
                        assert_eq!(path, format!("/api/session/{session_id}/prompt"));
                        assert_eq!(body["id"], message_id, "Never send a synthetic Factory repair prompt");
                        assert_eq!(body["text"], "hello");
                        assert_eq!(prompts.fetch_add(1, Ordering::SeqCst), 0);
                        return Json(json!({"data":{"id":message_id,"payload":{"text":"hello"}}})).into_response();
                    }
                    if path == "/api/info" { return Json(json!({"version":"2.0.27"})).into_response(); }
                    if path == "/api/session/active" {
                        // Another session remains busy throughout this test.
                        return Json(json!({"data":{"ses_unrelated_busy":{}}})).into_response();
                    }
                    if path == format!("/api/session/{session_id}") {
                        return match session.lock().unwrap().clone() {
                            Some(value) => Json(json!({"data":value})).into_response(),
                            None => axum::http::StatusCode::NOT_FOUND.into_response(),
                        };
                    }
                    if ["form", "permission", "inbox"].iter().any(|kind| path == format!("/api/session/{session_id}/{kind}")) {
                        return Json(json!({"data":[]})).into_response();
                    }
                    if path == format!("/api/session/{session_id}/message/{message_id}") {
                        return Json(json!({"data":{"id":message_id,"type":"user","text":"hello","time":{"created":10}}})).into_response();
                    }
                    if path == format!("/api/session/{session_id}/message") {
                        assert_eq!(request.uri().query(), Some("type=assistant&order=desc&limit=1"), "No full-history export");
                        return Json(json!({"data":[{"id":"msg_answer","type":"assistant","finish":"stop",
                            "time":{"created":20,"completed":21},"content":[{"type":"text","text":"Hello back"}]}]})).into_response();
                    }
                    unexpected.lock().unwrap().push(path);
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let registration = dir.path().join("native.json");
        std::fs::write(&registration, serde_json::to_vec(&json!({"url":endpoint,"password":"test"})).unwrap()).unwrap();
        let journal = Journal::open(&dir.path().join("journal"), "http://127.0.0.1:1", runner).unwrap();
        let mut record = journal.receive(command).unwrap();
        let main = crate::workspace::chat_workspace(&journal, &record.command, &root).unwrap();
        let checkout = std::path::Path::new(&main.path);
        std::fs::write(checkout.join("dirty.txt"), "existing changes").unwrap();
        let args = Args::try_parse_from(["factory-runner","--id",&runner.to_string(),"--name","test",
            "--workspace-root",root.to_str().unwrap(),
            "--opencode-registration",registration.to_str().unwrap()]).unwrap();
        let mut checked = None;
        let startup = crate::startup::Updates::default();
        let mut observed = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            for _ in 0..3 {
                observed.push(step_with_startup(&journal, &mut record, &args, None, &startup, &mut checked).await.unwrap());
            }
        }).await.expect("A new Chat cannot wait for another session, Factory preparation or MCPs");
        assert_eq!(observed[0].summary, SESSION_CREATED_WITHOUT_PROMPT);
        assert_eq!(observed[1].phase, AgentPhase::Running);
        assert_eq!(observed[2].phase, AgentPhase::Succeeded);
        assert_eq!(observed[2].summary, "Hello back");
        assert_eq!(prompts.load(Ordering::SeqCst), 1);
        assert!(unexpected.lock().unwrap().is_empty(), "Only this session's native endpoints may be requested");
        assert!(!crate::workspace::has_plan(&journal, &record.command).unwrap());
        assert!(record.checkpoint.is_none());
        assert_eq!(record.agent.as_ref().unwrap().workspace, main);
        assert_eq!(crate::workspace::git(checkout, &["rev-parse", "HEAD"]).unwrap(), commit);
        assert_eq!(std::fs::read_to_string(checkout.join("dirty.txt")).unwrap(), "existing changes");
        server.abort();
    }

    #[test]
    fn chat_analysis_permissions_upgrade_without_granting_mutations() {
        let spec: AgentSpec = serde_json::from_value(json!({
            "role":factory_protocol::directs::ROLE,"prompt":"continue","profile":ExecutionProfile::default(),
            "continuation":{"root_command_id":CommandId::new(),"previous_command_id":CommandId::new()}
        })).unwrap();
        let legacy = json!([
            {"action":"skill","resource":"*","effect":"deny"},
            {"action":factory_protocol::directs::INTENT_APPROVAL,"resource":"*","effect":"ask"},
            {"action":factory_protocol::directs::PROPOSE_FINISH,"resource":"*","effect":"ask"}
        ]);
        let mut desired = legacy.clone();
        desired.as_array_mut().unwrap().splice(1..1, chat_analysis_permissions());
        assert!(legacy_chat_permissions(&spec, Some(&legacy), Some(&desired)));
        let mut custom = legacy.clone();
        custom.as_array_mut().unwrap().push(json!({"action":"factory_release_detail","resource":"*","effect":"deny"}));
        assert!(!legacy_chat_permissions(&spec, Some(&custom), Some(&desired)));
        let rules = chat_analysis_permissions();
        for action in ["factory_release_detail", "factory_server_logs", "factory_runner_logs",
            "factory_list_runners", "factory_project_knowledge", "factory_read_value"] {
            assert!(rules.iter().any(|rule| rule["action"] == action && rule["effect"] == "allow"));
        }
        for action in ["factory_*", "factory_start_release", "factory_intent_action",
            "factory_publish_github_release", "shell"] {
            assert!(!rules.iter().any(|rule| rule["action"] == action));
        }
    }

    #[test]
    fn existing_chat_question_permissions_upgrade_only_the_exact_generated_legacy_rules() {
        let mut spec: AgentSpec = serde_json::from_value(json!({
            "role":factory_protocol::directs::ROLE,"prompt":"continue","profile":ExecutionProfile::default(),
            "continuation":{"root_command_id":CommandId::new(),"previous_command_id":CommandId::new()}
        })).unwrap();
        let desired = json!([
            {"action":factory_protocol::directs::INTENT_APPROVAL,"resource":"*","effect":"ask"},
            {"action":factory_protocol::directs::PROPOSE_FINISH,"resource":"*","effect":"ask"}
        ]);
        let mut legacy = desired.clone();
        legacy.as_array_mut().unwrap().insert(0, json!({"action":"question","resource":"*","effect":"deny"}));
        assert!(legacy_chat_permissions(&spec, Some(&legacy), Some(&desired)));
        legacy.as_array_mut().unwrap().push(json!({"action":"shell","resource":"*","effect":"deny"}));
        assert!(!legacy_chat_permissions(&spec, Some(&legacy), Some(&desired)), "Do not replace native user permissions");
        legacy.as_array_mut().unwrap().pop();
        spec.continuation = None;
        assert!(!legacy_chat_permissions(&spec, Some(&legacy), Some(&desired)));
    }

    #[derive(Clone)]
    struct Fake {
        command: RunnerCommand,
        mode: Arc<AtomicUsize>,
        posts: Arc<AtomicUsize>,
        info_reads: Arc<AtomicUsize>,
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn slow_or_failed_mcp_registration_does_not_hold_continuation_delivery() {
        for lose_receipt in [false, true] {
            let registrations = Arc::new(AtomicUsize::new(0));
            let deliveries = Arc::new(AtomicUsize::new(0));
            let registering = Arc::new(tokio::sync::Notify::new());
            let delivered = Arc::new(tokio::sync::Notify::new());
            let finished = Arc::new(tokio::sync::Notify::new());
            let runner = RunnerId::new();
            let command: RunnerCommand = serde_json::from_value(json!({
                "id":CommandId::new(),"stream_id":StreamId::new(),"runner_id":runner,
                "ownership_epoch":1,"kind":"run_agent","state":"accepted","created_unix_ms":1,
                "agent_spec":{"prompt":"Weiter mit der Nutzernachricht","profile":ExecutionProfile::default(),
                    "continuation":{"root_command_id":CommandId::new(),"previous_command_id":CommandId::new()},
                    "local_mcps":[{"id":"test","name":"Test","command":["test"],"all_runners":true,"runners":[]}]}
            })).unwrap();
            let expected_id = agent_message_id(command.id);
            let prepared = "Weiter mit der Nutzernachricht\nBereitgestellte Anhänge";
            let app = Router::new().fallback({
                let (registrations, deliveries) = (registrations.clone(), deliveries.clone());
                let (registering, delivered, finished) = (registering.clone(), delivered.clone(), finished.clone());
                move |request: Request| {
                    let (registrations, deliveries, expected_id) =
                        (registrations.clone(), deliveries.clone(), expected_id.clone());
                    let (registering, delivered, finished) = (registering.clone(), delivered.clone(), finished.clone());
                    async move {
                        if request.uri().path().starts_with("/api/experimental/mcp/") {
                            registrations.fetch_add(1, Ordering::SeqCst);
                            registering.notify_one();
                            delivered.notified().await;
                            finished.notify_one();
                            return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
                        }
                        assert!(request.uri().path().ends_with("/prompt"));
                        // Force the runtime PUT to remain in flight until the
                        // exact prepared prompt reaches the admission endpoint.
                        registering.notified().await;
                        let body = axum::body::to_bytes(request.into_body(), 16_384).await.unwrap();
                        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
                        assert_eq!(body["id"], expected_id);
                        assert_eq!(body["text"], prepared);
                        assert_eq!(deliveries.fetch_add(1, Ordering::SeqCst), 0);
                        delivered.notify_one();
                        if lose_receipt { axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response() }
                        else { Json(json!({"data":{"id":expected_id,"payload":{"text":prepared}}})).into_response() }
                    }
                }
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let client = OpenCodeClient::from_credentials(endpoint.clone(), "test".into()).unwrap();
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("journal.db");
            let journal = Journal::open(&path, "http://localhost:7432", runner).unwrap();
            let mut record = journal.receive(command.clone()).unwrap();
            record.agent = Some(serde_json::from_value(json!({
                "workspace":{"path":"/prepared","branch":"test","base_commit":"a".repeat(40)},
                "endpoint":endpoint,"session_attempted":true,"prompt_attempted":false,"input_prompt":prepared,
                "mcp_retry_after_ms":18446744073709551615u64
            })).unwrap());
            journal.save(&record).unwrap();
            let result = tokio::time::timeout(std::time::Duration::from_secs(2), async {
                register_prompt_mcps(&client, &mut record, None).await.unwrap();
                admit_prepared_prompt(&client, &journal, &mut record, prepared).await
            }).await.expect("MCP runtime registration must not delay prompt admission");
            assert_eq!(record.agent.as_ref().unwrap().mcp_retry_after_ms, 0);
            assert_eq!(result.is_err(), lose_receipt);
            tokio::time::timeout(std::time::Duration::from_secs(2), finished.notified()).await.unwrap();
            drop(journal);
            let journal = Journal::open(&path, "http://localhost:7432", runner).unwrap();
            let mut record = journal.receive(command).unwrap();
            assert!(record.agent.as_ref().unwrap().prompt_attempted);
            register_prompt_mcps(&client, &mut record, None).await.unwrap();
            admit_prepared_prompt(&client, &journal, &mut record, prepared).await.unwrap();
            assert_eq!(registrations.load(Ordering::SeqCst), 1, "No registration retry after a failed PUT");
            assert_eq!(deliveries.load(Ordering::SeqCst), 1, "Lost receipts must reconcile, not duplicate delivery");
            server.abort();
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn interrupted_implementation_resumes_retained_workspace_once_across_runner_restarts() {
        let directory = tempfile::tempdir().unwrap();
        let work = directory.path().join("work");
        std::fs::create_dir(&work).unwrap();
        std::fs::write(work.join("partial.txt"), "retained implementation").unwrap();
        let runner = RunnerId::new();
        let mut original: RunnerCommand = serde_json::from_value(json!({
            "id":CommandId::new(),"stream_id":StreamId::new(),"runner_id":runner,
            "ownership_epoch":1,"kind":"run_agent","state":"pending","created_unix_ms":1,
            "agent_spec":{"role":"implementer","defer_publication":true,
                "prompt":"Complete the feature","profile":ExecutionProfile::default()}
        })).unwrap();
        let mut continuation = original.clone();
        continuation.id = CommandId::new();
        let spec = continuation.agent_spec.as_mut().unwrap();
        spec.prompt = INTENT_RECOVERY_PROMPT.into();
        spec.continuation = Some(SessionContinuation {
            root_command_id:original.id,previous_command_id:original.id,
        });
        let delivered = Arc::new(AtomicUsize::new(0));
        let deliveries = delivered.clone();
        let expected_session = original.session_id();
        let expected_message = agent_message_id(continuation.id);
        let app = Router::new().fallback(move |request: Request| {
            let deliveries = deliveries.clone();
            let expected_session = expected_session.clone();
            let expected_message = expected_message.clone();
            async move {
                assert_eq!(request.method(), axum::http::Method::POST);
                assert_eq!(request.uri().path(), format!("/api/session/{expected_session}/prompt"));
                let body = axum::body::to_bytes(request.into_body(), 16_384).await.unwrap();
                let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(body["id"], expected_message);
                assert_eq!(body["text"], INTENT_RECOVERY_PROMPT);
                deliveries.fetch_add(1, Ordering::SeqCst);
                Json(json!({"data":{"id":expected_message,"payload":{"text":INTENT_RECOVERY_PROMPT}}}))
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = OpenCodeClient::from_credentials(endpoint.clone(), "test".into()).unwrap();
        let path = directory.path().join("journal.db");
        let journal = Journal::open(&path, "http://factory.invalid", runner).unwrap();
        let mut previous = journal.receive(original.clone()).unwrap();
        previous.agent = Some(serde_json::from_value(json!({
            "workspace":{"path":work,"branch":"retained","base_commit":"a".repeat(40)},
            "endpoint":endpoint,"session_attempted":true,"prompt_attempted":true
        })).unwrap());
        previous.result = Some(CommandOutput::Agent { agent:progress(&original, AgentPhase::Failed,
            format!("{SESSION_STOPPED_PREFIX}\nPartial work retained")) });
        previous.archive.finished = true;
        journal.save(&previous).unwrap();
        drop(journal);
        let journal = Journal::open(&path, "http://factory.invalid", runner).unwrap();
        let previous = journal.record(original.id).unwrap().unwrap();
        original.state = CommandState::Failed;
        original.result = previous.result.clone();
        assert!(resumable_interrupted_implementation(&original));
        let mut next = journal.receive(continuation.clone()).unwrap();
        next.agent = previous.agent.clone();
        next.agent.as_mut().unwrap().prompt_attempted = false;
        journal.save(&next).unwrap();
        drop(journal);
        // Restart before admission: the continuation retains the original
        // session/workspace and sends only the recovery prompt, not the task.
        let journal = Journal::open(&path, "http://factory.invalid", runner).unwrap();
        let mut next = journal.receive(continuation.clone()).unwrap();
        admit_prepared_prompt(&client, &journal, &mut next, INTENT_RECOVERY_PROMPT).await.unwrap();
        drop(journal);
        // Restart after admission: its durable write-ahead receipt prevents a
        // second send, including when a native admission response was lost.
        let journal = Journal::open(&path, "http://factory.invalid", runner).unwrap();
        let mut next = journal.receive(continuation).unwrap();
        admit_prepared_prompt(&client, &journal, &mut next, INTENT_RECOVERY_PROMPT).await.unwrap();
        assert_eq!(delivered.load(Ordering::SeqCst), 1);
        assert_eq!(next.command.session_id(), original.session_id());
        assert_eq!(next.agent.unwrap().workspace, previous.agent.unwrap().workspace);
        assert_eq!(std::fs::read_to_string(work.join("partial.txt")).unwrap(), "retained implementation");
        server.abort();
    }

    async fn api(State(fake): State<Fake>, request: Request) -> axum::response::Response {
        if request.method() == axum::http::Method::PATCH && request.uri().path().contains("/inbox/") {
            assert!(request.uri().path().ends_with(&agent_message_id(fake.command.id)));
            return axum::http::StatusCode::NO_CONTENT.into_response();
        }
        if request.method() != axum::http::Method::GET {
            fake.posts.fetch_add(1, Ordering::SeqCst);
            if request.uri().path().ends_with("/interrupt") {
                assert_eq!(request.uri().query(),Some("resume=false"));
                if fake.mode.load(Ordering::SeqCst)==42 {
                    return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                if fake.mode.load(Ordering::SeqCst)==44 { fake.mode.store(43,Ordering::SeqCst); }
                return Json(json!({"data":{"interrupted":true}})).into_response();
            }
            if matches!(fake.mode.load(Ordering::SeqCst), 29 | 32 | 33) {
                let body=axum::body::to_bytes(request.into_body(), 16_384).await.unwrap();
                let body: serde_json::Value=serde_json::from_slice(&body).unwrap();
                assert_eq!(body["id"], "msg_factory_signal_final");
                assert!(body["text"].as_str().unwrap().contains("factory_turn_signal"));
                fake.mode.store(30, Ordering::SeqCst);
                return Json(json!({"data":{"id":body["id"],"payload":{"text":body["text"]}}})).into_response();
            }
            if fake.mode.load(Ordering::SeqCst) == 27 && request.uri().path() == "/api/session" {
                fake.mode.store(28, Ordering::SeqCst);
                return Json(json!({"data":{"id":fake.command.session_id()}})).into_response();
            }
            if matches!(fake.mode.load(Ordering::SeqCst),22|37) {
                let lose_receipt=fake.mode.load(Ordering::SeqCst)==37;
                let body=axum::body::to_bytes(request.into_body(), 16_384).await.unwrap();
                let body: serde_json::Value=serde_json::from_slice(&body).unwrap();
                assert_eq!(body["id"], agent_message_id(fake.command.id));
                assert_eq!(body["text"], fake.command.agent_spec.as_ref().unwrap().prompt);
                fake.mode.store(23, Ordering::SeqCst);
                if lose_receipt {return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();}
                return Json(json!({"data":{"id":body["id"],"payload":{"text":body["text"]}}})).into_response();
            }
            return axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        let path = request.uri().path();
        let id = fake.command.session_id();
        let spec = fake.command.agent_spec.as_ref().unwrap();
        let mode = fake.mode.load(Ordering::SeqCst);
        let value = if path == "/api/info" {
            fake.info_reads.fetch_add(1, Ordering::SeqCst);
            if mode==11 {return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();}
            if mode==12 {return Json(json!({"version":"9.0.0"})).into_response();}
            if mode==13 {return Json(json!({"broken":"response"})).into_response();}
            json!({"version":"2.0.27"})
        } else if path == "/api/model/default" {
            json!({"location":{"directory":"/prepared"},"data":{"providerID":"openai","id":if mode==0 {"test"}else{"changed-default"}}})
        } else if path == "/factory-continuity" {
            if matches!(mode,41|48) { return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response(); }
            json!({"claimed":matches!(mode,38|39|40|47),"active":mode==39})
        } else if path == "/api/session/active" {
            if matches!(mode, 6 | 15 | 17 | 24 | 34 | 39 | 42 | 44 | 46) {
                json!({"data":{id.clone():{}}})
            } else {
                json!({"data":{}})
            }
        } else if path == format!("/api/session/{id}") {
            if mode==14 {return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();}
            if matches!(mode, 0 | 27 | 45 | 46 | 47 | 48) {
                return axum::http::StatusCode::NOT_FOUND.into_response();
            }
            let mut session = json!({"data":{"id":id,"title":"OpenCode: Implement archive capture","metadata":{"factory_command":fake.command.session_root()},"location":{"directory":"/prepared"},
                "cost":0,"tokens":{"input":0,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},
                "permissions":if spec.read_only {json!([{"action":"*","resource":"*","effect":"deny"}])}else{json!(null)},
                "model":{"providerID":spec.profile.provider_id,"id":if mode==28 {"other"} else {spec.profile.model_id.as_str()}},"outcome":if matches!(mode,4|6|7|8|36|43) {"interrupted"} else {"succeeded"}}});
            if matches!(mode, 30 | 31 | 32 | 33 | 34 | 35) {
                session["data"]["metadata"]["factory_turn_signal"] = json!({
                    "status": if mode == 31 {"idle"} else if mode == 32 {"invalid"} else {"needs_input"},
                    "reason":"Offered Intent creation needs approval","message_id":"msg_signal_source"});
            }
            session
        } else if path.ends_with("/form") && matches!(mode, 9 | 35 | 40) {
            json!({"data":[{"id":"frm_waiting","sessionID":id,"fields":[{"key":"q0","type":"string","title":"Your decision"}]}]})
        } else if path.ends_with("/form/frm_waiting") && mode == 10 {
            json!({"data":{"id":"frm_waiting","sessionID":id,"fields":[{"key":"q0","type":"string","title":"Your decision"}],
                "state":{"status":"answered","answer":{"q0":"Yes"}}}})
        } else if path.ends_with("/form/frm_waiting") {
            return axum::http::StatusCode::NOT_FOUND.into_response();
        } else if path.ends_with("/inbox") && mode == 7 {
            json!({"data":[{"id":"msg_pending"}]})
        } else if path.ends_with("/inbox") && matches!(mode, 16 | 24) {
            json!({"data":[{"id":agent_message_id(fake.command.id),"type":"user","payload":{"text":spec.prompt}}]})
        } else if path.ends_with(&format!("/message/{}", agent_message_id(fake.command.id))) {
            if matches!(mode, 1 | 8 | 16 | 17 | 18 | 19 | 20 | 21 | 22 | 24 | 37) {
                return axum::http::StatusCode::NOT_FOUND.into_response();
            }
            let text=if mode==3 {"different".into()} else if mode==36 {
                format!("{}\nFactory handoff instructions",spec.prompt)
            } else {spec.prompt.clone()};
            json!({"data":{"id":agent_message_id(fake.command.id),"type":"user","time":{"created":10},"text":text}})
        } else if path.ends_with("/message/msg_signal_source") {
            json!({"data":{"id":"msg_signal_source","type":"assistant","time":{"created":if mode==33 {5} else {20}}}})
        } else if path.ends_with("/message") {
            if request.uri().query() == Some("limit=1") && matches!(mode, 18 | 19 | 20 | 21 | 22) {
                return Json(json!({"data":[]})).into_response();
            }
            if request.uri().query() == Some("order=desc&limit=32") {
                return Json(if mode==5 {json!({"invalid":true})} else {json!({"data":[{"id":"msg_excerpt","type":"assistant","content":[{"type":"text","text":"durable output"}]}],"cursor":{"next":null}})}).into_response();
            }
            json!({"data":[{"id":"msg_final","type":"assistant","finish":"stop","time":{"created":30,"completed":31},"content":[{"type":"text","text":"Finished and tested"}]}]})
        } else if path == format!("/api/experimental/session/{id}/log") {
            if mode == 20 {return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();}
            if mode == 21 {return "data: broken\n\n".into_response();}
            return format!("data: {{\"type\":\"session.created\",\"durable\":{{\"aggregateID\":\"{id}\",\"seq\":0,\"version\":1}},\"data\":{{\"sessionID\":\"{id}\"}}}}\n\n\
                data: {{\"type\":\"log.synced\",\"aggregateID\":\"{id}\",\"seq\":{}}}\n\n",
                if mode == 19 {1} else {0}).into_response();
        } else {
            json!({"data":[]})
        };
        Json(value).into_response()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn connection_hiccup_preserves_confirmed_execution_and_never_reposts() {
        reconcile(false, None).await;
    }
    #[tokio::test(flavor = "multi_thread")]
    async fn restart_reconciles_uncertain_session_and_prompt_without_reposting() {
        reconcile(false, None).await;
    }
    #[tokio::test(flavor = "multi_thread")]
    async fn missing_explicit_model_never_uses_default_even_after_restart() {
        reconcile(true, None).await;
    }
    #[tokio::test(flavor = "multi_thread")]
    async fn reviewer_recovers_missing_session_and_unadmitted_prompt_without_replaying_workers() {
        reconcile(false, Some("reviewer")).await;
    }
    #[tokio::test(flavor = "multi_thread")]
    async fn automatic_project_controllers_recover_without_replaying_workers_or_active_prompts() {
        for role in ["orchestrator", "orchestrator-question", "supervisor", "memorizer", "orchestrator-memory"] {
            reconcile(false, Some(role)).await;
        }
    }
    #[tokio::test(flavor = "multi_thread")]
    async fn initial_worker_recovers_only_with_empty_native_history_and_durable_log() {
        reconcile_case(false, None, true).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn manual_prompt_stays_starting_until_its_own_message_is_delivered() {
        for role in [factory_protocol::directs::ROLE, factory_protocol::releases::AGENT_ROLE] {
            reconcile_case(false, Some(role), false).await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn implementer_recovery_redelivers_missing_prompt_in_existing_session_across_restarts() {
        for manual in [true,false] {
            for role in ["","implementer"] {
                reconcile_case_with_recovery(false,Some(role),false,Some(manual)).await;
            }
        }
    }

    async fn reconcile(automatic_model: bool, controller_role: Option<&str>) {
        reconcile_case(automatic_model, controller_role, false).await;
    }

    async fn reconcile_case(automatic_model: bool, role: Option<&str>, initial_worker: bool) {
        reconcile_case_with_recovery(automatic_model,role,initial_worker,None).await;
    }

    async fn reconcile_case_with_recovery(
        automatic_model: bool, role: Option<&str>, initial_worker: bool, recovery_turn: Option<bool>,
    ) {
        let manual = role.is_some_and(factory_protocol::directs::is_manual_role);
        let reviewer = role.is_some() && !manual && recovery_turn.is_none();
        let dir = tempfile::tempdir().unwrap();
        let runner = RunnerId::new();
        let stream = StreamId::new();
        let mut command = RunnerCommand {
            intent_key: None,
            id: CommandId::new(),
            stream_id: stream,
            runner_id: runner,
            ownership_epoch: 1,
            kind: CommandKind::RunAgent,
            state: CommandState::Accepted,
            result: None,
            workspace_spec: Some(WorkspaceSpec {
                target_git: None,
                setup: None,
                checkpoint: None,
                project_id: ProjectId::new(),
                branch: format!("factory/{stream}"),
                base_branch: "main".into(),
            }),
            agent_spec: Some(AgentSpec {
                factory_handoff: false,
                user_prompt: None,
                discussion: false,
                defer_publication: false,
                manual_turn: false,
                repo_skills: None,
                factory_skills: Vec::new(),
                local_mcps: Vec::new(),
                remote_mcps: Vec::new(),
                files: vec![],
                role: String::new(),
                images: vec![],
                read_only: false,
                review_of: None,
                review_source: None,
                continuation: None,
                prompt: "Implement it".into(),
                profile: ExecutionProfile {
                    provider_id: "openai".into(),
                    model_id: "test".into(),
                    ..Default::default()
                },
            }),
            agent_progress: None,
            created_unix_ms: 1,
        };
        let mode = Arc::new(AtomicUsize::new(0));
        if let Some(role) = role {
            let spec=command.agent_spec.as_mut().unwrap();
            spec.role=role.into();
            spec.read_only=reviewer;
        }
        if let Some(manual_turn)=recovery_turn {
            let spec=command.agent_spec.as_mut().unwrap();
            spec.manual_turn=manual_turn;
            spec.prompt=INTENT_RECOVERY_PROMPT.into();
            spec.continuation=Some(SessionContinuation {
                root_command_id:CommandId::new(),previous_command_id:CommandId::new(),
            });
        }
        let posts = Arc::new(AtomicUsize::new(0));
        let info_reads = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().fallback(api).with_state(Fake {
            command: command.clone(),
            mode: mode.clone(),
            posts: posts.clone(),
            info_reads: info_reads.clone(),
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let registration = dir.path().join("registration.json");
        std::fs::write(
            &registration,
            serde_json::to_vec(&json!({"url":endpoint,"password":"test"})).unwrap(),
        )
        .unwrap();
        let path = dir.path().join("journal.db");
        if automatic_model {
            let profile = &mut command.agent_spec.as_mut().unwrap().profile;
            profile.provider_id.clear();
            profile.model_id.clear();
        }
        let journal = Journal::open(&path, "http://localhost:7432", runner).unwrap();
        let mut record = journal.receive(command.clone()).unwrap();
        record.agent = Some(Execution {
            recovery:None,
            runtime: None,
            model: None,
            previous_assistant: None,
            mcp_retry_after_ms: 0,
            remote_mcp_registration: None,
            idle_without_result_since_ms: None,
            legacy_idle_result_fingerprint: LegacyIdleResultFingerprint::Absent,
            workspace: Workspace {
                path: "/prepared".into(),
                branch: format!("factory/{stream}"),
                base_commit: "a".repeat(40),
            },
            endpoint,
            session_attempted: !manual,
            prompt_attempted: !manual,
            interrupt_attempted: false,
            queued_prompt: None,
            queued_input_prompt: None,
            input_prompt: None,
            input_batches: Default::default(),
            inputs_cleaned: false,
            input_cleanup_after_ms: 0,
        });
        journal.save(&record).unwrap();
        drop(journal);
        let journal = Journal::open(&path, "http://localhost:7432", runner).unwrap();
        let mut record = journal.receive(command).unwrap();
        let args = Args {
            no_intents: false,
            instance_id: None,
            control_file: None,
            open_session: None,
            fetch_repository: None,
            session_readiness: false,
            inspect_model: None,
            publish_review: None,
            hosting_config: None,
            archive_source_root: Vec::new(),
            rescan_archive_files: None,
            watch_publications: None,
            publish_result: None,
            record_integrated_snapshot: None,
            review_image: None,
            review_docker_socket: "/var/run/docker.sock".into(),
            containment: None,
            server: "http://localhost:7432".into(),
            id: runner,
            name: "test".into(),
            location: crate::Location::Local,
            opencode_registration: Some(registration),
            managed_opencode: None,
            replace_managed_opencode: false,
            journal: Some(path),
            repositories: None,
            workspace_root: Some(PathBuf::from("/prepared")),
        };
        record.command.agent_progress=Some(progress(&record.command,AgentPhase::Running,"Native execution confirmed"));
        journal.save(&record).unwrap();
        if !automatic_model {
            // Same retained command/session for workers, manual chats and
            // read-only controllers. Native claims fence legacy Factory retry
            // even if an old completed assistant is still projected.
            let mut managed = args.clone();
            managed.managed_opencode = Some("unused-settings.json".into());
            let recovery_journal = Journal::open(&dir.path().join("native-recovery.db"),
                "http://localhost:7432",runner).unwrap();
            let mut retained = recovery_journal.receive(record.command.clone()).unwrap();
            retained.agent = record.agent.clone();
            let execution = retained.agent.as_mut().unwrap();
            execution.session_attempted = true;
            execution.prompt_attempted = true;
            execution.idle_without_result_since_ms = Some(1);
            let session = retained.command.session_id();
            let workspace = execution.workspace.clone();
            recovery_journal.save(&retained).unwrap();
            mode.store(38,Ordering::SeqCst);
            for _ in 0..2 {
                let recovering = step(&recovery_journal,&mut retained,&managed,None).await.unwrap();
                assert_eq!(recovering.phase,AgentPhase::Finalizing,"{role:?}: {}",recovering.summary);
                assert!(recovering.summary.contains("nativ wieder an"));
                assert!(retained.result.is_none());
                assert!(retained.agent.as_ref().unwrap().idle_without_result_since_ms.is_none());
                retained = serde_json::from_slice(&serde_json::to_vec(&retained).unwrap()).unwrap();
            }
            mode.store(39,Ordering::SeqCst);
            assert_eq!(step(&recovery_journal,&mut retained,&managed,None).await.unwrap().phase,AgentPhase::Running);
            mode.store(40,Ordering::SeqCst);
            assert_eq!(step(&recovery_journal,&mut retained,&managed,None).await.unwrap().phase,AgentPhase::WaitingInput);
            assert_eq!(retained.question_snapshot.as_ref().unwrap().len(),1);
            mode.store(41,Ordering::SeqCst);
            assert!(step(&recovery_journal,&mut retained,&managed,None).await.is_err());
            assert_eq!(retained.command.session_id(),session);
            assert_eq!(retained.agent.as_ref().unwrap().workspace,workspace);
            assert_eq!(posts.load(Ordering::SeqCst),0,"Recovery never submits replacement prompts");
            mode.store(42,Ordering::SeqCst);
            assert!(pause(&recovery_journal,&mut retained,&managed).await.is_err(),
                "A failed pause dispatch must remain visible and retryable");
            assert!(retained.agent.as_ref().unwrap().interrupt_attempted);
            retained = serde_json::from_slice(&serde_json::to_vec(&retained).unwrap()).unwrap();
            // The held native turn is running again after reconnection/restart.
            mode.store(44,Ordering::SeqCst);
            assert_eq!(pause(&recovery_journal,&mut retained,&managed).await.unwrap().0,PauseState::SessionInterrupted);
            assert_eq!(pause(&recovery_journal,&mut retained,&managed).await.unwrap().0,PauseState::SessionInterrupted);
            assert_eq!(posts.load(Ordering::SeqCst),2,"Never interrupt an already settled pause again");
            posts.store(0,Ordering::SeqCst);
            mode.store(0,Ordering::SeqCst);
            info_reads.store(0,Ordering::SeqCst);
        }
        if recovery_turn.is_some() {
            let mut journal=journal;
            assert!(reconciles_prompt_admission(&record.command));
            let session=record.command.session_id();
            let message=agent_message_id(record.command.id);
            let workspace=record.agent.as_ref().unwrap().workspace.clone();
            assert_ne!(session,agent_session_id(record.command.id),"Reuse the original session");
            // A persisted send attempt plus older history is not acceptance of
            // this new input. A failed read and an active turn never authorize a send.
            mode.store(14,Ordering::SeqCst);
            assert!(step(&journal,&mut record,&args,None).await.is_err());
            assert_eq!(posts.load(Ordering::SeqCst),0);
            mode.store(17,Ordering::SeqCst);
            assert_eq!(step(&journal,&mut record,&args,None).await.unwrap().phase,AgentPhase::Starting);
            assert_eq!(posts.load(Ordering::SeqCst),0);
            for (index,native_mode) in [22,37].into_iter().enumerate() {
                mode.store(native_mode,Ordering::SeqCst);
                let restored=step(&journal,&mut record,&args,None).await.unwrap();
                assert_eq!(restored.phase,AgentPhase::Starting);
                assert_eq!(posts.load(Ordering::SeqCst),index+1);
                assert!(record.agent.as_ref().unwrap().prompt_attempted);
                assert_eq!(record.command.session_id(),session);
                assert_eq!(agent_message_id(record.command.id),message);
                journal.save(&record).unwrap();
                // Reopen the durable journal after a successful or lost POST
                // receipt. The native message exists; no second POST is allowed.
                drop(journal);
                journal=Journal::open(args.journal.as_ref().unwrap(),"http://localhost:7432",runner).unwrap();
                record=journal.receive(record.command.clone()).unwrap();
                mode.store(15,Ordering::SeqCst);
                assert_eq!(step(&journal,&mut record,&args,None).await.unwrap().phase,AgentPhase::Running);
                assert_eq!(posts.load(Ordering::SeqCst),index+1);
                assert_eq!(record.agent.as_ref().unwrap().workspace,workspace);
                assert!(record.agent.as_ref().unwrap().recovery.is_none());
            }
            server.abort();
            return;
        }
        if manual {
            let mut checked = None;
            let startup = crate::startup::Updates::default();
            mode.store(27, Ordering::SeqCst);
            let created = Box::pin(step_with_startup(&journal, &mut record, &args, None, &startup, &mut checked)).await.unwrap();
            assert_eq!(created.summary, SESSION_CREATED_WITHOUT_PROMPT);
            let mismatched = Box::pin(step_with_startup(&journal, &mut record, &args, None, &startup, &mut checked)).await.unwrap();
            assert!(mismatched.summary.contains("Session identity changed"));
            assert_eq!(info_reads.load(Ordering::SeqCst), 1, "session creation and re-validation share one reachability probe");
            assert_eq!(posts.swap(0, Ordering::SeqCst), 1, "only session creation was sent");
            assert!(!record.agent.as_ref().unwrap().prompt_attempted);
            assert!(checked.is_none(), "a failed native pass invalidates readiness");
            record.agent.as_mut().unwrap().prompt_attempted = true;
            for (native_mode, phase) in [(24, AgentPhase::Starting), (17, AgentPhase::Starting), (15, AgentPhase::Running)] {
                mode.store(native_mode, Ordering::SeqCst);
                assert_eq!(step(&journal, &mut record, &args, None).await.unwrap().phase, phase);
            }
            assert_eq!(info_reads.load(Ordering::SeqCst), 4, "after a failed pass the next attempt checks OpenCode again");
            assert_eq!(posts.load(Ordering::SeqCst), 0);
            let native_chat = role == Some(factory_protocol::directs::ROLE);
            let signal_repairs = if native_chat { 0 } else { 3 };
            for repair_mode in [29, 32, 33] {
                mode.store(repair_mode, Ordering::SeqCst);
                let repaired = step(&journal, &mut record, &args, None).await.unwrap();
                assert_eq!(repaired.phase, if native_chat { AgentPhase::Succeeded } else { AgentPhase::Running },
                    "A Chat ends with its native answer; Factory metadata applies only to Factory roles");
                if !native_chat { assert!(repaired.summary.contains("automatisch")); }
                let completed = step(&journal, &mut record, &args, None).await.unwrap();
                assert_eq!(completed.phase, AgentPhase::Succeeded,
                    "A completed response asking for input must release the command, not block archiving");
                assert_eq!(completed.summary, "Finished and tested",
                    "Attention metadata must not replace the completed answer");
            }
            assert_eq!(posts.load(Ordering::SeqCst), signal_repairs);
            // A legacy/deferred send waits for the current command's final
            // archive. Its completed needs_input turn must not wait for that
            // same send forever. No new OpenCode prompt is posted here.
            let deferred = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let pending = deferred.clone();
            let app = Router::new()
                .route("/v1/runners/{runner}/commands/{command}/prompt-queue",
                    axum::routing::post(|| async { Json(None::<QueuedSessionPrompt>) }))
                .route("/v1/runners/{runner}/commands/{command}/waiting-turn",
                    axum::routing::post(move |Json(poll): Json<SessionPromptQueuePoll>| {
                        assert!(poll.seal);
                        assert_eq!(poll.ownership_epoch, 1);
                        let settle = pending.load(Ordering::SeqCst);
                        async move { Json(settle) }
                    }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let factory = FactoryClient::new(&format!("http://{}", listener.local_addr().unwrap()), &"t".repeat(32)).unwrap();
            let factory_server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let registration = RegistrationId::new();
            mode.store(30, Ordering::SeqCst);
            assert_eq!(step(&journal, &mut record, &args, Some((&factory, registration))).await.unwrap().phase,
                AgentPhase::Succeeded, "No user message: archive the completed turn while retaining attention metadata");
            deferred.store(true, Ordering::SeqCst);
            journal.save(&record).unwrap();
            record = journal.receive(record.command.clone()).unwrap();
            let settled = step(&journal, &mut record, &args, Some((&factory, registration))).await.unwrap();
            assert_eq!(settled.phase, AgentPhase::Succeeded, "Finalize the old turn to unblock the accepted message");
            assert_eq!(settled.summary, "Finished and tested");
            assert_eq!(posts.load(Ordering::SeqCst), signal_repairs, "Do not replay or invent an OpenCode prompt");
            factory_server.abort();
            mode.store(31, Ordering::SeqCst);
            let idle = step(&journal, &mut record, &args, None).await.unwrap();
            assert_eq!(idle.phase, AgentPhase::Succeeded);
            assert_eq!(idle.summary, "Finished and tested", "The signal must not alter the original answer");
            assert_eq!(posts.load(Ordering::SeqCst), signal_repairs);
            // Existing runners may have persisted the old, nonterminal
            // WaitingInput projection for this already completed response.
            record.command.agent_progress = Some(progress(&record.command,
                AgentPhase::WaitingInput, "Offered Intent creation needs approval"));
            journal.save(&record).unwrap();
            let mut restored = journal.receive(record.command.clone()).unwrap();
            mode.store(30, Ordering::SeqCst);
            let completed = step(&journal, &mut restored, &args, None).await.unwrap();
            assert_eq!(completed.phase, AgentPhase::Succeeded,
                "A previously stuck turn must settle after restart without another prompt");
            assert_eq!(completed.summary, "Finished and tested");
            mode.store(34, Ordering::SeqCst);
            assert_eq!(step(&journal, &mut restored, &args, None).await.unwrap().phase,
                AgentPhase::Running, "Attention metadata must never finish active execution");
            mode.store(35, Ordering::SeqCst);
            assert_eq!(step(&journal, &mut restored, &args, None).await.unwrap().phase,
                AgentPhase::WaitingInput, "A native form still owns an unfinished turn");
            assert_eq!(posts.load(Ordering::SeqCst), signal_repairs,
                "Recovery must not replay prompts, repair valid metadata or invent form answers");
            server.abort();
            return;
        }
        if initial_worker {
            mode.store(18, Ordering::SeqCst);
            assert_eq!(step(&journal, &mut record, &args, None).await.unwrap().phase, AgentPhase::Starting);
            assert_eq!(posts.load(Ordering::SeqCst), 0, "Wait for native projection before retrying");
            record.agent.as_mut().unwrap().idle_without_result_since_ms=Some(1);
            assert_eq!(step(&journal, &mut record, &args, None).await.unwrap().phase, AgentPhase::Unknown);
            assert_eq!(posts.load(Ordering::SeqCst), 1, "Fake rejects the same-ID redelivery");
            assert!(record.agent.as_ref().unwrap().prompt_attempted);
            assert_eq!(step(&journal, &mut record, &args, None).await.unwrap().phase, AgentPhase::Starting);
            assert_eq!(posts.load(Ordering::SeqCst), 1, "Lost replies must be reconciled before another retry");
            for mode_value in [19, 20, 21, 1, 16, 17] {
                mode.store(mode_value, Ordering::SeqCst);
                record.agent.as_mut().unwrap().idle_without_result_since_ms=Some(1);
                let result = step(&journal, &mut record, &args, None).await;
                if matches!(mode_value, 20 | 21) { assert!(result.is_err()); }
                else { result.unwrap(); }
                assert_eq!(posts.load(Ordering::SeqCst), 1,
                    "Never retry a nonempty log/history, failed read, queued prompt or active session: {mode_value}");
            }
            mode.store(18, Ordering::SeqCst);
            for forbidden in ["discussion", "manual", "continuation", "previous", "queued", "interrupted", "used", "cleaned", "fingerprint"] {
                let mut spec=record.command.agent_spec.clone().unwrap();
                let mut execution=record.agent.clone().unwrap();
                let mut session=json!({"cost":0,"tokens":{"input":0,"output":0,"reasoning":0,"cache":{"read":0,"write":0}}});
                match forbidden {
                    "discussion" => spec.discussion=true,
                    "manual" => spec.manual_turn=true,
                    "continuation" => spec.continuation=Some(SessionContinuation {root_command_id:CommandId::new(),previous_command_id:CommandId::new()}),
                    "previous" => execution.previous_assistant=Some("msg_previous".into()),
                    "queued" => execution.queued_input_prompt=Some((RequestId::new(),"followup".into())),
                    "interrupted" => execution.interrupt_attempted=true,
                    "used" => session["tokens"]["input"]=json!(1),
                    "cleaned" => execution.inputs_cleaned=true,
                    "fingerprint" => execution.legacy_idle_result_fingerprint=LegacyIdleResultFingerprint::Digest("a".repeat(64)),
                    _ => unreachable!(),
                }
                assert!(!pristine_worker(&spec, &execution, &session), "{forbidden}");
            }
            mode.store(22, Ordering::SeqCst);
            record.agent.as_mut().unwrap().idle_without_result_since_ms=Some(1);
            assert_eq!(step(&journal, &mut record, &args, None).await.unwrap().phase, AgentPhase::Starting);
            assert_eq!(posts.load(Ordering::SeqCst), 2);
            assert!(record.agent.as_ref().unwrap().recovery.is_none());
            assert!(record.agent.as_ref().unwrap().prompt_attempted);
            step(&journal, &mut record, &args, None).await.unwrap();
            assert_eq!(posts.load(Ordering::SeqCst), 2, "Confirmed prompt must not be sent again");
            server.abort();
            return;
        }
        if reviewer {
            // A failed observation is never permission to recreate a session.
            mode.store(14,Ordering::SeqCst);
            assert!(step(&journal,&mut record,&args,None).await.is_err());
            assert!(record.agent.as_ref().unwrap().prompt_attempted);
            assert_eq!(posts.load(Ordering::SeqCst),0);
            mode.store(0,Ordering::SeqCst);
            // Fake rejects POST. Attempt boundaries must remain immutable.
            assert_eq!(step(&journal,&mut record,&args,None).await.unwrap().phase,AgentPhase::Unknown);
            assert!(record.agent.as_ref().unwrap().prompt_attempted);
            assert_eq!(posts.load(Ordering::SeqCst),1);
            assert!(journal.receive(record.command.clone()).unwrap().agent.unwrap().prompt_attempted);
            // Existing idle session with neither message nor inbox admission.
            record.agent.as_mut().unwrap().prompt_attempted=true;
            record.agent.as_mut().unwrap().idle_without_result_since_ms=None;
            mode.store(1,Ordering::SeqCst);
            assert_eq!(step(&journal,&mut record,&args,None).await.unwrap().phase,AgentPhase::Unknown);
            assert!(record.agent.as_ref().unwrap().prompt_attempted,"Grace period avoids racing projection");
            record.agent.as_mut().unwrap().idle_without_result_since_ms=Some(1);
            assert_eq!(step(&journal,&mut record,&args,None).await.unwrap().phase,AgentPhase::Unknown);
            assert!(record.agent.as_ref().unwrap().prompt_attempted);
            assert_eq!(posts.load(Ordering::SeqCst),2);
            assert_eq!(step(&journal,&mut record,&args,None).await.unwrap().phase,AgentPhase::Unknown);
            assert_eq!(posts.load(Ordering::SeqCst),2,"Observe a lost reply before another retry");
            record.agent.as_mut().unwrap().idle_without_result_since_ms=Some(1);
            mode.store(16,Ordering::SeqCst);
            assert_eq!(step(&journal,&mut record,&args,None).await.unwrap().phase,AgentPhase::Starting);
            assert_eq!(posts.load(Ordering::SeqCst),2,"A queued review must never be resubmitted");
            mode.store(17,Ordering::SeqCst);
            assert_eq!(step(&journal,&mut record,&args,None).await.unwrap().phase,AgentPhase::Running);
            assert_eq!(posts.load(Ordering::SeqCst),2,"An active review must never be resubmitted");
            let mut spec=record.command.agent_spec.clone().unwrap();
            assert!(restartable_controller(&spec));
            spec.read_only=false;
            assert!(!restartable_controller(&spec));
            spec.read_only=true;
            spec.discussion=true;
            assert!(!restartable_controller(&spec));
            spec.discussion=false;
            spec.continuation=Some(SessionContinuation {root_command_id:CommandId::new(),previous_command_id:CommandId::new()});
            assert!(!restartable_controller(&spec));
            let unsent_journal=Journal::open(&dir.path().join("unsent.db"),"http://localhost:7432",runner).unwrap();
            let mut unsent_command=record.command.clone();
            unsent_command.agent_spec.as_mut().unwrap().role.clear();
            unsent_command.agent_spec.as_mut().unwrap().read_only=false;
            let mut unsent=unsent_journal.receive(unsent_command).unwrap();
            unsent.agent=record.agent.clone();
            unsent.agent.as_mut().unwrap().prompt_attempted=false;
            unsent_journal.save(&unsent).unwrap();
            mode.store(0,Ordering::SeqCst);
            assert_eq!(step(&unsent_journal,&mut unsent,&args,None).await.unwrap().phase,AgentPhase::Unknown);
            assert_eq!(posts.load(Ordering::SeqCst),3,"An empty worker session can be recreated before any prompt was attempted");
            assert!(!unsent.agent.as_ref().unwrap().prompt_attempted,"Session recovery must not submit the worker prompt");
            assert_eq!(unsent.agent.as_ref().unwrap().recovery,Some(factory_protocol::AgentRecoveryAction::RestoreSession));
            server.abort();
            return;
        }
        let before=serde_json::to_value(&record.command.agent_progress).unwrap();
        let registration = args.opencode_registration.as_ref().unwrap();
        let credentials = std::fs::read(registration).unwrap();
        std::fs::write(registration, br#"{"url":"http://127.0.0.1:0","password":"test"}"#).unwrap();
        let error = step(&journal, &mut record, &args, None).await.unwrap_err();
        assert!(error.downcast_ref::<factory_opencode::ObservationReadFailed>().is_some());
        assert_eq!(serde_json::to_value(&record.command.agent_progress).unwrap(), before);
        assert_eq!(posts.load(Ordering::SeqCst), 0);
        std::fs::write(registration, credentials).unwrap();
        for failed_health in [11,12,13].into_iter().chain((!automatic_model).then_some(14)) {
            mode.store(failed_health,Ordering::SeqCst);
            let error = step(&journal, &mut record, &args, None).await.unwrap_err();
            assert!(error.downcast_ref::<factory_opencode::ObservationReadFailed>().is_some(),
                "The polling loop must recognize the observation failure without restarting the runner");
            assert_eq!(serde_json::to_value(&record.command.agent_progress).unwrap(),before);
            let restored=journal.receive(record.command.clone()).unwrap();
            assert_eq!(serde_json::to_value(&restored.command.agent_progress).unwrap(),before);
            assert_eq!(posts.load(Ordering::SeqCst),0,"Failed health reads cannot trigger any external write");
        }
        if !automatic_model {
            mode.store(15, Ordering::SeqCst);
            assert_eq!(step(&journal, &mut record, &args, None).await.unwrap().phase,
                AgentPhase::Running, "The same native session is observed again automatically after recovery");
            assert_eq!(posts.load(Ordering::SeqCst), 0, "Recovery must not replay the prompt");
        }
        if !automatic_model {
            let mut managed = args.clone();
            managed.managed_opencode = Some(dir.path().join("managed.json"));
            for native_mode in [46, 47] {
                mode.store(native_mode, Ordering::SeqCst);
                assert_eq!(step(&journal, &mut record, &managed, None).await.unwrap().phase,
                    AgentPhase::Finalizing, "An active native claim fences replacement even without a session projection");
            }
            mode.store(48, Ordering::SeqCst);
            assert!(step(&journal, &mut record, &managed, None).await.is_err(),
                "Unreadable recovery claims never authorize replacement");
            assert_eq!(posts.load(Ordering::SeqCst), 0);
        }
        mode.store(0,Ordering::SeqCst);
        for _ in 0..3 {
            let missing = step(&journal, &mut record, &args, None).await.unwrap();
            assert_eq!(missing.phase, if automatic_model { AgentPhase::Unknown } else { AgentPhase::Failed });
            if !automatic_model {
                assert_eq!(missing.summary, WORKER_SESSION_LOST);
                assert!(record.agent.as_ref().unwrap().prompt_attempted);
                assert!(record.agent.as_ref().unwrap().session_attempted);
                journal.save(&record).unwrap();
                record = journal.receive(record.command.clone()).unwrap();
                assert_eq!(posts.load(Ordering::SeqCst), 0,
                    "Repeated missing-session observations never create or resend a worker");
            }
        }
        mode.store(1, Ordering::SeqCst);
        assert_eq!(
            step(&journal, &mut record, &args, None).await.unwrap().phase,
            AgentPhase::Unknown
        );
        mode.store(3, Ordering::SeqCst);
        assert_eq!(
            step(&journal, &mut record, &args, None).await.unwrap().phase,
            AgentPhase::Unknown
        );
        mode.store(4, Ordering::SeqCst);
        assert_eq!(
            step(&journal, &mut record, &args, None).await.unwrap().phase,
            if automatic_model { AgentPhase::Unknown } else { AgentPhase::Finalizing }
        );
        if !automatic_model {
            record.agent.as_mut().unwrap().idle_without_result_since_ms = Some(1);
            let stopped = step(&journal, &mut record, &args, None).await.unwrap();
            assert_eq!(stopped.phase, AgentPhase::Failed);
            assert!(stopped.summary.contains("worktree retained"));
            assert_eq!(posts.load(Ordering::SeqCst), 0);

            mode.store(9, Ordering::SeqCst);
            assert_eq!(step(&journal, &mut record, &args, None).await.unwrap().phase, AgentPhase::WaitingInput);
            assert_eq!(record.question_snapshot.as_ref().unwrap().len(), 1);
            journal.save(&record).unwrap();
            let mut restored = journal.receive(record.command.clone()).unwrap();
            mode.store(4, Ordering::SeqCst); // OpenCode restarted; its native form waiter is gone.
            for _ in 0..3 {
                restored.agent.as_mut().unwrap().idle_without_result_since_ms = Some(1);
                assert_eq!(step(&journal, &mut restored, &args, None).await.unwrap().phase, AgentPhase::WaitingInput,
                    "A durable question never expires into a failed/stopped turn");
                assert_eq!(restored.question_snapshot.as_ref().unwrap().len(), 1);
                assert!(restored.agent.as_ref().unwrap().idle_without_result_since_ms.is_none());
            }
            assert_eq!(posts.load(Ordering::SeqCst), 0, "Waiting must not invent an answer or repost a prompt");
            mode.store(10, Ordering::SeqCst); // Explicit native answer settles the durable question.
            assert_eq!(step(&journal, &mut restored, &args, None).await.unwrap().phase, AgentPhase::Succeeded);
            assert!(restored.question_snapshot.as_ref().unwrap().is_empty());
            record = restored;
        }
        mode.store(2, Ordering::SeqCst);
        let result = step(&journal, &mut record, &args, None).await.unwrap();
        if automatic_model {
            assert_eq!(result.phase, AgentPhase::Unknown);
            assert!(result
                .summary
                .contains("Explicit project provider and model required"));
            assert!(record.agent.as_ref().unwrap().model.is_none());
            assert_eq!(posts.load(Ordering::SeqCst), 0);
            server.abort();
            return;
        }
        assert_eq!(result.phase, AgentPhase::Succeeded);
        assert_eq!(result.summary, "Finished and tested");
        assert_eq!(posts.load(Ordering::SeqCst), 0);
        capture(&mut record, &args).await.unwrap();
        let excerpt = record.excerpt.clone().unwrap();
        assert_eq!(
            excerpt.session_title.as_deref(),
            Some("OpenCode: Implement archive capture")
        );
        assert_eq!(excerpt.messages[0].text, "durable output\n");
        journal.save(&record).unwrap();
        mode.store(5, Ordering::SeqCst);
        assert!(capture(&mut record, &args).await.is_err());
        assert_eq!(record.excerpt, Some(excerpt.clone()));
        mode.store(2, Ordering::SeqCst);
        assert_eq!(
            pause(&journal, &mut record, &args).await.unwrap().0,
            PauseState::InterruptUnverified
        );
        assert_eq!(posts.load(Ordering::SeqCst), 0,"An idle session does not need another interrupt");
        let command = record.command.clone();
        drop(journal);
        let journal = Journal::open(args.journal.as_ref().unwrap(), &args.server, runner).unwrap();
        let mut record = journal.receive(command).unwrap();
        assert_eq!(record.excerpt, Some(excerpt));
        assert_eq!(
            pause(&journal, &mut record, &args).await.unwrap().0,
            PauseState::InterruptUnverified
        );
        assert_eq!(
            posts.load(Ordering::SeqCst),
            0,
            "An idle session remains untouched after restart"
        );
        for blocked in [6, 7, 8] {
            mode.store(blocked, Ordering::SeqCst);
            assert_eq!(
                pause(&journal, &mut record, &args).await.unwrap().0,
                PauseState::InterruptUnverified
            );
        }
        mode.store(4, Ordering::SeqCst);
        assert_eq!(
            pause(&journal, &mut record, &args).await.unwrap().0,
            PauseState::SessionInterrupted,
            "inactive interrupted session reconciles the lost response after restart"
        );
        assert_eq!(posts.load(Ordering::SeqCst), 1);
        record.agent.as_mut().unwrap().input_prompt=Some(format!("{}\nFactory handoff instructions",
            record.command.agent_spec.as_ref().unwrap().prompt));
        mode.store(36,Ordering::SeqCst);
        assert_eq!(pause(&journal,&mut record,&args).await.unwrap().0,PauseState::SessionInterrupted,
            "Pause reconciliation must compare the exact journalled handoff/file-enriched prompt");
        assert_eq!(posts.load(Ordering::SeqCst),1,"Reconciliation never sends another interrupt");
        let mut managed=args.clone();
        managed.managed_opencode=Some(dir.path().join("managed.json"));
        for missing in [46,47,48] {
            mode.store(missing,Ordering::SeqCst);
            assert!(pause(&journal,&mut record,&managed).await.is_err(),
                "Missing sessions must not settle a stop while execution/recovery remains active or unreadable");
        }
        mode.store(45,Ordering::SeqCst);
        for _ in 0..2 {
            let stopped=pause(&journal,&mut record,&managed).await.unwrap();
            assert_eq!(stopped.0,PauseState::SessionInterrupted);
            assert!(stopped.1.contains("nicht mehr vorhanden"));
            assert!(!stopped.2,"Missing sessions must not trigger compaction or transcript reads");
        }
        assert_eq!(posts.load(Ordering::SeqCst),1,"An absent idle session never triggers a write or prompt replay");
        record.agent.as_mut().unwrap().prompt_attempted = false;
        assert_eq!(
            pause(&journal, &mut record, &args).await.unwrap().0,
            PauseState::HeldBeforeExecution
        );
        assert_eq!(posts.load(Ordering::SeqCst), 1);
        server.abort();
    }
}
