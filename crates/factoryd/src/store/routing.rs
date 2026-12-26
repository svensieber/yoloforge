use super::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Decision {
    Discussion { reason: String },
    New {
        reason: String,
    },
    Session {
        session_id: CommandId,
        reason: String,
    },
    Wait {
        reason: String,
        #[serde(default)]
        question: Option<String>,
    },
    Defer {
        reason: String,
    },
    Discard {
        reason: String,
    },
    TargetGit {
        reason: String,
        worktree_prompt: Option<String>,
        git: TargetGitPlan,
    },
}
#[derive(Serialize, Deserialize)]
pub(super) struct Evaluation {
    pub candidates: Vec<CommandId>,
    pub input: String,
    #[serde(default)]
    pub max_parallel: u8,
    pub command: CommandId,
    pub decision: Option<Decision>,
    pub resolved: bool,
    pub after_ms: u64,
    pub attempts: u32,
    #[serde(default)]
    pub question_id: Option<QuestionId>,
}
pub(super) enum Route {
    Discussion,
    New,
    Session(CommandId),
    TargetGit { worktree_prompt: Option<String>, git: TargetGitPlan },
    Pending,
}
fn clip(s: &str, max: usize) -> String {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].into()
}

fn intent_title(title: &str) -> Option<String> {
    if title.chars().any(|c| c.is_control() && !c.is_whitespace()) {
        return None;
    }
    let title = title.split_whitespace().take(5).collect::<Vec<_>>().join(" ");
    let title = clip(&title, 120).trim_end().to_owned();
    (!title.is_empty()).then_some(title)
}

fn response_object(summary: &str) -> Option<serde_json::Map<String, serde_json::Value>> {
    let response = summary.trim();
    // Some models wrap an otherwise valid response in a Markdown code fence.
    let json = if let Some((fence, rest)) = response.split_once('\n') {
        if matches!(fence.trim_end(), "```json" | "```") {
            rest.strip_suffix("\n```")?.trim()
        } else {
            response
        }
    } else {
        response
    };
    serde_json::from_str(json).ok()
}

const MCP_TITLE_PREFIX: &str = "title-mcps-v1:";

fn inferred_mcps(value: &serde_json::Value, choices: &BTreeMap<String, String>) -> Option<BTreeSet<String>> {
    let mut ids = BTreeSet::new();
    for item in value.as_array()? {
        let id = item.as_str()?;
        if choices.contains_key(id) {
            ids.insert(id.to_owned());
        }
    }
    Some(ids)
}

#[test]
fn stateless_title_inference_accepts_only_offered_ids() {
    let choices = BTreeMap::from([("blender".into(), "Blender".into())]);
    for (response, expected) in [
        (serde_json::json!(["blender", "unknown", "blender"]), Some(BTreeSet::from(["blender".into()]))),
        (serde_json::json!([]), Some(BTreeSet::new())),
        (serde_json::json!([42]), None),
        (serde_json::Value::Null, None),
    ] {
        assert_eq!(inferred_mcps(&response, &choices), expected);
    }
}

fn save_title(tx: &Transaction<'_>, ticket: &mut Ticket, title: String) -> Result<()> {
    if ticket.intent_title.is_none() {
        ticket.intent_title = Some(title);
        // A generated heading is not a user edit. In particular it must not
        // invalidate the revision held by an open draft editor.
        tx.execute("UPDATE tickets SET intent_title=$2 WHERE id=$1",
            params![ticket.id.to_string(), ticket.intent_title.as_deref()])?;
        event(tx, "ticket.updated", ticket.id.to_string(), ticket)?;
    }
    Ok(())
}

fn streamed_title(text: &str) -> Option<String> {
    let text = text.trim_start();
    let text = match text.split_once('\n') {
        Some((fence, rest)) if matches!(fence.trim_end(), "```json" | "```") => rest,
        _ => text,
    };
    let text = text.trim_start().strip_prefix('{')?.trim_start();
    let text = text.strip_prefix("\"intent_title\"")?.trim_start().strip_prefix(':')?.trim_start();
    // Parse only the first value: the rest of the routing response may not exist yet.
    let prefix = clip(text, 1024);
    let mut values = serde_json::Deserializer::from_str(&prefix).into_iter::<String>();
    let title = values.next()?.ok()?;
    if !prefix[values.byte_offset()..].trim_start().starts_with([',', '}']) {
        return None;
    }
    intent_title(&title)
}

#[test]
fn streamed_intent_title_requires_a_complete_nonempty_value() {
    for text in [r#"{"action":"new"}"#, r#"{"intent_title":"  "}"#,
        r#"{"intent_title":"Partial"#, r#"{"intent_title":"Missing delimiter""#] {
        assert_eq!(streamed_title(text), None, "{text}");
    }
    assert_eq!(streamed_title("```json\n{\"intent_title\":\"  Suche   schneller  machen \",").as_deref(),
        Some("Suche schneller machen"));
}

pub(super) fn save_streamed_title(
    tx: &Transaction<'_>, command: &RunnerCommand, messages: &[serde_json::Value],
) -> Result<bool> {
    if command.state != CommandState::Accepted || !command.agent_spec.as_ref()
        .is_some_and(|spec| spec.read_only && spec.role == "orchestrator" && spec.continuation.is_none())
    {
        return Ok(false);
    }
    let Some(title) = messages.iter().filter(|message| message["type"] == "assistant")
        .filter_map(|message| message["content"].as_array())
        .filter_map(|parts| parts.iter().find(|part| part["type"] == "text"))
        .filter_map(|part| part["text"].as_str())
        .find_map(streamed_title)
    else { return Ok(false); };
    // Both legacy routing and independent title requests can stream a title.
    // Only the current attempt may write it. The scheduler owns the handoff.
    let ticket=super::relational::select_tickets(tx,
        "SELECT t.id FROM intent_input_commands i
         JOIN tickets t ON t.id=i.ticket_id JOIN active_projects p ON p.id=t.project_id
          WHERE i.command_id=$1 AND (
              EXISTS(SELECT 1 FROM task_routing r WHERE r.ticket_id=t.id AND r.command_id=$1)
               OR EXISTS(SELECT 1 FROM task_title_runs r WHERE r.ticket_id=t.id AND r.command_id=$1
                   AND NOT starts_with(r.input,$2)))
            AND t.intent_title IS NULL AND (NOT t.draft OR t.title_input_event IS NOT NULL)
           AND NOT EXISTS(SELECT 1 FROM deleted_intents d WHERE d.ticket_id=t.id)",
         params![command.id.to_string(), MCP_TITLE_PREFIX])?.pop();
    if let Some(mut ticket) = ticket {
        save_title(tx, &mut ticket, title)?;
        return Ok(true);
    }
    Ok(false)
}

pub(super) const OLD_SYNC_WAIT_NOTE: &str = "Kein Runner mit bestätigtem Projektstand: Online-Runner und Git-Quelle prüfen.";

// Match only former Factory-generated boilerplate, never arbitrary log text.
pub(super) const ROUTINE_NOTES: &[&str] = &[
    "",
    OLD_SYNC_WAIT_NOTE,
    "Der gewählte Runner hat den bestätigten Projektstand noch nicht. Git-Synchronisation des Runners prüfen.",
    "Wartet auf einen kompatiblen Runner für den bestätigten Projektstand.",
    "Wartet auf einen verfügbaren Runner mit Projektstand.",
    "Wartet auf eine nutzbare Projektquelle auf einem passenden Runner.",
    "Wartet auf den für Claude Agent ausgewählten Runner mit den benötigten Modellen und dem Projektstand.",
    "Wartet auf den gewählten Runner.",
    "Auto: Neuer Auftrag verwendet den letzten bestätigten Projektstand aus der Factory.",
    "Dieser Intent erhält eine eigene OpenCode-Session.",
    "Orchestrator kann noch nicht starten; Projektprofil, Runner-Zuordnung und Steuerung pruefen",
];

pub(super) fn visible_note(text: &str) -> Option<&str> {
    (!ROUTINE_NOTES.contains(&text.trim())).then_some(text)
}

pub(super) fn note(tx: &Transaction<'_>, t: &mut Ticket, text: &str) -> Result<()> {
    let text = clip(text, 1024);
    let unchanged:bool=tx.query_row("SELECT status=$2 FROM tickets WHERE id=$1",
        params![t.id.to_string(),t.status.code()],|r|r.get(0))?;
    if t.routing_note == text && unchanged {
        return Ok(());
    }
    t.routing_note = text;
    t.revision.0 += 1;
    t.updated_unix_ms = super::super::unix_ms();
    super::relational::save_ticket_header(tx,t)?;
    event(tx, "task.routing", t.id.to_string(), t)
}
fn save(tx: &Transaction<'_>, id: TicketId, e: &Evaluation) -> Result<()> {
    super::input_purges::remember(tx, id, e.command)?;
    super::workflow_storage::save_routing_evaluation(tx, id, e, false)
}

fn save_evaluation(tx: &Transaction<'_>, id: TicketId, e: &Evaluation, title_only: bool) -> Result<()> {
    if !title_only { return save(tx, id, e); }
    super::input_purges::remember(tx, id, e.command)?;
    super::workflow_storage::save_routing_evaluation(tx, id, e, true)
}

pub(super) fn close_clarification(tx: &Transaction<'_>, ticket: TicketId) -> Result<()> {
    if let Some(id) = super::workflow_storage::load_routing_evaluation(tx, ticket, false)?.and_then(|e| e.question_id) {
        let mut question = super::questions::load(tx, id)?;
        if question.state == QuestionState::Pending {
            question.state = QuestionState::Unknown;
            super::questions::save(tx, &mut question)?;
        }
        tx.execute("DELETE FROM task_routing WHERE ticket_id=$1", [ticket.to_string()])?;
    }
    Ok(())
}

pub(super) fn answer_clarification(
    tx: &Transaction<'_>, value: &mut Question, body: &AnswerQuestion,
) -> Result<bool> {
    let ticket=super::relational::select_tickets(tx,
        "SELECT t.id FROM task_routing r JOIN tickets t ON t.id=r.ticket_id
         JOIN active_projects p ON p.id=t.project_id
         WHERE r.question_id=$1 AND r.command_id=$2
         AND NOT EXISTS(SELECT 1 FROM deleted_intents d WHERE d.ticket_id=t.id)",
        params![value.id.to_string(), value.command_id.to_string()])?.pop();
    let Some(mut ticket) = ticket else { return Ok(false); };
    if value.state != QuestionState::Pending || ticket.draft || ticket.execution_command.is_some()
        || ticket.requested_session.is_some()
        || !matches!(ticket.status.lifecycle(), TicketState::Backlog | TicketState::Ready)
    {
        return Err(StoreError::WorkConflict);
    }
    let answer = super::questions::clarification_text(body)?;
    let prompt = ticket.prompt.as_mut().ok_or(StoreError::WorkConflict)?;
    *prompt = embedded_prompt!("orchestrator/routing-answer.md", prompt = prompt, answer = answer,
        question = value.external.payload["fields"][0]["title"].as_str()
            .unwrap_or(embedded_prompt!("orchestrator/routing-default-question.md")));
    ticket.description.clone_from(prompt);
    ticket.routing_note = "Rückfrage beantwortet — wartet auf Orchestrator".into();
    super::scheduler::save_ticket(tx, &mut ticket)?;
    tx.execute("DELETE FROM task_routing WHERE ticket_id=$1", [ticket.id.to_string()])?;
    value.answer = Some(body.answer.clone());
    value.answer_request = Some(body.request_id);
    value.state = QuestionState::Answered;
    super::questions::save(tx, value)?;
    Ok(true)
}
fn candidates(tx: &Transaction<'_>, project: ProjectId) -> Result<Vec<RunnerCommand>> {
    // Two set-based metadata reads replace two queries for every historical
    // stream. Exclude retired/moved workspaces before fetching execution bodies.
    let published = super::work::published_worktrees(tx, project)?.into_iter().collect::<Vec<_>>();
    let changed = changed_locations(tx, project)?
        .into_iter()
        .map(|(stream, root)| format!("{stream}/{root}"))
        .collect::<Vec<_>>();
    super::command_storage::select(
        tx,
        "SELECT c.id FROM commands c
         JOIN streams s ON s.id=c.stream_id
         LEFT JOIN command_agents ca ON ca.command_id=c.id
         WHERE s.project_id=$1 AND c.kind='run_agent' AND NOT COALESCE(ca.read_only,false)
           AND c.rowid=(SELECT MAX(c2.rowid) FROM commands c2
               LEFT JOIN command_agents ca2 ON ca2.command_id=c2.id
               LEFT JOIN command_results cr2 ON cr2.command_id=c2.id
               WHERE c2.stream_id=c.stream_id AND c2.kind='run_agent'
                 AND NOT ((COALESCE(ca2.role,'')=$2 OR COALESCE(ca2.direct_merge_prompt,false))
                     AND c2.state='succeeded' AND COALESCE(cr2.publication_confirmed_prefix,false)))
           AND NOT (c.stream_id=ANY($3::text[]))
           AND NOT ((c.stream_id || '/' || COALESCE(ca.continuation_root,c.id))=ANY($4::text[]))
         ORDER BY c.rowid DESC NULLS LAST",
        params![project.to_string(), APPROVED_PUBLICATION_ROLE, published, changed],
    )
}

fn changed_locations(tx: &Transaction<'_>,project: ProjectId) -> Result<std::collections::BTreeSet<(StreamId,CommandId)>> {
    let mut statement=tx.prepare(&super::structured_storage::archive_header_query("SELECT DISTINCT c.stream_id,COALESCE(ca.continuation_root,c.id)
        FROM archive_messages a
        JOIN commands c ON c.id=a.command_id
        LEFT JOIN command_agents ca ON ca.command_id=c.id
        JOIN streams s ON s.id=c.stream_id
        WHERE s.project_id=$1 AND a.location_switched"))?;
    let mut changed=std::collections::BTreeSet::new();
    for row in statement.query_map([project.to_string()],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?)))? {
        let (stream,root)=row?;
        changed.insert((stream.parse().map_err(|_|StoreError::Internal)?,root.parse().map_err(|_|StoreError::Internal)?));
    }
    Ok(changed)
}

// An OpenCode location switch does not update Factory's pinned workspace.
// Until the runner can attest a new binding, keep that session out of routing.
#[cfg(test)]
fn session_location_changed(tx: &Transaction<'_>, command: &RunnerCommand) -> Result<bool> {
    let root = command.session_root().to_string();
    Ok(tx.query_row(
        &super::structured_storage::archive_header_query("SELECT EXISTS(SELECT 1 FROM commands c
            LEFT JOIN command_agents ca ON ca.command_id=c.id
            JOIN archive_messages a ON a.command_id=c.id
            WHERE c.stream_id=$1
              AND COALESCE(ca.continuation_root,c.id)=$2
               AND a.location_switched)"),
        params![command.stream_id.to_string(), root],
        |row| row.get(0),
    )?)
}

#[cfg(test)]
mod native_archive_tests {
    use super::*;

    #[test]
    fn location_routing_preserves_native_nuls_and_detects_real_location_changes() {
        let store = Store::open_test(std::path::Path::new(":memory:")).unwrap();
        let mut db = store.0.get().unwrap();
        let tx = db.transaction().unwrap();
        tx.execute_batch("SET CONSTRAINTS ALL DEFERRED").unwrap();
        let command = RunnerCommand {
            id: CommandId::new(), stream_id: StreamId::new(), runner_id: RunnerId::new(),
            intent_key: None, ownership_epoch: 1, kind: CommandKind::RunAgent,
            state: CommandState::Succeeded, result: None, workspace_spec: None,
            agent_spec: None, agent_progress: None, created_unix_ms: 1,
        };
        super::command_storage::insert(&tx, &command).unwrap();
        for (index, (message, changed)) in [
            (serde_json::json!({"type":"assistant","content":[{"text":"U\u{0000}T\u{0000}F\u{0000}"}]}), false),
            (serde_json::json!({"type":"location-switched","previous":{"location":{"directory":"C:\\work"}},
                "location":{"directory":"C:\\work"},"note":"\u{0000}"}), false),
            (serde_json::json!({"type":"location-switched","previous":{"location":{"directory":"C:\\work"}},
                "location":{"directory":"C:\\other"},"note":"\u{0000}"}), true),
        ].into_iter().enumerate() {
            let raw = message.to_string();
            let id = format!("message-{index}");
            let seq = super::structured_storage::insert_archive_message(
                &tx, command.id, &id, "test", 1, 1, &message, raw.len(),
            ).unwrap();
            assert_eq!(session_location_changed(&tx, &command).unwrap(), changed);
            let retained = super::structured_storage::archive_messages_by_sequences(&tx, &[seq]).unwrap();
            assert_eq!(retained.get(&seq), Some(&message));
        }
    }
}

fn cannot_continue(command: &RunnerCommand) -> bool {
    command.agent_spec.as_ref().is_some_and(|spec|
        matches!(spec.role.as_str(), MERGER_ROLE | APPROVED_PUBLICATION_ROLE) || factory_protocol::directs::is_manual_role(&spec.role))
        || command_publication_blocked(command)
        || (command.state == CommandState::Failed
            && !matches!(&command.result, Some(CommandOutput::Agent { agent }) if agent.phase == AgentPhase::Interrupted))
}

pub(super) fn route(
    tx: &Transaction<'_>, t: &mut Ticket,
) -> Result<Route> {
    let restart: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM events e
        WHERE e.aggregate_id=$1 AND e.kind='task.workspace_requeued'
        AND NOT EXISTS(SELECT 1 FROM events n WHERE n.aggregate_id=e.aggregate_id
            AND n.kind IN ('scheduler.started','intent.action') AND n.sequence>e.sequence))",
        [t.id.to_string()], |row| row.get(0))?;
    if restart { return Ok(Route::New); }
    let explicit = super::manual_sessions::pending_discussion_action(tx, t.id)?;
    if explicit.as_deref() == Some("implementation.restart") {
        t.status = TicketState::ImplementationQueued;
        return Ok(Route::New);
    }
    if explicit.as_deref() == Some("discussion.restart") {
        t.status=TicketState::DiscussionQueued;
        note(tx, t, DISCUSSION_OPEN_NOTE)?;
        return Ok(Route::Discussion);
    }
    if explicit.as_deref() == Some("discussion.implement") {
        t.status=TicketState::ImplementationQueued;
        note(tx, t, IMPLEMENT_DISCUSSION)?;
        return Ok(Route::New);
    }
    Ok(initial_route(t.requested_session, t.session_prompt_request.is_some()))
}

// Ordinary intents never inherit another intent's conversation. Only the
// explicit session-prompt flow may continue an existing native session.
fn initial_route(requested: Option<CommandId>, session_prompt: bool) -> Route {
    match requested.filter(|_| session_prompt) {
        Some(root) => Route::Session(root),
        None => Route::New,
    }
}

#[test]
fn stateless_new_intents_are_fresh_unless_explicitly_submitted_to_a_session() {
    let root = CommandId::new();
    for requested in [None, Some(root)] {
        assert!(matches!(initial_route(requested, false), Route::New));
    }
    assert!(matches!(initial_route(None, true), Route::New));
    assert!(matches!(initial_route(Some(root), true), Route::Session(actual) if actual == root));
}

/// While a title run is queued or running, and after it ended without a title,
/// only changed settings can advance the Intent; an edit deletes the run.
/// Checking all of them in every pass keeps other writes waiting.
const TITLE_RECHECK_MS: u64 = 60_000;
const UNTITLED_INTENTS: &str = "SELECT t.id FROM tickets t WHERE t.project_id=$1
        AND t.prompt IS NOT NULL AND t.intent_title IS NULL
        AND (t.status<>'done' OR NOT EXISTS(SELECT 1 FROM direct_result_intents d WHERE d.ticket_id=t.id))
        AND (NOT t.draft OR t.title_input_event IS NOT NULL)
        AND NOT EXISTS(SELECT 1 FROM deleted_intents d WHERE d.ticket_id=t.id)
        AND (t.draft OR NOT EXISTS(SELECT 1 FROM task_edits e WHERE e.ticket_id=t.id AND e.expires_ms>$2))
        AND NOT EXISTS(SELECT 1 FROM task_title_runs r LEFT JOIN commands c ON c.id=r.command_id
            WHERE r.ticket_id=t.id AND r.after_ms>$2 AND (r.resolved OR c.state IN ('pending','accepted')))
        ORDER BY t.rowid";

fn defer_title_check(tx: &Transaction<'_>, id: TicketId, now: u64) -> Result<()> {
    tx.execute("UPDATE task_title_runs SET after_ms=$2 WHERE ticket_id=$1",
        params![id.to_string(), now + TITLE_RECHECK_MS])?;
    Ok(())
}

/// Naming is Factory control-plane metadata, not an implementation admission
/// gate. Failures stay in history; no Runner or project checkout is required.
pub(super) fn advance_queued_titles(tx: &Transaction<'_>, p: &SchedulerPolicy) -> Result<()> {
    let now = super::super::unix_ms();
    let candidates=super::relational::select_tickets(tx,UNTITLED_INTENTS,params![p.project_id.to_string(),now])?;
    for mut ticket in candidates {
        tx.execute_batch("SAVEPOINT intent_title")?;
        match evaluate(tx, p, &mut ticket, None, Vec::new(), true) {
            Ok(_) => {},
            Err(StoreError::WorkConflict | StoreError::Invalid(_) | StoreError::RevisionConflict(_)) =>
                tx.execute_batch("ROLLBACK TO intent_title")?,
            Err(error) => return Err(error),
        }
        tx.execute_batch("RELEASE intent_title")?;
    }
    Ok(())
}

pub(super) fn title_input_event(db: &Connection, id: TicketId) -> Result<Option<u64>> {
    Ok(db.query_row("SELECT title_input_event FROM tickets WHERE id=$1", [id.to_string()], |r| r.get(0))?)
}

pub(super) fn saved_title_input(db: &Connection, sequence: u64) -> Result<Ticket> {
    let value = super::structured_storage::event_payloads_by_sequences(db, &[sequence])?.remove(&sequence)
        .ok_or(StoreError::Internal)?;
    Ok(serde_json::from_value(value)?)
}

fn evaluate(
    tx: &Transaction<'_>, p: &SchedulerPolicy, t: &mut Ticket, _seed: Option<&CheckpointImport>,
    available: Vec<RunnerCommand>, title_only: bool,
) -> Result<Route> {
    let note = |tx: &Transaction<'_>, t: &mut Ticket, text: &str| {
        if title_only { Ok(()) } else { note(tx, t, text) }
    };
    let project=super::relational::load_project(tx,t.project_id)?;
    let pins = super::models::ticket(tx, t.id)?;
    let mut implementer_profile = project.profile.clone();
    if let Some(model) = pins.as_ref().and_then(|m| m.implementer.as_ref()).filter(|_| !title_only) {
        match super::models::require_available(tx, model) {
            Err(StoreError::Invalid(reason)) => {
                if !title_only {t.status=TicketState::ModelProblem;}
                note(tx, t, reason)?;
                return Ok(Route::Pending);
            }
            result => result?,
        }
        super::models::apply(&mut implementer_profile, model);
    }
    let title_model = if title_only && pins.as_ref().is_none_or(|m| m.orchestrator.is_none()) {
        super::models::role_selection(tx, t.project_id, "orchestrator")?
    } else { None };
    let orchestrator = pins.as_ref().and_then(|m| m.orchestrator.as_ref()).or(title_model.as_ref());
    if let Some(model) = orchestrator {
        match super::models::require_available(tx, model) {
            Err(StoreError::Invalid(reason)) => {
                if !title_only {t.status=TicketState::ModelProblem;}
                note(tx, t, reason)?;
                return Ok(Route::Pending);
            }
            result => result?,
        }
    }
    let mut catalog = Vec::new();
    let mut offered = Vec::new();
    let local_only = !title_only && super::models::ticket_requires_local(tx, t)?;
    for c in available.iter().filter(|c| !cannot_continue(c)).take(16) {
        if c.agent_spec
            .as_ref()
            .is_none_or(|a| a.profile != implementer_profile)
        {
            continue;
        }
        let owner = super::work::stream(tx, c.stream_id)?;
        if local_only && !super::models::claude_ticket_ready(tx, t, owner.runner_id)? { continue; }
        if super::manual_sessions::held(tx, owner.id)? || super::validation::awaiting(tx, owner.id)? {
            continue;
        }
        if super::sessions::closed(tx, c.session_root())?
            || super::termination::load(tx, c.id)?.is_some()
        {
            continue;
        }
        let summary = c
            .agent_progress
            .as_ref()
            .map(|a| a.summary.as_str())
            .or(match &c.result {
                Some(CommandOutput::Agent { agent }) => Some(agent.summary.as_str()),
                _ => None,
            })
            .unwrap_or("");
        catalog.push(serde_json::json!({"session_id":c.session_root(),"state":c.state,"goal":clip(&owner.goal,180),"summary":clip(summary,300)}));
        if serde_json::to_vec(&catalog)?.len() > 6000 {
            catalog.pop();
            break;
        }
        offered.push(c.session_root());
    }
    let title_input = if title_only { title_input_event(tx, t.id)? } else { None };
    let mcp_choices = if title_only { super::mcp::title_choices(tx, t.project_id)? } else { BTreeMap::new() };
    let input = if let Some(sequence) = title_input {
        format!("title-only:saved:{sequence}")
    } else {
        let evidence = (&t.prompt, &t.description, &t.images, &t.files, &implementer_profile);
        let input = format!("{:x}", Sha256::digest(serde_json::to_vec(&(evidence, orchestrator))?));
        if title_only {
            format!("title-only:{}:{input}", t.intent_title_requested_unix_ms.unwrap_or_default())
        } else { format!("routing-v2:{input}") }
    };
    let input = if mcp_choices.is_empty() { input } else {
        format!("{MCP_TITLE_PREFIX}{input}:{:x}", Sha256::digest(serde_json::to_vec(&mcp_choices)?))
    };
    let now = super::super::unix_ms();
    let mut previous = super::workflow_storage::load_routing_evaluation(tx, t.id, title_only)?;
    // Historical Runner evaluations cannot reserve Factory control-plane work.
    // Their original commands and archives remain intact; a fresh Factory
    // evaluation replaces only the workflow's current attempt.
    if let Some(e) = &previous {
        let command = super::command_storage::load(tx, e.command)?;
        if !super::factory_orchestrator::is_command(&command) {
            if matches!(command.state, CommandState::Pending | CommandState::Accepted) {
                super::tasks::stop_closed_command(tx, command)?;
            }
            previous = None;
        }
    }
    if previous.as_ref().is_some_and(|e| e.input != input) {
        if !title_only { close_clarification(tx, t.id)?; }
        previous = None;
    }
    if let Some(e) = &mut previous {
        let c=super::command_storage::load(tx,e.command)?;
        if matches!(c.state, CommandState::Pending | CommandState::Accepted) {
            if title_only { defer_title_check(tx, t.id, now)?; }
            return Ok(Route::Pending);
        }
        if !e.resolved {
            if let Some(CommandOutput::Agent { agent }) = &c.result {
                if agent.phase == AgentPhase::Succeeded {
                    if let Some(mut result) = response_object(&agent.summary) {
                        if let Some(title) = result.remove("intent_title").as_ref()
                            .and_then(serde_json::Value::as_str).and_then(intent_title)
                        {
                            if mcp_choices.is_empty() {
                                save_title(tx, t, title)?;
                            } else if let Some(ids) = inferred_mcps(&result["required_mcps"], &mcp_choices) {
                                super::mcp::save_inferred(tx, t.id, ids)?;
                                save_title(tx, t, title)?;
                            }
                        }
                        if !title_only {
                            e.decision = serde_json::from_value(serde_json::Value::Object(result)).ok();
                        }
                    }
                }
            }
            e.resolved = true;
            e.after_ms = now + 15_000;
            save_evaluation(tx, t.id, e, title_only)?;
            event(
                tx,
                if title_only { "orchestrator.title_result" } else { "orchestrator.decision" },
                t.id.to_string(),
                &serde_json::json!({"command_id":e.command,"decision":e.decision}),
            )?;
        }
        if title_only && t.intent_title.is_some() { return Ok(Route::Pending); }
        match &e.decision {
            _ if title_only => {},
            Some(Decision::Session { session_id, .. })
                if e.candidates.contains(session_id) && available.iter()
                    .find(|c| c.session_root() == *session_id).is_none_or(cannot_continue) =>
            {
                e.decision = Some(Decision::New { reason: "Die bisherige Session kann nicht fortgesetzt werden.".into() });
                save(tx, t.id, e)?;
                note(tx, t, "Orchestrator wechselt auf eine neue Session.")?;
                return Ok(Route::New);
            }
            Some(Decision::Discussion { .. }) => {
                t.status=TicketState::DiscussionQueued;
                note(tx, t, DISCUSSION_OPEN_NOTE)?;
                return Ok(Route::Discussion);
            }
            Some(Decision::New { reason }) => {
                t.status=TicketState::Ready;
                note(tx, t, &format!("Orchestrator: neue Session. {reason}"))?;
                return Ok(Route::New);
            }
            Some(Decision::Session { session_id, reason })
                if e.candidates.contains(session_id) && offered.contains(session_id) =>
            {
                note(
                    tx,
                    t,
                    &format!("Orchestrator: vorhandene Session. {reason}"),
                )?;
                return Ok(Route::Session(*session_id));
            }
            Some(Decision::Wait { .. }) => {
                // Older prompts/results created a controller-owned clarification.
                // Retire that form and give the original intent to an Implementer,
                // who can ask the user in the ordinary work session.
                close_clarification(tx, t.id)?;
                e.question_id = None;
                e.decision = Some(Decision::New {
                    reason: "Rückfragen zum Auftrag klärt der Implementer in seiner Session.".into(),
                });
                save(tx, t.id, e)?;
                note(tx, t, "Orchestrator: Übergabe an Implementer; Rückfragen erfolgen in dessen Session.")?;
                return Ok(Route::New);
            }
            Some(Decision::Defer { reason }) => {
                t.status=TicketState::DispatchWaiting;
                note(tx, t, &format!("Orchestrator wartet: {reason}"))?;
                return Ok(Route::Pending);
            }
            Some(Decision::Discard { reason }) if !reason.trim().is_empty()
                && reason.len() <= 768 && !reason.chars().any(char::is_control) =>
            {
                // Called only for unassigned queued intents. Cancellation retains
                // the original contents and history without starting a worker.
                t.status = TicketState::Cancelled;
                t.routing_note.clear(); // Persist the status even if the same reason was recorded before.
                note(tx, t, &format!("Orchestrator: Intent verworfen. {reason}"))?;
                return Ok(Route::Pending);
            }
            Some(Decision::TargetGit { worktree_prompt, git, .. })
                if git.valid() && !git.resume && worktree_prompt.as_ref().is_none_or(|prompt|
                    !prompt.trim().is_empty()
                        && !prompt.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))) =>
            {
                return Ok(Route::TargetGit { worktree_prompt: worktree_prompt.clone(), git: git.clone() });
            }
            Some(Decision::TargetGit { worktree_prompt, git, .. })
                if git.valid() && worktree_prompt.as_ref().is_none_or(|prompt|
                    !prompt.trim().is_empty() && prompt.len() <= 15900
                        && !prompt.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))) =>
            {
                return Ok(Route::TargetGit { worktree_prompt: worktree_prompt.clone(), git: git.clone() });
            }
            _ => {
                let reason = if c.state == CommandState::Failed {
                    "Factory-Orchestrator: Lauf fehlgeschlagen. Details im Orchestrator-Verlauf."
                } else {
                    "Orchestrator: Ungültige Entscheidung; wird erneut angefragt."
                };
                t.status=TicketState::DispatchRetry;
                note(tx, t, reason)?;
            }
        }
        // Naming never gates implementation. Preserve the actual failed
        // evaluation rather than claiming that a fallback title was generated.
        if e.resolved {
            if title_only {
                defer_title_check(tx, t.id, now)?;
                return Ok(Route::Pending);
            }
            e.decision=Some(Decision::New {reason:"Routing fehlgeschlagen; ursprünglicher Intent startet in einer neuen Session.".into()});
            save(tx,t.id,e)?;
            t.status=TicketState::Ready;
            note(tx,t,"Routing fehlgeschlagen; ursprünglicher Intent startet in einer neuen Session.")?;
            return Ok(Route::New);
        }
        if now < e.after_ms {
            return Ok(Route::Pending);
        }
    }
    let owner = super::factory_orchestrator::controller(tx, t.project_id)?;
    if orchestrator.is_none() && (project.profile.provider_id.is_empty() || project.profile.model_id.is_empty()) {
        let reason = "Orchestrator benötigt ein Modell. Unter Default-Modelle das Orchestrator-Modell beziehungsweise den Zugang konfigurieren; danach wird automatisch erneut geprüft.";
        if !title_only {
            t.status=TicketState::ModelProblem;
            note(tx, t, reason)?;
            event(tx, "scheduler.blocked", t.id.to_string(),
                &serde_json::json!({"reason": reason, "missing_model": true}))?;
        }
        return Ok(Route::Pending);
    }
    // A draft may have been edited before a Runner became available, or while
    // an earlier attempt was running. Retries must still name the same input.
    let saved = title_input.map(|seq| saved_title_input(tx, seq)).transpose()?;
    let prompt_source = saved.as_ref().unwrap_or(t);
    let task = prompt_source.prompt.as_deref().unwrap_or(&prompt_source.description);
    let prompt = if title_only && !mcp_choices.is_empty() {
        embedded_prompt!("orchestrator/title-and-mcps.md", task = serde_json::to_string(&clip(task, 16_000))?,
            mcps = serde_json::to_string(&mcp_choices)?)
    } else if title_only {
        embedded_prompt!("orchestrator/title-intent.md", task = serde_json::to_string(&clip(task, 16_000))?)
    } else {
        embedded_prompt!("orchestrator/route-task.md", max_parallel = p.max_parallel,
            candidates = serde_json::to_string(&catalog)?, task = serde_json::to_string(&task)?)
    };
    let mut c = Store::enqueue_with_model(
        tx,
        owner.id,
        &EnqueueCommand {
            request_id: RequestId::new(),
            expected_revision: owner.revision,
            kind: CommandKind::RunAgent,
            prompt: Some(prompt),
        },
        None,
        "orchestrator",
        orchestrator,
    )?;
    let spec = c.agent_spec.as_mut().ok_or(StoreError::Internal)?;
    spec.role = "orchestrator".into();
    if !title_only { spec.prompt.push_str(embedded_prompt!("orchestrator/routing-decision-rules.md")); }
    // Routing needs attachment names, not arbitrary binary data for a read-only model.
    if !prompt_source.files.is_empty() {
        spec.prompt.push_str(&embedded_prompt!("orchestrator/attachment-names.md",
            files = prompt_source.files
                .iter()
                .map(|f| f.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    super::work::save_command(tx, &c, "pending")?;
    save_evaluation(
        tx,
        t.id,
        &Evaluation {
            candidates: offered,
            input,
            max_parallel: p.max_parallel,
            command: c.id,
            decision: None,
            resolved: false,
            after_ms: 0,
            attempts: previous.map_or(1, |e| e.attempts.saturating_add(1)),
            question_id: None,
        },
        title_only,
    )?;
    event(tx, if title_only { "task.title_run" } else { "task.routing_run" },
        t.id.to_string(), &serde_json::json!({"command_id": c.id}))?;
    if !title_only {t.status=TicketState::Dispatching;}
    note(tx, t, "Orchestrator entscheidet ueber die Session")?;
    Ok(Route::Pending)
}

pub(super) fn assigned_git(tx: &Transaction<'_>, id: TicketId) -> Result<Option<TargetGitPlan>> {
    Ok(match super::workflow_storage::load_routing_evaluation(tx, id, false)?.and_then(|e| e.decision) {
        Some(Decision::TargetGit { git, worktree_prompt: Some(_), .. }) => Some(git),
        _ => None,
    })
}

pub(super) fn continue_task(
    tx: &Transaction<'_>,
    t: &mut Ticket,
    root: CommandId,
    prompt: &str,
) -> Result<Option<RunnerId>> {
    let all = candidates(tx, t.project_id)?;
    let Some(previous) = all.iter().find(|c| c.session_root() == root) else {
        unusable_session(tx, t, root)?;
        return Ok(None);
    };
    let owner = super::work::stream(tx, previous.stream_id)?;
    if owner.ticket_ids.as_slice() != [t.id] {
        // A pre-upgrade queued prompt is already a separate Intent. Keep its
        // input, but do not append it to another Intent's native history.
        t.requested_session = None;
        t.session_prompt_request = None;
        t.status = TicketState::Ready;
        note(tx, t, "")?;
        return Ok(None);
    }
    if retired_session(tx, root, owner.id)? || cannot_continue(previous) {
        unusable_session(tx, t, root)?;
        return Ok(None);
    }
    if super::models::ticket_requires_local(tx, t)? && !super::models::claude_ticket_ready(tx, t, owner.runner_id)? {
        t.status = TicketState::WaitingSession;
        note(tx, t, "Wartet auf den für Claude Agent ausgewählten Runner und die benötigten Modelle.")?;
        return Ok(None);
    }
    if previous.state != CommandState::Succeeded
        && !(previous.state == CommandState::Failed
            && matches!(&previous.result, Some(CommandOutput::Agent { agent }) if agent.phase == AgentPhase::Interrupted))
    {
        note(
            tx,
            t,
            "Wartet auf erfolgreichen Abschluss der ausgewaehlten Session",
        )?;
        return Ok(None);
    }
    let busy:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM commands WHERE stream_id=$1 AND state IN ('pending','accepted'))",[owner.id.to_string()],|r|r.get(0))?;
    if busy {
        return Ok(None);
    }
    tx.execute_batch("SAVEPOINT routed_continue")?;
    let pins = super::models::ticket(tx, t.id)?;
    let repo_skills = super::skills::for_ticket(tx, t.id, t.project_id)?;
    let local_mcps = super::mcp::for_ticket(tx, t.id, t.project_id)?;
    match Store::enqueue_with_pins(
        tx,
        owner.id,
        &EnqueueCommand {
            request_id: RequestId::new(),
            expected_revision: owner.revision,
            kind: CommandKind::RunAgent,
            prompt: Some(prompt.into()),
        },
        Some(previous.id),
        "",
        pins.as_ref().and_then(|m| m.implementer.as_ref()),
        Some((&repo_skills, &local_mcps)),
        None,
        t.session_prompt_request.is_some(),
        Some(&t.key),
    ) {
        Ok(mut c) => {
            super::validation::defer_publication(tx, &mut c)?;
            c.agent_spec.as_mut().ok_or(StoreError::Internal)?.images = t.images.clone();
            c.agent_spec.as_mut().ok_or(StoreError::Internal)?.files = t.files.clone();
            super::work::save_command(tx, &c, "pending")?;
            let prepare:String=tx.query_row("SELECT id FROM commands WHERE stream_id=$1 AND state='succeeded' AND kind='prepare_workspace' ORDER BY rowid DESC NULLS LAST LIMIT 1",[owner.id.to_string()],|r|r.get(0))?;
            tx.execute("INSERT INTO scheduler_runs(ticket_id,stream_id,prepare_id,prompt,agent_id) VALUES($1,$2,$3,$4,$5)
                ON CONFLICT(ticket_id) DO UPDATE SET stream_id=excluded.stream_id,prepare_id=excluded.prepare_id,
                    prompt=excluded.prompt,agent_id=excluded.agent_id",params![t.id.to_string(),owner.id.to_string(),prepare,prompt,c.id.to_string()])?;
            t.execution_command = Some(c.id);
            t.status = TicketState::ImplementationStarting;
            note(tx, t, "Prompt an ausgewaehlte Session uebergeben")?;
            tx.execute_batch("RELEASE routed_continue")?;
            Ok(Some(owner.runner_id))
        }
        Err(StoreError::Invalid(reason)) if super::token_budgets::budget_reason(reason) => {
            tx.execute_batch("ROLLBACK TO routed_continue; RELEASE routed_continue")?;
            t.status=TicketState::TokenLimit;
            note(tx,t,reason)?;
            Ok(None)
        }
        Err(StoreError::WorkConflict | StoreError::Invalid(_)) => {
            tx.execute_batch("ROLLBACK TO routed_continue; RELEASE routed_continue")?;
            note(tx,t,"Session wartet auf Abschluss/Archiv oder ist nicht mehr kompatibel bzw. geschlossen")?;
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

fn retired_session(tx: &Transaction<'_>, root: CommandId, stream: StreamId) -> Result<bool> {
    Ok(super::sessions::closed(tx, root)? || super::draft_resets::retired(tx, stream)?
        || super::work::published_worktree(tx, stream)?
        || tx.query_row("SELECT EXISTS(SELECT 1 FROM runtime_terminations WHERE stream_id=$1 AND state='stopped')",
            [stream.to_string()], |row| row.get(0))?)
}

fn unusable_session(tx: &Transaction<'_>, ticket: &mut Ticket, root: CommandId) -> Result<()> {
    if ticket.requested_session == Some(root) {
        ticket.status=TicketState::WaitingSession;
        let reason = "Die gewählte Session kann nicht mehr fortgesetzt werden. Der Orchestrator kann eine andere Session wählen.";
        note(tx, ticket, reason)?;
        super::desktop::report_intent_problem(tx, ticket, reason, Some(IntentSolution::ReassignSession))
    } else {
        if let Some(mut evaluation) = super::workflow_storage::load_routing_evaluation(tx,ticket.id,false)? {
            evaluation.decision = Some(Decision::New { reason: "Previous session is no longer reusable".into() });
            save(tx, ticket.id, &evaluation)?;
        }
        note(tx, ticket, "Orchestrator wechselt auf eine neue Session.")
    }
}
