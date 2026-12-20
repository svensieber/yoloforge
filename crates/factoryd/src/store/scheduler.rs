use super::*;

const SYNC_CONFLICT_NOTE: &str = "Ein Gitkonflikt in der Projektsynchronisierung verhindert einen gemeinsamen Ausgangsstand für neue Aufträge.";

fn synchronization_blocker(sync:&factory_protocol::project_sync::State, capacity_full:bool)->(TicketState,String) {
    if sync.head.is_none() && !sync.conflict.is_empty() {
        return (TicketState::SourceGitConflict,format!("{}; betroffene Git-Stände: {}.",
            SYNC_CONFLICT_NOTE.trim_end_matches('.'),sync.conflict.join(", ")));
    }
    if !sync.blocked.is_empty() {
        return (TicketState::SourceUnavailable,format!("Die Projektsynchronisierung meldet: {}",
            sync.blocked.iter().map(|(runner,cause)|format!("{runner}: {cause}")).collect::<Vec<_>>().join("; ")));
    }
    if capacity_full {
        return (TicketState::WaitingCapacity,TicketState::WaitingCapacity.explanation(true).into());
    }
    (TicketState::WaitingSynchronization,
        "Die Runner synchronisieren den Projektstand; die Factory startet den Intent automatisch, sobald eine aktuelle Projektkopie bereitsteht.".into())
}

fn assignment_blocker(sync:Option<&factory_protocol::project_sync::State>, any_runner:bool,
    capacity_full:bool)->(TicketState,String) {
    if let Some(sync)=sync {
        if any_runner || sync.head.is_none() || !sync.conflict.is_empty() {
            return synchronization_blocker(sync,capacity_full);
        }
    }
    (TicketState::WaitingRunner,
        "Wartet auf einen verfügbaren Ausführungsrunner; die Factory startet den Intent automatisch.".into())
}

#[test]
fn stateless_no_intents_waits_for_an_execution_runner_with_or_without_project_sync() {
    assert_eq!(assignment_blocker(None,false,false).0,TicketState::WaitingRunner);
    let sync=factory_protocol::project_sync::State {
        head:Some("a".repeat(40)), ..Default::default()
    };
    assert_eq!(assignment_blocker(Some(&sync),false,false).0,TicketState::WaitingRunner);
    assert_eq!(assignment_blocker(Some(&sync),true,false).0,TicketState::WaitingSynchronization);
}
use std::collections::{BTreeMap, BTreeSet};
mod logic;

// Follow only the proposed dependency closure. UNION (not UNION ALL) also
// terminates for an already-corrupt cycle without loading historical inputs.
const DEPENDENCY_CHECK_SQL: &str = "WITH RECURSIVE reachable(id) AS (
    SELECT unnest($1::text[]) COLLATE \"C\"
    UNION
    SELECT d.dependency_id FROM reachable r JOIN tickets t ON t.id=r.id
        JOIN ticket_dependencies d ON d.ticket_id=t.id
        WHERE t.project_id=$2 AND t.id<>$3
    )
    SELECT EXISTS(SELECT 1 FROM reachable WHERE id=$3) AS cycle,
        EXISTS(SELECT 1 FROM reachable r LEFT JOIN tickets t ON t.id=r.id
            WHERE t.id IS NULL OR t.project_id<>$2) AS foreign_dependency";

// Capacity is a property of the current assignment and outstanding commands,
// not the amount of historical intent data. Count a stream at most once.
// Deletion immediately releases logical capacity; native stop reconciliation
// remains independent and must not reserve a deleted intent's scheduling slot.
// Controller mappings only identify the current Orchestrator. Replaced
// controllers may still have uncertain commands: their role must also fence
// them out, without retiring, replaying or changing those executions.
const CAPACITY_SQL: &str = "WITH eligible AS (
    SELECT s.id,s.runner_id FROM streams s WHERE s.project_id=$1
        AND NOT EXISTS(SELECT 1 FROM directs d WHERE d.stream_id=s.id)
        AND NOT EXISTS(SELECT 1 FROM orchestrators o WHERE o.stream_id=s.id)
        AND NOT EXISTS(SELECT 1 FROM supervisor_policies p WHERE p.stream_id=s.id)
        AND NOT EXISTS(SELECT 1 FROM validation_controllers v WHERE v.stream_id=s.id)
        AND (NOT EXISTS(SELECT 1 FROM stream_tickets linked WHERE linked.stream_id=s.id)
             OR EXISTS(SELECT 1 FROM stream_tickets linked WHERE linked.stream_id=s.id
                 AND NOT EXISTS(SELECT 1 FROM deleted_intents deleted WHERE deleted.ticket_id=linked.ticket_id)))
    ), active AS (
    SELECT s.id,s.runner_id FROM eligible s WHERE
        EXISTS(SELECT 1 FROM commands c LEFT JOIN command_agents a ON a.command_id=c.id
            WHERE c.stream_id=s.id AND c.state IN ('pending','accepted')
                AND COALESCE(a.role,'') NOT IN ($2,'orchestrator'))
        OR (
            NOT EXISTS(SELECT 1 FROM commands c JOIN command_agents a ON a.command_id=c.id
                WHERE c.stream_id=s.id AND c.state IN ('pending','accepted') AND a.role IN ($2,'orchestrator'))
            AND NOT EXISTS(SELECT 1 FROM scheduler_runs r
                JOIN commands c ON c.id=COALESCE(r.agent_id,r.prepare_id)
                WHERE r.stream_id=s.id AND (c.state IN ('failed','cancelled')
                    OR (r.agent_id IS NOT NULL AND c.state='succeeded')))
            AND EXISTS(SELECT 1 FROM stream_tickets st JOIN tickets t ON t.id=st.ticket_id
                WHERE st.stream_id=s.id AND t.project_id=$1 AND factory_intent_lifecycle(t.status) NOT IN ('done','cancelled'))
        )
    ) SELECT runner_id,count(*) AS active,string_agg(id,',') AS streams FROM active GROUP BY runner_id";

/// All callers hold the Immediate transaction's schema-wide writer lock.
/// Pending commands reserve a slot before delivery; a continuation of that
/// same stream reuses the reservation, rather than admitting a second session.
pub(super) fn capacity_available(tx: &Transaction<'_>, project: ProjectId, stream: Option<StreamId>) -> Result<bool> {
    let limit: usize = tx.query_row("SELECT max_sessions FROM active_projects WHERE id=$1",
        [project.to_string()], |r|r.get(0))?;
    let mut active = 0;
    let mut reserved = false;
    for row in tx.prepare(CAPACITY_SQL)?.query_map(params![project.to_string(),MERGER_ROLE], |r|
        Ok((r.get::<_,usize>("active")?,r.get::<_,String>("streams")?)))? {
        let (count, streams) = row?;
        active += count;
        reserved |= stream.is_some_and(|id|streams.split(',').any(|stream|stream==id.to_string()));
    }
    Ok(admit_capacity(active, limit, reserved))
}

fn admit_capacity(active: usize, limit: usize, reserved: bool) -> bool {
    reserved || active < limit
}

fn capacity(tx: &Transaction<'_>, project: ProjectId) -> Result<usize> {
    let mut active=0;
    let mut statement=tx.prepare(CAPACITY_SQL)?;
    for row in statement.query_map(params![project.to_string(),MERGER_ROLE],|row|row.get::<_,usize>("active"))? {
        active+=row?;
    }
    Ok(active)
}

// PR #17: pending and accepted commands reserve machine capacity across every
// project. Orchestrator/Merger commands do not consume build slots.
const RUNNER_LOAD_SQL: &str = "SELECT c.runner_id,count(*) AS active FROM commands c
    LEFT JOIN command_agents a ON a.command_id=c.id
    WHERE c.state IN ('pending','accepted') AND COALESCE(a.role,'') NOT IN ($1,'orchestrator')
    GROUP BY c.runner_id";

fn runner_load(tx: &Transaction<'_>) -> Result<BTreeMap<RunnerId,usize>> {
    let mut statement=tx.prepare(RUNNER_LOAD_SQL)?;
    statement.query_map(params![MERGER_ROLE],|row|Ok((row.get::<_,String>("runner_id")?,row.get::<_,usize>("active")?)))?
        .map(|row|{let (runner,active)=row?; Ok((runner.parse().map_err(|_|StoreError::Internal)?,active))}).collect()
}

const DEPENDENCIES_READY_SQL: &str = "NOT EXISTS(
    SELECT 1 FROM ticket_dependencies d LEFT JOIN tickets dependency ON dependency.id=d.dependency_id
    WHERE d.ticket_id=t.id AND (dependency.id IS NULL OR dependency.project_id<>t.project_id OR factory_intent_lifecycle(dependency.status)<>'done'))";
const WORK_PAGE_SIZE: usize = 32;

#[derive(Clone,Debug)]
struct ReadyIntent {
    id: TicketId,
    ordinary: bool,
    inverse_priority: i32,
    created_ms: u64,
    assigned: bool,
}

fn ready_page_sql() -> String {
    format!("SELECT t.id,NOT (t.id=ANY($2::text[])) AS ordinary,-t.priority AS inverse_priority,t.created_ms,
        EXISTS(SELECT 1 FROM stream_tickets st WHERE st.ticket_id=t.id) AS assigned
        FROM tickets t WHERE t.project_id=$1 AND NOT t.draft AND factory_intent_lifecycle(t.status) IN ('backlog','ready')
            AND {DEPENDENCIES_READY_SQL}
            AND (($8::boolean AND NOT EXISTS(SELECT 1 FROM stream_tickets st WHERE st.ticket_id=t.id))
                OR (t.execution_command IS NULL AND t.requested_session IS NOT NULL AND t.session_prompt_request IS NOT NULL))
            AND ($3::boolean IS NULL OR (NOT (t.id=ANY($2::text[])),-t.priority,t.created_ms,t.id)
                >($3::boolean,$4::smallint,$5::bigint,$6::text))
        ORDER BY ordinary,inverse_priority,t.created_ms,t.id LIMIT $7")
}

fn ready_intent_row(row: &pg::Row) -> pg::Result<ReadyIntent> {
    Ok(ReadyIntent {
        id:row.get::<_,String>("id")?.parse().map_err(|_|pg::Error::Conversion)?,
        ordinary:row.get("ordinary")?,inverse_priority:row.get("inverse_priority")?,
        created_ms:row.get("created_ms")?,assigned:row.get("assigned")?,
    })
}

fn ready_page(tx: &Transaction<'_>, project: ProjectId, priority: &BTreeSet<TicketId>, before: Option<&ReadyIntent>, slots: usize) -> Result<Vec<ReadyIntent>> {
    let mut statement=tx.prepare(&ready_page_sql())?;
    Ok(statement.query_map(params![project.to_string(),priority.iter().map(ToString::to_string).collect::<Vec<_>>(),
        before.map(|c|c.ordinary),before.map(|c|c.inverse_priority),before.map(|c|c.created_ms),
        before.map(|c|c.id.to_string()),slots.clamp(1,WORK_PAGE_SIZE),slots>0],ready_intent_row)?
        .collect::<pg::Result<Vec<_>>>()?)
}

#[cfg(test)]
mod relational_scheduler_query_tests {
    use super::*;

    #[test]
    fn stateless_capacity_admission_reuses_stream_reservations_without_clamping() {
        for limit in 1..=16 {
            for active in 0..=20 {
                assert_eq!(admit_capacity(active,limit,false),active<limit);
                assert!(admit_capacity(active,limit,true),
                    "An existing session retains its slot, including after a limit reduction");
            }
        }
    }

    #[test]
    fn stateless_automatic_and_manual_admission_share_the_serialized_writer_boundary() {
        // Model the same serialized decision + reservation used under Immediate.
        // In either arrival order only one new stream can take the last slot.
        for order in [[false,true],[true,false]] {
            let mut active=2;
            let mut admitted=Vec::new();
            for manual in order {
                if admit_capacity(active,3,false) {
                    active+=1;
                    admitted.push(manual);
                }
            }
            assert_eq!(active,3);
            assert_eq!(admitted,vec![order[0]]);
        }
        let database=include_str!("../database.rs");
        assert!(database.contains("BEGIN; SELECT pg_advisory_xact_lock"));
        let store=include_str!("../store.rs");
        assert!(store.contains("let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;"));
        let work=include_str!("work.rs");
        assert!(!work.contains("ACCEPTED_SESSION_COUNT_SQL"));
        assert!(work.contains("scheduler::capacity_available(tx, owner.project_id, Some(owner.id))?"));
    }

    #[test]
    fn stateless_synchronization_waits_never_hide_concrete_checkout_or_git_errors() {
        let mut sync=factory_protocol::project_sync::State::default();
        let (state,note)=synchronization_blocker(&sync,false);
        assert_eq!(state,TicketState::WaitingSynchronization);
        assert_eq!(state.pill_status(),"technical");
        assert!(note.contains("automatisch"));
        sync.blocked.insert("runner-a".into(),"Permission denied: /work/project".into());
        let (state,note)=synchronization_blocker(&sync,true);
        assert_eq!(state,TicketState::SourceUnavailable);
        assert_eq!(state.pill_status(),"error");
        assert!(note.contains("runner-a: Permission denied: /work/project"));
        sync.conflict=vec!["a".repeat(40),"b".repeat(40)];
        let (state,note)=synchronization_blocker(&sync,true);
        assert_eq!(state,TicketState::SourceGitConflict);
        assert_eq!(state.pill_status(),"error");
        assert!(note.contains(&sync.conflict[0]));
        sync.head=Some("c".repeat(40));
        sync.blocked.clear();
        assert_eq!(synchronization_blocker(&sync,false).0,TicketState::WaitingSynchronization,
            "Historical conflicts do not block a newly confirmed common head");
    }

    #[test]
    fn stateless_busy_implementers_take_precedence_over_pending_synchronization() {
        for head in [None,Some("a".repeat(40))] {
            let sync=factory_protocol::project_sync::State { head, ..Default::default() };
            let (state,note)=synchronization_blocker(&sync,true);
            assert_eq!(state,TicketState::WaitingCapacity);
            assert_eq!(note,TicketState::WaitingCapacity.explanation(true));
            assert_eq!(synchronization_blocker(&sync,false).0,TicketState::WaitingSynchronization);
        }
    }

    #[test]
    fn stateless_scheduler_candidate_query_is_bounded_and_metadata_only() {
        let sql=ready_page_sql();
        for forbidden in ["json", "t.data", "prompt,", "b.content", "SELECT *"] {
            assert!(!sql.contains(forbidden),"Candidates must not read {forbidden}");
        }
        assert!(sql.contains(DEPENDENCIES_READY_SQL));
        assert!(sql.contains("ORDER BY ordinary,inverse_priority,t.created_ms,t.id LIMIT $7"));
        assert!(sql.contains(">($3::boolean,$4::smallint,$5::bigint,$6::text)"));
        assert!(sql.contains("$8::boolean AND NOT EXISTS(SELECT 1 FROM stream_tickets"));
        assert!(sql.contains("t.session_prompt_request IS NOT NULL"));
        assert!(CAPACITY_SQL.contains("string_agg(id,',') AS streams FROM active GROUP BY runner_id"));
        assert!(!CAPACITY_SQL.contains("t.data"));
        for excluded in ["directs","orchestrators","supervisor_policies","validation_controllers"] {
            assert!(CAPACITY_SQL.contains(excluded));
        }
        assert!(CAPACITY_SQL.contains("COALESCE(a.role,'') NOT IN ($2,'orchestrator')"));
        assert!(CAPACITY_SQL.contains("a.role IN ($2,'orchestrator')"));
        assert!(RUNNER_LOAD_SQL.contains("c.state IN ('pending','accepted')"));
        assert!(RUNNER_LOAD_SQL.contains("COALESCE(a.role,'') NOT IN ($1,'orchestrator')"));
        assert!(RUNNER_LOAD_SQL.contains("GROUP BY c.runner_id") && !RUNNER_LOAD_SQL.contains("project_id"));
    }

    #[test]
    fn stateless_deleted_intent_streams_are_excluded_before_counting_commands() {
        let (eligible, active) = CAPACITY_SQL.split_once("), active AS (").unwrap();
        assert!(eligible.contains("NOT EXISTS(SELECT 1 FROM stream_tickets linked WHERE linked.stream_id=s.id)"),
            "Unassigned streams keep their existing capacity semantics");
        assert!(eligible.contains("OR EXISTS(SELECT 1 FROM stream_tickets linked WHERE linked.stream_id=s.id"),
            "A shared stream still counts when at least one linked intent remains");
        assert!(eligible.contains("NOT EXISTS(SELECT 1 FROM deleted_intents deleted WHERE deleted.ticket_id=linked.ticket_id)"),
            "A stream owned only by deleted intents cannot reserve capacity");
        assert!(active.contains("FROM eligible s"), "Every active-state branch must use the filtered streams");
    }

    // Database-backed regression: compile-checked, not run without permission
    // to start test databases. Fixtures are query-local, not persisted JSON.
    #[test]
    #[ignore = "Requires explicit permission to start a test database"]
    fn replaced_orchestrators_do_not_consume_implementer_capacity_but_uncertain_implementers_do() {
        let db=Connection::open_test(std::path::Path::new(":memory:")).unwrap();
        db.execute_batch(&super::super::intent_state::lifecycle_sql()).unwrap();
        let fixtures="WITH streams(id,project_id,runner_id) AS (VALUES
                ('old-a','p','server'),('old-b','p','server'),('discussion','p','local'),
                ('uncertain-worker','p','local'),('mixed','p','local'),('current','p','server'),
                ('foreign','other','server'),('merging','p','local')),
            directs(stream_id) AS (SELECT NULL::text WHERE false),
            orchestrators(stream_id) AS (VALUES ('current')),
            supervisor_policies(stream_id) AS (SELECT NULL::text WHERE false),
            validation_controllers(stream_id) AS (SELECT NULL::text WHERE false),
            commands(id,stream_id,state) AS (VALUES
                ('old-a','old-a','accepted'),('old-b','old-b','accepted'),
                ('discussion','discussion','accepted'),('uncertain-worker','uncertain-worker','accepted'),
                ('mixed-control','mixed','accepted'),('mixed-worker','mixed','pending'),
                ('current','current','accepted'),('foreign','foreign','accepted'),
                ('merger','merging','accepted')),
            command_agents(command_id,role) AS (VALUES
                ('old-a','orchestrator'),('old-b','orchestrator'),('discussion',''),
                ('uncertain-worker',''),('mixed-control','orchestrator'),('mixed-worker',''),
                ('current','orchestrator'),('foreign',''),('merger',$2::text)),
            tickets(id,project_id,status) AS (VALUES ('linked','p','discussion_running')),
            stream_tickets(stream_id,ticket_id) AS (VALUES ('old-b','linked'),('merging','linked')),
            deleted_intents(ticket_id) AS (SELECT NULL::text WHERE false),
            scheduler_runs(stream_id,agent_id,prepare_id) AS
                (SELECT NULL::text,NULL::text,NULL::text WHERE false), eligible AS (";
        let sql=CAPACITY_SQL.replacen("WITH eligible AS (",fixtures,1);
        let counts=db.prepare(&sql).unwrap().query_map(params!["p",MERGER_ROLE],|row| {
            Ok((row.get::<_,String>("runner_id")?,row.get::<_,usize>("active")?))
        }).unwrap().collect::<pg::Result<BTreeMap<_,_>>>().unwrap();
        assert_eq!(counts,BTreeMap::from([("local".into(),3)]));
        // The live incident has only the discussion; old controller commands
        // remain present and accepted, but two implementation slots are free.
        let incident=sql.replace("('uncertain-worker','uncertain-worker','accepted')",
                "('uncertain-worker','uncertain-worker','succeeded')")
            .replace("('mixed-worker','mixed','pending')","('mixed-worker','mixed','succeeded')");
        let count=db.prepare(&incident).unwrap().query_map(params!["p",MERGER_ROLE],|row| {
            row.get::<_,usize>("active")
        }).unwrap().collect::<pg::Result<Vec<_>>>().unwrap().into_iter().sum::<usize>();
        assert_eq!(count,1);
        assert_eq!(3-count,2);
    }

    #[test]
    fn relational_scheduler_capacity_preserves_previous_decision_matrix() {
        let db=Connection::open_test(std::path::Path::new(":memory:")).unwrap();
        db.execute_batch(&super::super::intent_state::lifecycle_sql()).unwrap();
        let fixtures="WITH cases AS (SELECT n FROM generate_series(0,511) n),
            streams AS (SELECT 's'||n AS id,CASE WHEN n&128=0 THEN 'p' ELSE 'foreign' END AS project_id,
                n::text AS runner_id FROM cases),
            directs AS (SELECT 's'||n AS stream_id FROM cases WHERE n&64<>0),
            orchestrators AS (SELECT 's'||n AS stream_id FROM cases WHERE n&32<>0 AND n%3=0),
            supervisor_policies AS (SELECT 's'||n AS stream_id FROM cases WHERE n&32<>0 AND n%3=1),
            validation_controllers AS (SELECT 's'||n AS stream_id FROM cases WHERE n&32<>0 AND n%3=2),
            tickets AS (SELECT 't'||n AS id,CASE WHEN n&128=0 THEN 'p' ELSE 'foreign' END AS project_id,
                CASE WHEN n&16=0 THEN 'in_progress' WHEN n&256=0 THEN 'done' ELSE 'cancelled' END AS status FROM cases),
            deleted_intents(ticket_id) AS (SELECT NULL::text WHERE false),
            stream_tickets AS (SELECT 's'||n AS stream_id,'t'||n AS ticket_id FROM cases WHERE n&8<>0
                UNION ALL SELECT 's'||n,'t'||n FROM cases WHERE n&8<>0),
            commands AS (
                SELECT 'busy'||n AS id,'s'||n AS stream_id,'pending' AS state FROM cases WHERE n&1<>0
                UNION ALL SELECT 'merger'||n,'s'||n,'accepted'
                    FROM cases WHERE n&2<>0
                UNION ALL SELECT 'finished'||n,'s'||n,CASE WHEN n&256=0 THEN 'failed' ELSE 'succeeded' END
                    FROM cases WHERE n&4<>0),
            command_agents AS (SELECT 'merger'||n AS command_id,$2::text AS role FROM cases WHERE n&2<>0),
            scheduler_runs AS (SELECT 's'||n AS stream_id,'finished'||n AS agent_id,NULL::text AS prepare_id
                FROM cases WHERE n&4<>0), eligible AS (";
        let sql=CAPACITY_SQL.replacen("WITH eligible AS (",fixtures,1);
        let mut statement=db.prepare(&sql).unwrap();
        let actual=statement.query_map(params!["p",MERGER_ROLE],|row| {
            Ok((row.get::<_,String>("runner_id")?.parse::<u16>().unwrap(),row.get::<_,usize>("active")?))
        }).unwrap().collect::<pg::Result<BTreeMap<_,_>>>().unwrap();
        for n in 0u16..512 {
            let busy=n&1!=0;
            let merging=n&2!=0;
            let finished=n&4!=0;
            let assigned=n&8!=0 && n&16==0;
            let excluded=n&(32|64|128)!=0;
            let expected=!excluded && (busy || (!finished && !merging && assigned));
            assert_eq!(actual.get(&n).copied().unwrap_or(0),usize::from(expected),"case {n}");
        }
    }

    #[test]
    fn relational_scheduler_pages_preserve_priority_dependencies_and_fixed_session_checks() {
        let db=Connection::open_test(std::path::Path::new(":memory:")).unwrap();
        db.execute_batch(&super::super::intent_state::lifecycle_sql()).unwrap();
        let id=|n:usize|format!("00000000-0000-0000-0000-{n:012}").parse::<TicketId>().unwrap();
        let priority=[id(1),id(13),id(22),id(41)].into_iter().collect::<BTreeSet<_>>();
        let fixtures="WITH tickets AS (
            SELECT '00000000-0000-0000-0000-'||lpad(n::text,12,'0') AS id,'p'::text AS project_id,
                (n%4)::smallint AS priority,n%11=0 AS draft,
                CASE WHEN n%2=0 THEN 'dispatch_waiting' ELSE 'ready' END AS status,(n/3)::bigint AS created_ms,
                NULL::text AS execution_command,
                CASE WHEN n%13=0 THEN 'root' END AS requested_session,
                CASE WHEN n%13=0 THEN 'request' END AS session_prompt_request FROM generate_series(1,80) n
            UNION ALL SELECT 'done','p',0,false,'target_main_confirmed',0,NULL,NULL,NULL
            UNION ALL SELECT 'cancelled','p',0,false,'cancelled',0,NULL,NULL,NULL),
            ticket_dependencies AS (
                SELECT '00000000-0000-0000-0000-'||lpad(n::text,12,'0') AS ticket_id,
                    CASE WHEN n%10=0 THEN 'done' ELSE 'cancelled' END AS dependency_id
                FROM generate_series(1,80) n WHERE n%5=0),
            stream_tickets AS (
                SELECT '00000000-0000-0000-0000-'||lpad(n::text,12,'0') AS ticket_id
                FROM generate_series(1,80) n WHERE n%17=0) ";
        let sql=format!("{fixtures}{}",ready_page_sql());
        let mut statement=db.prepare(&sql).unwrap();
        for slots in [0,1,7,32] {
            let mut cursor:Option<ReadyIntent>=None;
            let mut actual=Vec::new();
            loop {
                let page=statement.query_map(params!["p",priority.iter().map(ToString::to_string).collect::<Vec<_>>(),
                    cursor.as_ref().map(|c|c.ordinary),cursor.as_ref().map(|c|c.inverse_priority),
                    cursor.as_ref().map(|c|c.created_ms),cursor.as_ref().map(|c|c.id.to_string()),
                    slots.clamp(1,WORK_PAGE_SIZE),slots>0],ready_intent_row).unwrap()
                    .collect::<pg::Result<Vec<_>>>().unwrap();
                assert!(page.len()<=slots.clamp(1,WORK_PAGE_SIZE));
                let Some(last)=page.last() else {break;};
                cursor=Some(last.clone());
                actual.extend(page.into_iter().map(|row|row.id));
            }
            let mut expected=(1..=80).filter(|n|n%11!=0 && (n%5!=0 || n%10==0)
                && ((slots>0 && n%17!=0) || n%13==0)).collect::<Vec<_>>();
            expected.sort_by_key(|n|(!priority.contains(&id(*n)),-((*n%4) as i32),n/3,id(*n)));
            assert_eq!(actual,expected.into_iter().map(id).collect::<Vec<_>>(),"slots={slots}");
        }
    }
}
pub(super) fn policy(tx: &Transaction<'_>, id: ProjectId) -> Result<Option<SchedulerPolicy>> {
    super::scheduler_policy::load(tx,id)
}
fn save_policy(tx: &Transaction<'_>, p: &SchedulerPolicy) -> Result<()> {
    super::scheduler_policy::save(tx,p)?;
    event(tx, "scheduler.policy", p.project_id.to_string(), p)
}

fn live_runner_hardware(tx: &Transaction<'_>, since: u64) -> Result<BTreeMap<RunnerId, (logic::Hardware, bool, u64)>> {
    let now = super::super::unix_ms();
    let mut statement = tx.prepare("SELECT l.runner_id,l.logical_cpus,l.memory_bytes,l.checkpoint,l.host_cpu_percent,l.cpu_captured_ms
        FROM live_automatic_runners l WHERE l.seen_ms>=$1
          AND NOT EXISTS(SELECT 1 FROM runner_identities i WHERE i.id=l.runner_id AND i.no_intents)")?;
    statement.query_map([since], |row| {
        Ok((row.get::<_, String>(0)?, logic::Hardware { cpus: row.get(1)?, memory: row.get(2)? }, row.get::<_, bool>(3)?,
            logic::cpu_pressure(row.get(4)?, row.get(5)?, now)))
    })?.map(|row| {
        let (id, hardware, checkpoint, cpu) = row?;
        Ok((id.parse().map_err(|_| StoreError::Internal)?, (hardware, checkpoint, cpu)))
    }).collect()
}

fn strongest_runner(eligible: Vec<RunnerId>, live: &BTreeMap<RunnerId, (logic::Hardware, bool, u64)>,
    counts: &BTreeMap<RunnerId, usize>) -> Option<RunnerId> {
    strongest_runner_with_mcps(eligible, live, counts, &BTreeMap::new())
}
fn strongest_runner_with_mcps(eligible: Vec<RunnerId>, live: &BTreeMap<RunnerId, (logic::Hardware, bool, u64)>,
    counts: &BTreeMap<RunnerId, usize>, missing_mcps: &BTreeMap<RunnerId, usize>) -> Option<RunnerId> {
    logic::strongest_with_mcps(eligible.into_iter().map(|id| {
        (id, live.get(&id).map_or_else(logic::Hardware::default, |v| v.0), counts.get(&id).copied().unwrap_or(0),
            live.get(&id).map_or(0, |v| v.2))
    }).collect(), missing_mcps)
}
fn bind_project_runner(project: &mut Project, runner: RunnerId) {
    let binding = project.runner_bindings.entry(runner).or_insert_with(|| ProjectLocation {
        repository_path: String::new(),
        service_registration: String::new(),
    });
    project.setup = Some(ProjectSetup {
        runner_id: runner,
        repository_source: project.repository.clone(),
        repository_path: binding.repository_path.clone(),
        service_registration: binding.service_registration.clone(),
        harness: project.setup.as_ref().and_then(|setup| setup.harness.clone()),
    });
}

pub(super) fn activate_prompts(tx: &Transaction<'_>, id: ProjectId) -> Result<()> {
    if let Some(mut p) = policy(tx, id)? {
        if !p.enabled {
            p.enabled = true;
            p.revision.0 += 1;
            save_policy(tx, &p)?;
        }
    }
    Ok(())
}
pub(super) fn save_ticket(tx: &Transaction<'_>, t: &mut Ticket) -> Result<()> {
    super::intent_state::refine(tx,t)?;
    t.revision.0 += 1;
    t.updated_unix_ms = super::super::unix_ms();
    super::relational::save_ticket_header(tx,t)?;
    event(tx, "ticket.updated", t.id.to_string(), t)
}
fn latest_command(tx: &Transaction<'_>, stream: StreamId) -> Result<RunnerCommand> {
    super::command_storage::select(tx,"SELECT id FROM commands WHERE stream_id=$1
        ORDER BY rowid DESC NULLS LAST,id DESC LIMIT 1",[stream.to_string()])?.pop().ok_or(StoreError::NotFound)
}

fn checkpoint_runner_ready(tx: &Transaction<'_>, runner: RunnerId, since: u64) -> Result<bool> {
    Ok(tx.query_row("SELECT EXISTS(SELECT 1 FROM live_automatic_runners
        WHERE runner_id=$1 AND seen_ms>=$2 AND checkpoint=1)",
        params![runner.to_string(), since], |row| row.get(0))?)
}

fn failover_target(tx: &Transaction<'_>, source: RunnerId, ticket: &Ticket, since: u64) -> Result<Option<RunnerId>> {
    let live = live_runner_hardware(tx, since)?;
    automatic_target(tx, Some(source), ticket, &live, &runner_load(tx)?, super::mcp::bound_to_runners(tx)?)
}

/// Among the runners eligible for an Intent, a free one that has the MCPs it needs, else the least used one.
fn runner_for_intent(
    tx: &Transaction<'_>, ticket: &Ticket, eligible: Vec<RunnerId>,
    live: &BTreeMap<RunnerId, (logic::Hardware, bool, u64)>, counts: &BTreeMap<RunnerId, usize>, runner_mcps: bool,
) -> Result<Option<RunnerId>> {
    let missing_mcps = super::mcp::missing_on(tx, ticket, &eligible, runner_mcps)?;
    Ok(strongest_runner_with_mcps(eligible, live, counts, &missing_mcps))
}

fn automatic_target(
    tx: &Transaction<'_>, exclude: Option<RunnerId>, ticket: &Ticket,
    live: &BTreeMap<RunnerId, (logic::Hardware, bool, u64)>, counts: &BTreeMap<RunnerId, usize>, runner_mcps: bool,
) -> Result<Option<RunnerId>> {
    let local_only = super::models::ticket_requires_local(tx, ticket)?;
    let mut eligible = Vec::new();
    for (&id, &(_, checkpoint, _)) in live {
        if Some(id) == exclude || !checkpoint { continue; }
        if !local_only || super::models::claude_ticket_ready(tx, ticket, id)? {
            eligible.push(id);
        }
    }
    runner_for_intent(tx, ticket, eligible, live, counts, runner_mcps)
}

fn restart_on_runner(
    tx: &Transaction<'_>, mut owner: Workstream, ticket: &Ticket, checkpoint: Option<&RunnerCommand>,
    pending: Option<RunnerCommand>, target: RunnerId,
) -> Result<bool> {
    if super::models::ticket_requires_local(tx, ticket)? && !super::models::claude_ticket_ready(tx, ticket, target)? {
        return Ok(false);
    }
    let import = match checkpoint {
        Some(checkpoint) => match &checkpoint.result {
        Some(CommandOutput::Checkpoint { checkpoint: artifact })
            if checkpoint.state == CommandState::Succeeded
                && checkpoint.runner_id == owner.runner_id
                && checkpoint.ownership_epoch == owner.ownership_epoch =>
        {
            super::checkpoints::verify_bundle(tx, checkpoint.id, artifact)?;
            Some(CheckpointImport {
                command_id: checkpoint.id, commit: artifact.commit.clone(),
                bundle_sha256: artifact.bundle_sha256.clone(), bundle_bytes: artifact.bundle_bytes,
            })
        }
        _ => return Ok(false),
        },
        None => None,
    };
    if super::controls::load(tx, owner.id)?.is_some_and(|state| state.state != PauseState::Released)
        || super::termination::active(tx, owner.id)?
    {
        return Ok(false);
    }
    if let Some(mut old) = pending {
        // Start authorization and this transfer serialize in the same store.
        // An acknowledgement reserves a job; it does not authorize OpenCode writes.
        let native_stopped = super::checkpoints::native_reboot_stopped(tx, &old)?;
        if !matches!(old.state, CommandState::Pending | CommandState::Accepted)
            || !matches!(old.kind, CommandKind::RunAgent | CommandKind::PrepareWorkspace)
            || (old.state == CommandState::Accepted && !native_stopped)
            || super::termination::binding(tx, old.id)?.is_some()
        {
            return Ok(false);
        }
        old.state = CommandState::Failed;
        super::work::save_command(tx, &old, "failed")?;
        if native_stopped {
            super::questions::close(tx, old.id)?;
            super::compaction::terminate(tx, old.id)?;
            tx.execute("UPDATE scheduler_runs SET prompt=prompt || $1 WHERE ticket_id=$2", params![
                embedded_prompt!("implementer/recover-runner-reboot.md"),
                ticket.id.to_string(),
            ])?;
            event(tx, "scheduler.native_reboot_recovery", old.id.to_string(), &owner.id)?;
        }
    }
    owner.runner_id = target;
    owner.ownership_epoch = owner.ownership_epoch.checked_add(1).ok_or(StoreError::Internal)?;
    owner.branch = format!("factory/{}-epoch-{}", owner.id, owner.ownership_epoch);
    owner.checkpoint = import;
    super::work::save_stream(tx, &mut owner, StreamState::Idle)?;
    let prepare = Store::enqueue_in(tx, owner.id, &EnqueueCommand {
        request_id: RequestId::new(), expected_revision: owner.revision,
        kind: CommandKind::PrepareWorkspace, prompt: None,
    }, None, false)?;
    tx.execute("UPDATE scheduler_runs SET prepare_id=$1, agent_id=NULL WHERE ticket_id=$2",
        params![prepare.id.to_string(), ticket.id.to_string()])?;
    let mut ticket = ticket.clone();
    ticket.execution_command = Some(prepare.id);
    ticket.status=TicketState::ImplementationPreparing;
    ticket.routing_note = if checkpoint.is_some() {
        "Bestätigter Neustart: Projektstand wird aus dem Checkpoint auf dem neuen Runner vorbereitet. Die native Session bleibt beim ursprünglichen Runner."
    } else {
        "Bestätigter Neustart: Der neue Runner verwendet seinen verfügbaren Projektstand. Nur auf dem Original-Runner vorhandene Änderungen und die native Session werden nicht übertragen."
    }.into();
    save_ticket(tx, &mut ticket)?;
    event(tx, "scheduler.runner_failover", owner.id.to_string(), &owner)?;
    Ok(true)
}

fn restart_source_runner(tx: &Transaction<'_>, project: &Project, ticket: &Ticket, previous: RunnerId, since: u64) -> Result<Option<RunnerId>> {
    let local_only = super::models::ticket_requires_local(tx, ticket)?;
    let sync = super::project_sync::state(tx, project.id)?;
    let mut candidates = tx.prepare("SELECT runner_id FROM live_automatic_runners l
        WHERE runner_id<>$1 AND seen_ms>=$2
          AND NOT EXISTS(SELECT 1 FROM runner_identities i WHERE i.id=l.runner_id AND i.no_intents)
        ORDER BY server_runner DESC,runner_id")?;
    let rows = candidates.query_map(params![previous.to_string(),since], |r|r.get::<_,String>(0))?;
    for row in rows {
        let runner = row?.parse().map_err(|_| StoreError::Internal)?;
        if local_only && !super::models::claude_ticket_ready(tx, ticket, runner)? { continue; }
        let usable = if let Some(sync) = &sync {
            if let Some(head) = &sync.head { !super::project_sync::ready(tx, project.id, Some(runner), head)?.is_empty() }
            else { false }
        } else {
            project.runner_bindings.contains_key(&runner) && has_runner_repository_source(tx, project, runner)?
        };
        if usable { return Ok(Some(runner)); }
    }
    Ok(None)
}

pub(super) fn offline_restart_available(db: &Connection, ticket: &factory_protocol::desktop_reads::IntentRow) -> Result<bool> {
    if !logic::offline_restart_eligible(ticket.draft, ticket.execution_command.is_some(), ticket.status) {
        return Ok(false);
    }
    Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM scheduler_runs r JOIN streams s ON s.id=r.stream_id
        JOIN automatic_runner_contacts a ON a.runner_id=s.runner_id
        WHERE r.ticket_id=$1 AND a.seen_ms<$2)",
        params![ticket.id.to_string(), super::super::unix_ms().saturating_sub(30_000)], |r|r.get(0))?)
}

impl Store {
    pub fn restart_offline_intent(&self, id: TicketId, body: factory_protocol::desktop_reads::RestartOffline) -> Result<Ticket> {
        let result = self.mutate(body.request_id, &format!("intent.restart_offline/{id}"), &body, |tx| {
            let ticket = super::relational::load_ticket(tx, id)?;
            let visible: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM active_projects p WHERE p.id=$1)
                AND NOT EXISTS(SELECT 1 FROM deleted_intents d WHERE d.ticket_id=$2)",
                params![ticket.project_id.to_string(), id.to_string()], |r|r.get(0))?;
            if ticket.revision != body.expected_revision || !visible {
                return Err(StoreError::WorkConflict);
            }
            let project = super::relational::load_project(tx, ticket.project_id)?;
            if project.paused {
                return Err(StoreError::Invalid("Projekt zuerst fortsetzen."));
            }
            let stream: String = tx.query_row("SELECT stream_id FROM scheduler_runs WHERE ticket_id=$1",[id.to_string()],|r|r.get(0)).optional()?.ok_or(StoreError::WorkConflict)?;
            let owner = super::work::stream(tx, stream.parse().map_err(|_| StoreError::Internal)?)?;
            let since = super::super::unix_ms().saturating_sub(30_000);
            let offline: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM automatic_runner_contacts WHERE runner_id=$1 AND seen_ms<$2)",
                params![owner.runner_id.to_string(),since], |r|r.get(0))?;
            if !offline || !logic::offline_restart_eligible(ticket.draft, true, ticket.status)
                || owner.ticket_ids.as_slice() != [ticket.id]
                || super::manual_sessions::held(tx,owner.id)? {
                return Err(StoreError::WorkConflict);
            }
            let latest = latest_command(tx,owner.id)?;
            if latest.requires_target_git() || latest.runner_id != owner.runner_id || latest.ownership_epoch != owner.ownership_epoch {
                return Err(StoreError::WorkConflict);
            }
            let checkpoint = super::checkpoints::automatic_baseline(tx,&owner)?;
            let checkpoint_target = if checkpoint.is_some() { failover_target(tx,owner.runner_id,&ticket,since)? } else { None };
            let (target, checkpoint) = match checkpoint_target {
                Some(target) => (target, checkpoint.as_ref()),
                None => (restart_source_runner(tx,&project,&ticket,owner.runner_id,since)?
                    .ok_or(StoreError::Invalid("Kein nutzbarer Projektstand auf einem kompatiblen Ersatz-Runner. Projektquelle dort einrichten oder den Original-Runner wieder verbinden."))?, None),
            };
            let stopped = latest.state == CommandState::Failed
                && super::termination::load(tx, latest.id)?.is_some_and(|t|t.state==TerminationState::Stopped && t.proof.is_some());
            let baseline = checkpoint.is_some_and(|checkpoint| latest.id == checkpoint.id);
            let safe = logic::restart_disposition(logic::RestartFacts {
                kind: latest.kind, state: latest.state, baseline, stopped,
                current_execution: false, reboot_stopped: false, runtime_bound: false,
            }) == logic::RestartDisposition::Safe;
            let pending = if safe { None } else {
                let current_execution = latest.id == ticket.execution_command.ok_or(StoreError::WorkConflict)?;
                let disposition = logic::restart_disposition(logic::RestartFacts {
                    kind: latest.kind, state: latest.state, baseline, stopped, current_execution,
                    reboot_stopped: latest.state == CommandState::Accepted
                        && super::checkpoints::native_reboot_stopped(tx, &latest)?,
                    runtime_bound: super::termination::binding(tx, latest.id)?.is_some(),
                });
                match disposition {
                    logic::RestartDisposition::FencePending => Some(latest),
                    _ => return Err(StoreError::Invalid("Bisherige Ausführung zuerst am Original-Runner sicher beenden.")),
                }
            };
            if !restart_on_runner(tx, owner, &ticket, checkpoint, pending, target)? {
                return Err(StoreError::WorkConflict);
            }
            super::relational::load_ticket(tx,ticket.id)
        });
        if result.is_ok() { self.wake_scheduler(); }
        result
    }
}

fn export_portable_results(tx: &Transaction<'_>, project: ProjectId, since: u64) -> Result<()> {
    let completed_commands = super::command_storage::select(tx, "SELECT c.id FROM scheduler_runs r
        JOIN tickets t ON t.id=r.ticket_id JOIN commands c ON c.id=r.agent_id
        JOIN command_workspaces w ON w.command_id=c.id
        WHERE t.project_id=$1 AND c.state='succeeded'
          AND factory_intent_lifecycle(t.status) NOT IN ('validating','rework_queued','recovery_queued','cancelled')
          AND c.kind='run_agent'
          AND w.setup_source IN ($2,$3)
          AND c.rowid=(SELECT MAX(latest.rowid) FROM commands latest WHERE latest.stream_id=c.stream_id)
        ORDER BY c.rowid NULLS FIRST",
        params![project.to_string(), CHECKPOINT_REPOSITORY, "factory:managed"])?;
    for completed in completed_commands {
        let owner = super::work::stream(tx, completed.stream_id)?;
        if !checkpoint_runner_ready(tx, owner.runner_id, since)?
            || completed.runner_id != owner.runner_id || completed.ownership_epoch != owner.ownership_epoch
        {
            continue;
        }
        if let Some(origin) = super::checkpoints::portable_result_origin(tx, &owner, &completed)? {
            tx.execute_batch("SAVEPOINT export_project_result")?;
            match Store::enqueue_portable_result(tx, &owner, origin) {
                Ok(_) => {}
                Err(StoreError::WorkConflict | StoreError::Invalid(_) | StoreError::RevisionConflict(_)) =>
                    tx.execute_batch("ROLLBACK TO export_project_result")?,
                Err(error) => return Err(error),
            }
            tx.execute_batch("RELEASE export_project_result")?;
        }
    }
    Ok(())
}

fn return_portable_result(tx: &Transaction<'_>, project_id: ProjectId, since: u64) -> Result<()> {
    let project=super::relational::load_project(tx,project_id)?;
    let Some(source) = &project.setup else { return Ok(()); };
    if !checkpoint_runner_ready(tx, source.runner_id, since)? {
        return Ok(());
    }
    let Some(seed) = super::checkpoints::offline_project_seed(tx, &project, source)? else { return Ok(()); };
    if !super::checkpoints::load(tx, seed.command_id)?.is_some_and(|spec| spec.project_result.is_some()) {
        return Ok(());
    }
    let path = if source.repository_path.is_empty() { &source.repository_source } else { &source.repository_path };
    if !super::work::absolute_runner_path(path) {
        return Ok(());
    }
    let now = super::super::unix_ms();
    let obsolete = super::command_storage::select(tx, "SELECT c.id FROM commands c
        JOIN streams s ON s.id=c.stream_id JOIN command_workspaces w ON w.command_id=c.id
        WHERE s.project_id=$1 AND c.runner_id=$2 AND c.state='pending'
          AND w.setup_source=$3 AND w.checkpoint_command<>$4",
        params![project.id.to_string(), source.runner_id.to_string(),
            CHECKPOINT_RETURN, seed.command_id.to_string()])?;
    for mut command in obsolete {
        command.state = CommandState::Failed;
        super::work::save_command(tx, &command, "failed")?;
        let mut stream = super::work::stream(tx, command.stream_id)?;
        super::work::save_stream(tx, &mut stream, StreamState::Blocked)?;
    }
    let already_scheduled: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM commands c JOIN streams s ON s.id=c.stream_id
           JOIN command_workspaces w ON w.command_id=c.id
           WHERE s.project_id=$1 AND c.runner_id=$2
             AND w.setup_source=$3
             AND (c.state IN ('pending','accepted') OR
                  (w.checkpoint_command=$4
                   AND (c.state='succeeded' OR EXISTS(SELECT 1 FROM events e
                      WHERE e.aggregate_id=c.id AND e.kind='command.updated' AND e.created_unix_ms>$5)))))",
        params![project.id.to_string(), source.runner_id.to_string(), CHECKPOINT_RETURN,
            seed.command_id.to_string(), now.saturating_sub(300_000)], |row| row.get(0),
    )?;
    if already_scheduled {
        return Ok(());
    }
    let mut stream = Store::create_stream_in(tx, &CreateStream {
        request_id: RequestId::new(), project_id, runner_id: source.runner_id,
        goal: "Projektstand lokal übernehmen".into(), ticket_ids: vec![],
    })?;
    super::checkpoints::seed_stream(tx, &mut stream, Some(&seed))?;
    let command = Store::enqueue_portable_return(tx, &stream, path)?;
    event(tx, "scheduler.project_return", project.id.to_string(), &command)
}
pub(super) fn set_limit(tx: &Transaction<'_>, id: ProjectId, limit: u8) -> Result<()> {
    if let Some(mut p) = policy(tx, id)? {
        p.max_parallel = limit;
        p.revision.0 += 1;
        save_policy(tx, &p)?;
    }
    Ok(())
}

pub(super) fn is_local_repository(repository: &str) -> bool {
    repository.starts_with('/')
        || repository.starts_with("\\\\")
        || matches!(repository.as_bytes(), [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic())
}

pub(super) fn has_runner_repository_source(
    tx: &Transaction<'_>, project: &Project, runner: RunnerId,
) -> Result<bool> {
    if !is_local_repository(&project.repository)
        || project.runner_bindings.get(&runner).is_some_and(|binding| !binding.repository_path.is_empty())
    {
        return Ok(true);
    }
    let registration: Option<(bool, bool)> = tx.query_row(
        "SELECT local_source,server_runner FROM live_automatic_runners WHERE runner_id=$1",
        [runner.to_string()], |r| Ok((r.get(0)?, r.get(1)?)),
    ).optional()?;
    Ok(logic::repository_source_available(
        &project.repository, false, registration,
        project.setup.as_ref().is_none_or(|setup| setup.runner_id == runner),
    ))
}

fn refresh_automatic_runner(tx: &Transaction<'_>, policy: &mut SchedulerPolicy,
    live: &BTreeMap<RunnerId, (logic::Hardware, bool, u64)>) -> Result<()> {
    let mut project=super::relational::load_project(tx,policy.project_id)?;
    let mut candidates = Vec::new();
    for &id in live.keys() {
        if !has_runner_repository_source(tx, &project, id)? { continue; }
        // Keep the project's source anchor while usable. Implementation
        // placement is independent and determined per Intent below.
        if policy.runner_ids.contains(&id) {
            return Ok(());
        }
        candidates.push(id);
    }
    let Some(id) = strongest_runner(candidates, live, &BTreeMap::new()) else {
        // Keep the stored source anchor, but never schedule this tick's
        // controllers onto an offline Runner merely because no replacement exists.
        policy.runner_ids.clear();
        return Ok(());
    };
    bind_project_runner(&mut project, id);
    project.revision.0 += 1;
    super::relational::save_project(tx,&project)?;
    event(tx, "project.automatic_setup", project.id.to_string(), &project)?;
    policy.runner_ids = vec![id];
    policy.revision.0 += 1;
    save_policy(tx, policy)
}

fn portable_source(tx: &Transaction<'_>, project: ProjectId, since: u64) -> Result<Option<(Project, ProjectSetup, bool)>> {
    let project=super::relational::load_project(tx,project)?;
    let Some(source) = project.setup.clone().filter(|source| {
        source.repository_source == project.repository && super::work::absolute_runner_path(&project.repository)
    }) else { return Ok(None); };
    let offline: bool = tx.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM live_automatic_runners WHERE runner_id=$1 AND seen_ms>=$2)
           AND (EXISTS(SELECT 1 FROM automatic_runner_contacts WHERE runner_id=$1)
                OR EXISTS(SELECT 1 FROM commands c JOIN streams s ON s.id=c.stream_id
                          JOIN checkpoints cp ON cp.command_id=c.id
                          WHERE s.project_id=$3 AND c.runner_id=$1
                          AND cp.committed_only))",
        params![source.runner_id.to_string(), since, project.id.to_string()], |row| row.get(0),
    )?;
    if offline || super::checkpoints::has_unreturned_portable_result(tx, &project, &source)? {
        Ok(Some((project, source, offline)))
    } else {
        Ok(None)
    }
}

#[cfg(test)]
mod automatic_runner_tests {
    use super::*;

    #[test]
    fn server_runner_does_not_inherit_a_desktop_path_from_an_empty_binding() {
        let store = Store::open_test(std::path::Path::new(":memory:")).unwrap();
        let runner = RunnerId::new();
        let mut project = store.create_project(CreateProject {
            request_id: RequestId::new(), name: "Remote source".into(), key: None, logo: None,
            repository: "/opt/repos/worldofai".into(), base_branch: "main".into(),
            runner_mapping: Some(ProjectRunnerMapping::Runner(runner)),
        }).unwrap();
        bind_project_runner(&mut project, runner);
        store.observe_automatic_runner_location(runner, true, true, true, true).unwrap();
        let mut db = store.0.get().unwrap();
        let tx = db.transaction().unwrap();
        assert!(!has_runner_repository_source(&tx, &project, runner).unwrap());
        project.runner_bindings.get_mut(&runner).unwrap().repository_path = "/data/repos/worldofai".into();
        assert!(has_runner_repository_source(&tx, &project, runner).unwrap());
    }

    #[test]
    fn assigned_work_moves_only_after_explicit_restart_and_safe_start_fencing() {
        for (accepted, started, contained, rebooted, server_first) in [
            (false, false, false, false, false), (true, false, false, false, false),
            (true, true, false, false, false), (true, true, true, false, false),
            (true, true, false, true, false), (false, false, false, false, true),
        ] {
            let store = Store::open_test(std::path::Path::new(":memory:")).unwrap();
            let source = RunnerId::new();
            let target = RunnerId::new();
            let project = store.create_project(CreateProject {
                request_id: RequestId::new(), name: "Failover".into(), key: None, logo: None,
                repository: "/desktop/private/checkout".into(), base_branch: "main".into(),
                runner_mapping: Some(ProjectRunnerMapping::Automatic),
            }).unwrap();
            store.update_profile(project.id, UpdateProfile {
                request_id: RequestId::new(), expected_revision: project.revision,
                profile: ExecutionProfile { provider_id: "test".into(), model_id: "test".into(), ..Default::default() },
            }).unwrap();
            let ticket = store.save_task(SaveTask {
                request_id: RequestId::new(), id: None, expected_revision: Revision(0),
                project_id: project.id, requested_session: None, prompt: "Continue work".into(), images: vec![],
            }).unwrap();
            store.0.get().unwrap().execute("UPDATE tickets SET intent_title='Continue work' WHERE id=$1",
                [ticket.id.to_string()]).unwrap();
            store.observe_automatic_runner(source, true, true, true).unwrap();
            store.observe_automatic_runner_location(target, true, false, true, server_first).unwrap();
            if server_first {
                store.autostart_runner_at(target, true).unwrap();
                assert!(store.scheduler_policy(project.id).unwrap().is_none(),
                    "The server runner cannot claim the desktop checkout path");
            }
            store.autostart_runner(source).unwrap();
            store.scheduler_tick().unwrap();
            let [prepare]: [RunnerCommand; 1] = store.pending(source).unwrap().try_into().unwrap();
            assert_eq!(prepare.kind, CommandKind::PrepareWorkspace);
            assert!(prepare.workspace_spec.as_ref().unwrap().setup.is_some());
            assert_eq!(store.snapshot().unwrap().projects[0].runner_mapping, Some(ProjectRunnerMapping::Automatic));
            {
                let mut db = store.0.get().unwrap();
                let tx = db.transaction().unwrap();
                assert!(checkpoint_runner_ready(&tx, source, 0).unwrap());
            }
            let ack = |c: &RunnerCommand| AckCommand { request_id: RequestId::new(), ownership_epoch: c.ownership_epoch };
            let complete = |c: &RunnerCommand, result| {
                store.complete(c.runner_id, c.id, CommandResult {
                    request_id: RequestId::new(), ownership_epoch: c.ownership_epoch, result,
                }).unwrap();
            };
            store.acknowledge(source, prepare.id, ack(&prepare)).unwrap();
            complete(&prepare, CommandOutput::Workspace { workspace: Workspace {
                path: "/source/worktree".into(), branch: prepare.workspace_spec.as_ref().unwrap().branch.clone(),
                base_commit: "a".repeat(40),
            }});
            store.scheduler_tick().unwrap();
            assert!(store.task_payload(ticket.id).unwrap().execution_command.is_some(),
                "The intent owns its workspace directly, without routing");
            let [checkpoint]: [RunnerCommand; 1] = store.pending(source).unwrap().try_into().unwrap();
            assert_eq!(checkpoint.kind, CommandKind::Checkpoint);
            assert!(store.checkpoint(checkpoint.id).unwrap().unwrap().committed_only);
            assert!(store.require_checkpoint_support(source, checkpoint.id, 1, true, false).is_err());
            store.acknowledge(source, checkpoint.id, ack(&checkpoint)).unwrap();
            let bundle = b"fixture bundle".to_vec();
            let receipt = store.upload_checkpoint_bundle(source, checkpoint.id, 1, bundle.clone()).unwrap();
            complete(&checkpoint, CommandOutput::Checkpoint { checkpoint: GitCheckpoint {
                commit: "b".repeat(40), parent: "a".repeat(40), tree: "c".repeat(40),
                bundle_path: "/source/file.bundle".into(), manifest_path: "/source/manifest.json".into(),
                bundle_sha256: receipt.sha256, bundle_bytes: receipt.bytes,
            }});
            store.scheduler_tick().unwrap();
            assert!(store.pending(target).unwrap().is_empty(),
                "Even a preferred server runner cannot silently take over assigned work");
            let [agent]: [RunnerCommand; 1] = store.pending(source).unwrap().try_into().unwrap();
            assert_eq!(agent.kind, CommandKind::RunAgent);
            if accepted {
                store.acknowledge(source, agent.id, ack(&agent)).unwrap();
            }
            let start = || ObserveAgent {
                ownership_epoch: 1, progress: AgentProgress {
                    session_id: agent.session_id(), message_id: agent_message_id(agent.id),
                    phase: AgentPhase::Starting, summary: AGENT_START_GRANT.into(),
                },
            };
            let boot = |machine: &str, boot: &str| NativeRunnerBoot { machine: machine.repeat(64), boot: boot.repeat(64) };
            if rebooted {
                store.observe_native_runner_boot(source, Some(boot("a", "1"))).unwrap();
            }
            if started {
                store.observe_agent(source, agent.id, start()).unwrap();
            }
            let binding = RuntimeBinding {
                command_id: agent.id, stream_id: agent.stream_id, runner_id: source,
                ownership_epoch: 1, daemon_id: "test-engine".into(),
                runtime: RuntimeRef {
                    container_id: "a".repeat(64), started_at: "2026-11-21T00:00:00Z".into(),
                },
                endpoint: "http://127.0.0.1:4096".into(), workspace: "/source/implementation".into(),
            };
            if contained {
                store.report_runtime_binding(source, agent.id, binding.clone()).unwrap();
            }
            store.observe_automatic_runner(source, false, false, true).unwrap();
            store.scheduler_tick().unwrap_or_else(|error| panic!(
                "scheduler after source disconnect: accepted={accepted} started={started} contained={contained} rebooted={rebooted}: {error:?}"
            ));
            assert!(store.pending(target).unwrap().is_empty(),
                "Losing contact must not silently move an assigned intent");
            assert!(store.termination(agent.id).unwrap().is_none());
            store.0.get().unwrap().execute(
                "UPDATE automatic_runner_contacts SET seen_ms=0 WHERE runner_id=$1",
                [source.to_string()],
            ).unwrap();
            store.scheduler_tick().unwrap();
            let context = store.intent_context(ticket.id, None).unwrap();
            assert!(context.runner_offline);
            assert!(matches!(store.restart_offline_intent(ticket.id, factory_protocol::desktop_reads::RestartOffline {
                request_id: RequestId::new(), expected_revision: Revision(context.intent.revision.0 - 1),
            }), Err(StoreError::WorkConflict)));
            let restart=|| factory_protocol::desktop_reads::RestartOffline {request_id:RequestId::new(),expected_revision:store.task_payload(ticket.id).unwrap().revision};
            if accepted {
                assert!(store.restart_offline_intent(ticket.id,restart()).is_err(),
                    "Accepted ownership fences restarts until the old execution is safely stopped");
                if !rebooted {continue;}
                store.observe_native_runner_boot(source, Some(boot("b", "2"))).unwrap();
                assert!(store.restart_offline_intent(ticket.id,restart()).is_err());
                store.observe_native_runner_boot(source, Some(boot("a", "1"))).unwrap();
                assert!(store.restart_offline_intent(ticket.id,restart()).is_err());
                store.observe_native_runner_boot(source, Some(boot("a", "2"))).unwrap();
            }
            store.restart_offline_intent(ticket.id,restart()).unwrap();
            let pending = store.pending(target).unwrap();
            let [replacement]: [RunnerCommand; 1] = pending.try_into().unwrap();
            assert_eq!(replacement.ownership_epoch, 2);
            assert_eq!(replacement.stream_id, agent.stream_id);
            let spec = replacement.workspace_spec.as_ref().unwrap();
            assert_eq!(spec.setup.as_ref().unwrap().repository_source, CHECKPOINT_REPOSITORY);
            assert_eq!(spec.checkpoint.as_ref().unwrap().command_id, checkpoint.id);
            assert!(store.acknowledge(source, agent.id, ack(&agent)).is_err());
            assert!(store.observe_agent(source, agent.id, start()).is_err());
            store.acknowledge(target, replacement.id, ack(&replacement)).unwrap();
            assert_eq!(store.download_checkpoint_bundle(target, replacement.id, 2).unwrap(), bundle);
            complete(&replacement, CommandOutput::Workspace { workspace: Workspace {
                path: "/target/worktree".into(), branch: spec.branch.clone(), base_commit: "b".repeat(40),
            }});
            assert_eq!(store.snapshot().unwrap().tickets.iter()
                .find(|t| t.id == ticket.id).unwrap().execution_command, Some(replacement.id));
            store.scheduler_tick().unwrap();
            let [remote_checkpoint]: [RunnerCommand; 1] = store.pending(target).unwrap().try_into().unwrap();
            assert_eq!(remote_checkpoint.kind, CommandKind::Checkpoint);
            store.acknowledge(target, remote_checkpoint.id, ack(&remote_checkpoint)).unwrap();
            // An unavailable backup must not prevent otherwise valid local execution.
            complete(&remote_checkpoint, CommandOutput::CheckpointError {
                checkpoint_error: "Test bundle unavailable".into(),
            });
            store.scheduler_tick().unwrap();
            let [remote_agent]: [RunnerCommand; 1] = store.pending(target).unwrap().try_into().unwrap();
            assert_eq!(remote_agent.kind, CommandKind::RunAgent);
            assert_eq!(remote_agent.ownership_epoch, 2);
            if !accepted {
                let queue = || store.save_task(SaveTask {
                    request_id: RequestId::new(), id: None, expected_revision: Revision(0),
                    project_id: project.id, requested_session: None,
                    prompt: "A new intent while the laptop is offline".into(), images: vec![],
                }).unwrap();
                let offline_ticket = queue();
                store.scheduler_tick().unwrap();
                let [controller]: [RunnerCommand; 1] = store.pending(target).unwrap().into_iter()
                    .filter(|c| c.kind == CommandKind::PrepareWorkspace)
                    .collect::<Vec<_>>().try_into().unwrap();
                let controller_spec = controller.workspace_spec.as_ref().unwrap();
                assert_eq!(controller_spec.checkpoint.as_ref().unwrap().command_id, checkpoint.id);
                assert_eq!(controller_spec.setup.as_ref().unwrap().repository_source, CHECKPOINT_REPOSITORY);
                store.acknowledge(target, controller.id, ack(&controller)).unwrap();
                complete(&controller, CommandOutput::Workspace { workspace: Workspace {
                    path: "/target/orchestrator".into(), branch: controller_spec.branch.clone(), base_commit: "b".repeat(40),
                }});
                store.scheduler_tick().unwrap();
                assert_eq!(store.0.get().unwrap().query_row(
                    "SELECT stream_id FROM orchestrators WHERE project_id=$1",
                    [project.id.to_string()],|r|r.get::<_,String>(0)).unwrap(),controller.stream_id.to_string(),
                    "Background naming must retain the live imported controller, not recreate it on the offline source");
                // Title-only controllers read the imported source directly;
                // they do not create an Implementer's baseline checkpoint.
                let title = store.pending(target).unwrap().into_iter().find(|c|
                    c.stream_id == controller.stream_id && c.agent_spec.as_ref()
                        .is_some_and(|spec| spec.role == "orchestrator")).unwrap();
                store.acknowledge(target, title.id, ack(&title)).unwrap();
                complete(&title, CommandOutput::Agent { agent: AgentProgress {
                    session_id: title.session_id(), message_id: agent_message_id(title.id),
                    phase: AgentPhase::Succeeded, summary: r#"{"intent_title":"Offline work"}"#.into(),
                }});
                store.scheduler_tick().unwrap();
                let snapshot = store.snapshot().unwrap();
                let work = snapshot.tickets.iter().find(|t| t.id == offline_ticket.id).unwrap().execution_command.unwrap();
                let work = snapshot.commands.iter().find(|c| c.id == work).unwrap();
                assert_eq!(work.runner_id, target);
                assert_eq!(work.workspace_spec.as_ref().unwrap().checkpoint.as_ref().unwrap().command_id, checkpoint.id);

                store.acknowledge(target, remote_agent.id, ack(&remote_agent)).unwrap();
                complete(&remote_agent, CommandOutput::Agent { agent: AgentProgress {
                    session_id: remote_agent.session_id(), message_id: agent_message_id(remote_agent.id),
                    phase: AgentPhase::Succeeded, summary: "Made newer changes".into(),
                }});
                let too_old = queue();
                store.scheduler_tick().unwrap();
                let snapshot = store.snapshot().unwrap();
                let blocked = snapshot.tickets.iter().find(|t| t.id == too_old.id).unwrap();
                assert!(blocked.execution_command.is_none());
                assert_eq!(blocked.status,TicketState::WaitingSource);
                assert!(blocked.routing_note.contains("Checkpoint"),"{}",blocked.routing_note);
                for prep in store.pending(target).unwrap().iter().filter(|c|c.kind==CommandKind::PrepareWorkspace) {
                    store.acknowledge(target,prep.id,ack(prep)).unwrap();
                    complete(prep,CommandOutput::Workspace {workspace:Workspace {
                        path:"/target/reviewer".into(),branch:prep.workspace_spec.as_ref().unwrap().branch.clone(),
                        base_commit:"b".repeat(40),
                    }});
                }
                store.scheduler_tick().unwrap();
                let reviewer = store.pending(target).unwrap().into_iter()
                    .find(|c| c.agent_spec.as_ref().is_some_and(|a| a.role == "reviewer")).unwrap();
                assert!(!store.pending(target).unwrap().iter().any(|c|
                    c.stream_id == remote_agent.stream_id && c.kind == CommandKind::Checkpoint));
                store.acknowledge(target, reviewer.id, ack(&reviewer)).unwrap();
                complete(&reviewer, CommandOutput::Agent { agent: AgentProgress {
                    session_id: reviewer.session_id(), message_id: agent_message_id(reviewer.id),
                    phase: AgentPhase::Succeeded, summary: r#"{"action":"approve"}"#.into(),
                }});
                store.scheduler_tick().unwrap();
                let export = store.pending(target).unwrap().into_iter()
                    .find(|c| c.stream_id == remote_agent.stream_id && c.kind == CommandKind::Checkpoint)
                    .expect("a successful imported result is exported without stopping the native runner");
                let export_spec = store.checkpoint(export.id).unwrap().unwrap();
                assert!(export_spec.committed_only);
                assert_eq!(export_spec.project_result.unwrap().runner_id, source);
                store.acknowledge(target, export.id, ack(&export)).unwrap();
                let receipt = store.upload_checkpoint_bundle(target, export.id, 2, b"result fixture".to_vec()).unwrap();
                complete(&export, CommandOutput::Checkpoint { checkpoint: GitCheckpoint {
                    commit: "d".repeat(40), parent: "b".repeat(40), tree: "e".repeat(40),
                    bundle_path: "/target/result.bundle".into(), manifest_path: "/target/result.json".into(),
                    bundle_sha256: receipt.sha256, bundle_bytes: receipt.bytes,
                }});
                // The newer intent was waiting for a current checkpoint while
                // its independent title turn shared the review controller.
                // A verified export supplies the source, not the title reply.
                let title=store.pending(target).unwrap().into_iter().find(|c|
                    c.agent_spec.as_ref().is_some_and(|spec|spec.role=="orchestrator"
                        && spec.prompt.contains("title-only request")))
                    .expect("the newer intent still needs its title response");
                store.acknowledge(target,title.id,ack(&title)).unwrap();
                complete(&title,CommandOutput::Agent {agent:AgentProgress {
                    session_id:title.session_id(),message_id:agent_message_id(title.id),
                    phase:AgentPhase::Succeeded,summary:r#"{"intent_title":"Use the exported result"}"#.into(),
                }});
                store.scheduler_tick().unwrap();
                let fresh=store.task_payload(too_old.id).unwrap().execution_command
                    .expect("the named intent starts once the new checkpoint is verified");
                assert!(store.pending(target).unwrap().iter().any(|c|
                    c.id == fresh && c.kind == CommandKind::PrepareWorkspace && c.workspace_spec.as_ref()
                        .and_then(|spec| spec.checkpoint.as_ref())
                        .is_some_and(|seed| seed.command_id == export.id)));
                assert!(store.pending(source).unwrap().is_empty());
                store.observe_automatic_runner(source, true, true, true).unwrap();
                store.scheduler_tick().unwrap();
                let returned = store.pending(source).unwrap().into_iter().find(|command|
                    command.workspace_spec.as_ref().and_then(|spec| spec.setup.as_ref())
                        .is_some_and(|setup| setup.repository_source == CHECKPOINT_RETURN)).unwrap();
                let spec = returned.workspace_spec.as_ref().unwrap();
                assert_eq!(spec.setup.as_ref().unwrap().repository_path, "/desktop/private/checkout");
                assert_eq!(spec.checkpoint.as_ref().unwrap().command_id, export.id);
                store.acknowledge(source, returned.id, ack(&returned)).unwrap();
                assert_eq!(store.download_checkpoint_bundle(source, returned.id, 1).unwrap(), b"result fixture");
                complete(&returned, CommandOutput::Workspace { workspace: Workspace {
                    path: "/desktop/private/checkout".into(), branch: "main".into(), base_commit: "d".repeat(40),
                }});
                store.scheduler_tick().unwrap();
                assert!(!store.pending(source).unwrap().iter().any(|command|
                    command.workspace_spec.as_ref().and_then(|spec| spec.setup.as_ref())
                        .is_some_and(|setup| setup.repository_source == CHECKPOINT_RETURN)));
                let mut db = store.0.get().unwrap();
                let tx = db.transaction().unwrap();
                let outdated = super::super::work::stream(&tx, work.stream_id).unwrap();
                assert!(!super::super::checkpoints::offline_seed_is_current(&tx, &outdated).unwrap());
                assert!(portable_source(&tx, project.id, 0).unwrap().is_none(),
                    "After a successful return, the reachable checkout is authoritative again");
            }
        }
    }

    #[test]
    fn managed_results_never_bypass_factory_integration_via_legacy_checkpoint_returns() {
        let store = Store::open_test(std::path::Path::new(":memory:")).unwrap();
        let source = RunnerId::new();
        let first = RunnerId::new();
        let second = RunnerId::new();
        let setup = store.setup_project(SetupProject {
            key: None,
            request_id: RequestId::new(),
            project_id: None,
            expected_revision: Revision(0),
            name: "Managed mirrors".into(),
            repository: String::new(),
            base_branch: "main".into(),
            profile: ExecutionProfile::default(),
            setup: ProjectSetup {
                repository_source: String::new(),
                runner_id: source,
                repository_path: String::new(),
                service_registration: String::new(),
                harness: None,
            },
        }).unwrap();
        let ack = |command: &RunnerCommand| AckCommand {
            request_id: RequestId::new(),
            ownership_epoch: command.ownership_epoch,
        };
        store.acknowledge(source, setup.command.id, ack(&setup.command)).unwrap();
        store.complete(source, setup.command.id, CommandResult {
            request_id: RequestId::new(),
            ownership_epoch: setup.command.ownership_epoch,
            result: CommandOutput::Workspace { workspace: Workspace {
                path: "/source/worktree".into(),
                branch: setup.command.workspace_spec.as_ref().unwrap().branch.clone(),
                base_commit: "a".repeat(40),
            }},
        }).unwrap();
        let project = store.update_project(setup.project.id, UpdateProject {
            logo: None,
            runner_mapping: Some(ProjectRunnerMapping::Automatic),
            key: None,
            request_id: RequestId::new(),
            expected_revision: setup.project.revision,
            name: None,
            repository: None,
            base_branch: None,
        }).unwrap();
        store.set_scheduler(project.id, SetScheduler {
            request_id: RequestId::new(),
            expected_revision: Revision(0),
            enabled: true,
            runner_ids: vec![source],
            max_parallel: 1,
        }).unwrap();
        let project = store.snapshot().unwrap().projects.into_iter()
            .find(|candidate| candidate.id == project.id).unwrap();
        let project = store.set_project_mirror(project.id, SetProjectMirror {
            request_id: RequestId::new(),
            expected_revision: project.revision,
            runner_id: first,
            path: "/first/mirror".into(),
        }).unwrap();
        store.set_project_mirror(project.id, SetProjectMirror {
            request_id: RequestId::new(),
            expected_revision: project.revision,
            runner_id: second,
            path: "/second/mirror".into(),
        }).unwrap();

        let result = |parent: char, commit: char, bytes: &[u8]| {
            let checkpoint = {
                let mut db = store.0.get().unwrap();
                let tx = db.transaction().unwrap();
                let owner = super::super::work::stream(&tx, setup.stream.id).unwrap();
                let checkpoint = Store::enqueue_portable_result(&tx, &owner, ProjectCheckpointOrigin {
                    runner_id: source,
                    repository: "factory:managed".into(),
                    repository_path: String::new(),
                    base_branch: "main".into(),
                }).unwrap();
                tx.commit().unwrap();
                checkpoint
            };
            store.acknowledge(source, checkpoint.id, ack(&checkpoint)).unwrap();
            let receipt = store.upload_checkpoint_bundle(
                source, checkpoint.id, checkpoint.ownership_epoch, bytes.to_vec(),
            ).unwrap();
            store.complete(source, checkpoint.id, CommandResult {
                request_id: RequestId::new(),
                ownership_epoch: checkpoint.ownership_epoch,
                result: CommandOutput::Checkpoint { checkpoint: GitCheckpoint {
                    commit: commit.to_string().repeat(40),
                    parent: parent.to_string().repeat(40),
                    tree: "e".repeat(40),
                    bundle_path: "/source/result.bundle".into(),
                    manifest_path: "/source/result.json".into(),
                    bundle_sha256: receipt.sha256,
                    bundle_bytes: receipt.bytes,
                }},
            }).unwrap();
            checkpoint
        };

        let older = result('a', 'b', b"older result");
        store.observe_automatic_runner(first, true, true, true).unwrap();
        store.scheduler_tick().unwrap();
        assert!(store.pending(first).unwrap().is_empty());
        assert!(store.pending(second).unwrap().is_empty());

        let latest = result('b', 'c', b"latest result");
        store.scheduler_tick().unwrap();
        store.observe_automatic_runner(second, true, true, true).unwrap();
        store.scheduler_tick().unwrap();
        // Managed projects use Factory integration and registered destination
        // receipts. A legacy mirror must never confirm main by a cache return.
        assert!(store.pending(first).unwrap().is_empty());
        assert!(store.pending(second).unwrap().is_empty());
        let snapshot=store.snapshot().unwrap();
        assert!(snapshot.commands.iter().any(|command|command.id==older.id));
        assert!(snapshot.commands.iter().any(|command|command.id==latest.id));
    }

    #[test]
    fn requested_runner_survives_draft_and_waits_instead_of_using_project_default() {
        let store = Store::open_test(std::path::Path::new(":memory:")).unwrap();
        let project = store.create_project(CreateProject {
            request_id: RequestId::new(), key: None, logo: None, name: "Runner selection".into(),
            repository: "https://example.invalid/repository.git".into(),
            base_branch: "main".into(), runner_mapping: None,
        }).unwrap();
        let default = RunnerId::new();
        let chosen = RunnerId::new();
        store.identify_runner(chosen, "Chosen", None).unwrap();
        store.autostart_runner(default).unwrap();
        {
            let mut db=store.0.get().unwrap();
            let tx=db.transaction().unwrap();
            let mut project=super::super::relational::load_project(&tx,project.id).unwrap();
            bind_project_runner(&mut project,chosen);
            super::super::relational::save_project(&tx,&project).unwrap();
            tx.commit().unwrap();
        }
        let mut submit = SubmitTask {
            runner_selection: Some(IntentRunnerSelection { runner_id: Some(chosen) }),
            include_project_knowledge: Some(false), grill_me: None, edit_token: None, draft: true, files: vec![],
            task: SaveTask { request_id: RequestId::new(), id: None, expected_revision: Revision(0),
                project_id: project.id, requested_session: None, prompt: "Pinned intent".into(), images: vec![] },
        };
        let draft = store.submit_task(submit.clone()).unwrap();
        assert_eq!(store.submit_task(submit.clone()).unwrap().requested_runner, Some(chosen));
        submit.draft = false;
        submit.runner_selection = None; // Older clients must not erase a saved choice.
        submit.task.request_id = RequestId::new();
        submit.task.id = Some(draft.id);
        submit.task.expected_revision = draft.revision;
        let queued = store.submit_task(submit).unwrap();
        assert_eq!(queued.requested_runner, Some(chosen));
        store.set_scheduler(project.id,SetScheduler {
            request_id:RequestId::new(),expected_revision:Revision(0),enabled:true,
            runner_ids:vec![default],max_parallel:3,
        }).unwrap();
        store.scheduler_tick().unwrap();
        let waiting = store.snapshot().unwrap().tickets.into_iter().find(|t| t.id == queued.id).unwrap();
        assert_eq!(waiting.status, TicketState::WaitingRunner);
        assert!(waiting.execution_command.is_none());
        let preparations = store.pending(default).unwrap();
        let snapshot = store.snapshot().unwrap();
        assert!(preparations.iter().all(|c| snapshot.streams.iter()
            .any(|s| s.id == c.stream_id && s.ticket_ids.is_empty())));

        // The title protocol is independent of runner selection; feed a ready title.
        store.0.get().unwrap().execute("UPDATE tickets SET intent_title='Pinned intent' WHERE id=$1",
            [queued.id.to_string()]).unwrap();
        store.observe_automatic_runner(chosen, true, false, false).unwrap();
        store.scheduler_tick().unwrap();
        assert!(store.pending(chosen).unwrap().iter().any(|c| c.kind == CommandKind::PrepareWorkspace));
        assert_eq!(store.pending(default).unwrap(), preparations);
        assert_eq!(store.scheduler_policy(project.id).unwrap().unwrap().runner_ids, vec![default]);
    }

    #[test]
    fn auto_replaces_a_stale_local_runner_without_changing_manual_assignments() {
        for repository in ["/project", "C:/project", r"C:\project", r"\\host\share\project"] {
            assert_automatic_runner_replacement(repository);
        }
    }

    fn assert_automatic_runner_replacement(repository: &str) {
        let store = Store::open_test(std::path::Path::new(":memory:")).unwrap();
        let project = store.create_project(CreateProject {
            request_id: RequestId::new(), key: None, logo: None,
            name: "Automatic runner".into(),
            repository: repository.into(),
            base_branch: "main".into(), runner_mapping: None,
        }).unwrap();
        let old = RunnerId::new();
        let remote = RunnerId::new();
        let local = RunnerId::new();
        store.save_task(SaveTask {
            request_id: RequestId::new(), id: None, expected_revision: Revision(0),
            project_id: project.id, requested_session: None,
            prompt: "Run on an available host".into(), images: vec![],
        }).unwrap();
        store.autostart_runner(old).unwrap();
        // A legacy project could be pinned to its server even though the path
        // belongs to a desktop. Stop sending it there and recover when the
        // checkpoint-capable source runner comes online.
        store.observe_automatic_runner_location(old, true, false, true, true).unwrap();
        let snapshot = store.snapshot().unwrap();
        assert_eq!(snapshot.projects.iter().find(|p| p.id == project.id).unwrap().repository, repository);
        let assert_runner = |runner| {
            assert_eq!(store.scheduler_policy(project.id).unwrap().unwrap().runner_ids, [runner]);
        };
        store.observe_automatic_runner(remote, true, false, false).unwrap();
        store.scheduler_tick().unwrap();
        assert_runner(old);
        assert!(store.pending(old).unwrap().is_empty());
        store.observe_automatic_runner(local, true, true, true).unwrap();
        store.scheduler_tick().unwrap();
        assert_runner(local);
        assert!(store.pending(local).unwrap().iter().any(|c| c.kind == CommandKind::PrepareWorkspace));
        let p = store.snapshot().unwrap().projects.into_iter().find(|p| p.id == project.id).unwrap();
        assert_eq!(p.runner_mapping, Some(ProjectRunnerMapping::Automatic));
        store.update_project(p.id, UpdateProject {
            request_id: RequestId::new(), expected_revision: p.revision,
            name: None, key: None, logo: None, repository: None, base_branch: None,
            runner_mapping: Some(ProjectRunnerMapping::Runner(old)),
        }).unwrap();
        store.scheduler_tick().unwrap();
        assert_runner(old);
    }
}

impl Store {
    #[cfg(test)]
    fn observe_automatic_runner(&self, id: RunnerId, ready: bool, local_source: bool, checkpoint: bool) -> Result<()> {
        self.observe_automatic_runner_location(id, ready, local_source, checkpoint, false)
    }

    #[cfg(test)]
    pub(crate) fn observe_automatic_runner_location(
        &self, id: RunnerId, ready: bool, local_source: bool, checkpoint: bool, server_runner: bool,
    ) -> Result<()> {
        self.observe_runner_hardware(id, ready, local_source, checkpoint, server_runner, None)
    }

    pub(crate) fn observe_runner_hardware(
        &self, id: RunnerId, ready: bool, local_source: bool, checkpoint: bool, server_runner: bool,
        resources: Option<&factory_core::resources::ResourceUsage>,
    ) -> Result<()> {
        let mut connection = self.0.get().map_err(|_| StoreError::Internal)?;
        let db = connection.transaction()?;
        if super::runner_identities::is_removed(&db, id)? { return Ok(()); }
        let now = super::super::unix_ms();
        db.execute("INSERT INTO automatic_runner_contacts VALUES($1,$2)
            ON CONFLICT(runner_id) DO UPDATE SET seen_ms=excluded.seen_ms",
            params![id.to_string(), now])?;
        let cpus = resources.and_then(|sample| sample.logical_cpus).unwrap_or(0);
        let memory = resources.map_or(0, |sample| sample.host_memory_total_bytes.min(i64::MAX as u64));
        // The heartbeat already stamps accepted telemetry with the server clock.
        // Preserve that timestamp even when a later heartbeat reuses its sample.
        let host_cpu = resources.and_then(|sample| sample.host_cpu_percent).map(f64::from);
        let cpu_captured = resources.map(|sample| sample.captured_unix_ms);
        let previously_ready: Option<(bool, bool, bool, u32, u64)> = db.query_row(
            "SELECT local_source,checkpoint,server_runner,logical_cpus,memory_bytes FROM live_automatic_runners WHERE runner_id=$1 AND seen_ms >= $2",
            params![id.to_string(), now.saturating_sub(30_000)], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        ).optional()?;
        db.execute("DELETE FROM live_automatic_runners WHERE seen_ms < $1", [now.saturating_sub(60_000)])?;
        if ready {
            db.execute("INSERT INTO live_automatic_runners(runner_id,seen_ms,local_source,checkpoint,server_runner,logical_cpus,memory_bytes,host_cpu_percent,cpu_captured_ms)
                VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9)
                ON CONFLICT(runner_id) DO UPDATE SET seen_ms=excluded.seen_ms,local_source=excluded.local_source,
                    checkpoint=excluded.checkpoint,server_runner=excluded.server_runner,
                    logical_cpus=excluded.logical_cpus,memory_bytes=excluded.memory_bytes,
                    host_cpu_percent=excluded.host_cpu_percent,cpu_captured_ms=excluded.cpu_captured_ms",
                params![id.to_string(), now, local_source, checkpoint, server_runner, cpus, memory, host_cpu, cpu_captured])?;
        } else {
            db.execute("DELETE FROM live_automatic_runners WHERE runner_id=$1", [id.to_string()])?;
        }
        db.commit()?;
        if previously_ready != ready.then_some((local_source, checkpoint, server_runner, cpus, memory)) {
            self.wake_scheduler();
        }
        Ok(())
    }

    pub fn recover_local_projects(&self, runner: RunnerId) -> Result<()> {
        let mut db = self.0.get().map_err(|_| StoreError::Internal)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let commands = super::command_storage::select(&tx,
            "SELECT c.id FROM local_project_recovery r JOIN commands c ON c.id=r.command_id WHERE r.replacement_id IS NULL AND c.runner_id=$1",
            [runner.to_string()])?;
        for old in commands {
            let owner = super::work::stream(&tx, old.stream_id)?;
            let latest: String = tx.query_row(
                "SELECT id FROM commands WHERE stream_id=$1 ORDER BY rowid DESC NULLS LAST LIMIT 1",
                [owner.id.to_string()],
                |r| r.get(0),
            )?;
            if latest != old.id.to_string()
                || owner.runner_id != runner
                || owner.ownership_epoch != old.ownership_epoch
            {
                continue;
            }
            tx.execute_batch("SAVEPOINT local_project_retry")?;
            match Self::enqueue_in(
                &tx,
                owner.id,
                &EnqueueCommand {
                    request_id: RequestId::new(),
                    expected_revision: owner.revision,
                    kind: CommandKind::PrepareWorkspace,
                    prompt: None,
                },
                None,
                false,
            ) {
                Ok(new) => {
                    // Never replay a previous attempt against changed project configuration.
                    if new.workspace_spec != old.workspace_spec {
                        tx.execute_batch("ROLLBACK TO local_project_retry")?;
                    } else {
                        tx.execute("UPDATE local_project_recovery SET replacement_id=$1 WHERE command_id=$2",params![new.id.to_string(),old.id.to_string()])?;
                        tx.execute("UPDATE scheduler_runs SET prepare_id=$1 WHERE prepare_id=$2 AND agent_id IS NULL",params![new.id.to_string(),old.id.to_string()])?;
                        let rows=tx.prepare("SELECT t.id,r.discussion FROM scheduler_runs r
                            JOIN tickets t ON t.id=r.ticket_id WHERE r.prepare_id=$1
                            AND r.agent_id IS NULL AND t.execution_command=$2
                            AND NOT t.draft AND factory_intent_lifecycle(t.status) NOT IN ('done','cancelled')
                            AND NOT EXISTS(SELECT 1 FROM deleted_intents d WHERE d.ticket_id=t.id)")?
                            .query_map(params![new.id.to_string(),old.id.to_string()],
                                |r|Ok((r.get::<_,String>(0)?,r.get::<_,bool>(1)?)))?
                            .collect::<pg::Result<Vec<_>>>()?;
                        let ids=rows.iter().map(|(id,_)|id.parse().map_err(|_|StoreError::Internal))
                            .collect::<Result<Vec<TicketId>>>()?;
                        for (mut ticket,(_,discussion)) in super::relational::tickets_for_ids(&tx,&ids)?
                            .into_iter().zip(rows) {
                            ticket.execution_command=Some(new.id);
                            ticket.status=if discussion {TicketState::DiscussionPreparing}
                                else {TicketState::ImplementationPreparing};
                            ticket.routing_note="Neuer Arbeitsbereich wird auf dem ursprünglichen Runner vorbereitet. Originalauftrag und Verlauf bleiben erhalten.".into();
                            save_ticket(&tx,&mut ticket)?;
                        }
                        event(
                            &tx,
                            "project.folder_retry",
                            owner.id.to_string(),
                            &serde_json::json!({"previous_command":old.id,"replacement_command":new.id}),
                        )?;
                    }
                }
                Err(
                    StoreError::WorkConflict
                    | StoreError::Invalid(_)
                    | StoreError::RevisionConflict(_),
                ) => {
                    tx.execute_batch("ROLLBACK TO local_project_retry")?;
                }
                Err(e) => return Err(e),
            }
            tx.execute_batch("RELEASE local_project_retry")?;
        }
        tx.commit()?;
        Ok(())
    }
    pub fn autostart_runner(&self, runner: RunnerId) -> Result<()> {
        self.autostart_runner_at(runner, false)
    }

    pub(crate) fn autostart_runner_at(&self, runner: RunnerId, server_runner: bool) -> Result<()> {
        let mut db = self.0.get().map_err(|_| StoreError::Internal)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if super::runner_identities::is_removed(&tx, runner)? { return Ok(()); }
        let projects=super::relational::query_projects(&tx,"WHERE NOT p.deleted AND (
            NOT EXISTS(SELECT 1 FROM scheduler_policies policy WHERE policy.project_id=p.id)
            OR (EXISTS(SELECT 1 FROM scheduler_policies policy
                WHERE policy.project_id=p.id AND NOT EXISTS(
                    SELECT 1 FROM scheduler_policy_runners r WHERE r.project_id=policy.project_id))))
            ORDER BY p.rowid",[])?;
        for mut p in projects {
            {
                // A server registration cannot claim an unbound desktop path.
                if server_runner && super::work::absolute_runner_path(&p.repository) {
                    continue;
                }
                let tasks: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM tickets WHERE project_id=$1)",
                    [p.id.to_string()],
                    |r| r.get(0),
                )?;
                let used: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM streams WHERE project_id=$1)",
                    [p.id.to_string()],
                    |r| r.get(0),
                )?;
                if p.setup.is_none() && (!tasks || used) {
                    continue;
                }
                if !p.repository.contains("://")
                    && !is_local_repository(&p.repository)
                    && !p.repository.contains('@')
                {
                    p.repository = "factory:managed".into();
                }
                bind_project_runner(&mut p, runner);
                p.revision.0 += 1;
                super::relational::save_project(&tx,&p)?;
                event(&tx, "project.automatic_setup", p.id.to_string(), &p)?;
            }
            if let Some(mut existing) = policy(&tx, p.id)? {
                existing.runner_ids = vec![runner];
                existing.revision.0 += 1;
                save_policy(&tx, &existing)?;
            } else {
                save_policy(&tx, &SchedulerPolicy {
                    project_id: p.id,
                    revision: Revision(1),
                    enabled: true,
                    runner_ids: vec![runner],
                    max_parallel: p.max_sessions,
                })?;
            }
        }
        tx.commit()?;
        Ok(())
    }
    pub fn scheduler_policy(&self, id: ProjectId) -> Result<Option<SchedulerPolicy>> {
        let mut db = self.0.read().map_err(|_| StoreError::Internal)?;
        let tx = db.read_transaction()?;
        policy(&tx, id)
    }
    pub fn set_scheduler(&self, id: ProjectId, b: SetScheduler) -> Result<SchedulerPolicy> {
        self.mutate(
            b.request_id,
            &format!("scheduler.configure/{id}"),
            &b,
            |tx| {
                let exists: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM active_projects WHERE id=$1)",
                    [id.to_string()],
                    |r| r.get(0),
                )?;
                if !exists {
                    return Err(StoreError::NotFound);
                }
                if b.enabled {
                    let project=super::relational::load_project(tx,id)?;
                    if let Some(model) = super::models::role_selection(tx, id, "implementer")? {
                        super::models::require_available(tx, &model)?;
                    } else if project.setup.is_none()
                        || !project.profile.provider_id.is_empty()
                        || !project.profile.model_id.is_empty()
                    {
                        line(&project.profile.provider_id, 120)?;
                        line(&project.profile.model_id, 200)?;
                    }
                }
                if b.runner_ids.is_empty()
                    || b.runner_ids.len() > 16
                    || b.runner_ids.iter().collect::<BTreeSet<_>>().len() != b.runner_ids.len()
                    || !(1..=16).contains(&b.max_parallel)
                {
                    return Err(StoreError::Invalid(
                        "Scheduler needs 1..16 unique runners and parallelism 1..16",
                    ));
                }
                let previous = policy(tx, id)?.map_or(Revision(0), |p| p.revision);
                if previous != b.expected_revision {
                    return Err(StoreError::RevisionConflict(previous));
                }
                let p = SchedulerPolicy {
                    project_id: id,
                    revision: Revision(previous.0 + 1),
                    enabled: b.enabled,
                    runner_ids: b.runner_ids.clone(),
                    max_parallel: b.max_parallel,
                };
                save_policy(tx, &p)?;
                let mut project=super::relational::load_project(tx,id)?;
                if project.max_sessions != p.max_parallel {
                    project.max_sessions = p.max_parallel;
                    project.revision.0 += 1;
                    super::relational::save_project(tx,&project)?;
                    event(tx, "project.session_limit", id.to_string(), &project)?;
                }
                Ok(p)
            },
        )
    }
    pub fn set_dependencies(&self, id: TicketId, b: SetDependencies) -> Result<Ticket> {
        self.mutate(
            b.request_id,
            &format!("ticket.dependencies/{id}"),
            &b,
            |tx| {
                let mut t=super::relational::load_ticket(tx,id)?;
                if t.revision != b.expected_revision {
                    return Err(StoreError::RevisionConflict(t.revision));
                }
                if b.depends_on.len() > 100
                    || b.depends_on.iter().collect::<BTreeSet<_>>().len() != b.depends_on.len()
                {
                    return Err(StoreError::Invalid("Invalid dependency count or duplicate"));
                }
                let assigned: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM stream_tickets WHERE ticket_id=$1)",
                    [id.to_string()],
                    |r| r.get(0),
                )?;
                if assigned {
                    return Err(StoreError::WorkConflict);
                }
                let (cycle,foreign_dependency):(bool,bool)=tx.query_row(DEPENDENCY_CHECK_SQL,
                    params![b.depends_on.iter().map(ToString::to_string).collect::<Vec<_>>(),
                        t.project_id.to_string(),id.to_string()],|r|Ok((r.get(0)?,r.get(1)?)))?;
                if cycle {return Err(StoreError::Invalid("Dependency cycle"));}
                if foreign_dependency {return Err(StoreError::Invalid(
                    "Dependencies must belong to the same project"));}
                t.depends_on = b.depends_on.clone();
                super::relational::replace_ticket_dependencies(tx,&t)?;
                save_ticket(tx, &mut t)?;
                Ok(t)
            },
        )
    }
    pub fn scheduler_tick(&self) -> Result<()> {
        // Inspect immutable Git objects outside the scheduler's write transaction.
        let memory_inputs = super::memory::inputs(self)?;
        let mut db = self.0.get().map_err(|_| StoreError::Internal)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        super::controls::release_manual_intent_pauses(&tx)?;
        super::controller_lifecycle::retire_superseded(&tx)?;
        super::controller_lifecycle::retire_offline(&tx, super::super::unix_ms().saturating_sub(30_000))?;
        super::question_orchestrator::expire_checks(&tx, super::super::unix_ms())?;
        super::manual_sessions::advance_deferred(&tx)?;
        super::directs::advance_queued(&tx)?;
        super::agent_handoff::advance(&tx)?;
        super::manual_sessions::advance_recovered_implementations(&tx)?;
        let policies=super::scheduler_policy::query(&tx,"WHERE p.enabled ORDER BY p.rowid NULLS FIRST",[])?;
        let runner_mcps = super::mcp::bound_to_runners(&tx)?;
        for mut p in policies {
            let since = super::super::unix_ms().saturating_sub(30_000);
            if !p.enabled {
                continue;
            }
            let paused: bool = tx.query_row(
                "SELECT paused FROM active_projects WHERE id=$1",
                [p.project_id.to_string()],
                |r| r.get(0),
            )?;
            if paused {
                continue;
            }
            // Control-plane metadata is independent of Runner availability,
            // synchronization, workspace preparation and implementation slots.
            super::routing::advance_queued_titles(&tx, &p)?;
            let sync = super::project_sync::state(&tx, p.project_id)?;
            let automatic = sync.is_none();
            if let Some(sync) = &sync {
                p.runner_ids = if let Some(head) = &sync.head {
                    super::project_sync::ready(&tx, p.project_id, None, head)?
                } else { Vec::new() };
                // A new project head affects only new assignments. Existing
                // commands retain their Runner and their immutable source pin.
            }
            let mut allowed=Vec::new();
            for runner in &p.runner_ids {
                if super::runner_identities::accepts_intents(&tx,*runner)? { allowed.push(*runner); }
            }
            p.runner_ids=allowed;
            super::validation::recover_interrupted_snapshots(&tx, p.project_id)?;
            super::tasks::recover_stopped(&tx, p.project_id)?;
            super::validation::resume_legacy_snapshots(&tx, p.project_id)?;
            super::validation::resolve(&tx, p.project_id)?;
            tx.execute_batch("SAVEPOINT validation_start")?;
            match super::validation::start(&tx, &p) {
                Ok(()) => {}
                Err(StoreError::WorkConflict | StoreError::Invalid(_) | StoreError::RevisionConflict(_)) =>
                    tx.execute_batch("ROLLBACK TO validation_start")?,
                Err(error) => return Err(error),
            }
            tx.execute_batch("RELEASE validation_start")?;
            let priority = super::intent_actions::priority_implementations(&tx, p.project_id)?;
            let live = live_runner_hardware(&tx, since)?;
            if sync.is_none() {
                // Question handling and project controllers need a live source
                // even when all Intents are already running or waiting for input.
                refresh_automatic_runner(&tx,&mut p,&live)?;
            }
            tx.execute_batch("SAVEPOINT question_orchestration")?;
            match super::question_orchestrator::tick(&tx, &p) {
                Ok(()) => {}
                Err(
                    StoreError::WorkConflict
                    | StoreError::Invalid(_)
                    | StoreError::RevisionConflict(_),
                ) => tx.execute_batch("ROLLBACK TO question_orchestration")?,
                Err(error) => return Err(error),
            }
            tx.execute_batch("RELEASE question_orchestration")?;
            tx.execute_batch("SAVEPOINT workspace_recovery")?;
            match super::workspace_recovery::tick(&tx, &p) {
                Ok(()) => {}
                Err(StoreError::WorkConflict | StoreError::Invalid(_) | StoreError::RevisionConflict(_)) =>
                    tx.execute_batch("ROLLBACK TO workspace_recovery")?,
                Err(error) => return Err(error),
            }
            tx.execute_batch("RELEASE workspace_recovery")?;
            if automatic {
                if sync.is_none() {
                    export_portable_results(&tx, p.project_id, since)?;
                    return_portable_result(&tx, p.project_id, since)?;
                }
            }
            // Recovery may update the execution command or commission a repair.
            // Advance only our own prepared streams; never adopt a manual assignment.
            let mut preparing_cursor:Option<(i64,String)>=None;
            loop {
            let mut stmt=tx.prepare(&format!("SELECT r.ticket_id,r.stream_id,r.prepare_id,r.prompt,r.discussion,
                COALESCE(r.rowid,-1) AS run_order FROM scheduler_runs r JOIN tickets t ON t.id=r.ticket_id
                 WHERE t.project_id=$1 AND r.agent_id IS NULL
                     AND (factory_intent_lifecycle(t.status)='in_progress' OR t.status='waiting_source')
                    AND {DEPENDENCIES_READY_SQL}
                    AND ($2::bigint IS NULL OR (COALESCE(r.rowid,-1),r.ticket_id)>($2::bigint,$3::text))
                ORDER BY COALESCE(r.rowid,-1),r.ticket_id LIMIT $4"))?;
            let preparing = stmt
                .query_map(params![p.project_id.to_string(),preparing_cursor.as_ref().map(|c|c.0),
                    preparing_cursor.as_ref().map(|c|c.1.clone()),WORK_PAGE_SIZE], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, bool>(4)?,
                        r.get::<_, i64>(5)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            drop(stmt);
            let Some(last)=preparing.last() else {break;};
            preparing_cursor=Some((last.5,last.0.clone()));
            let ids=preparing.iter().map(|r|r.0.parse().map_err(|_|StoreError::Internal))
                .collect::<Result<Vec<TicketId>>>()?;
            let tickets=super::relational::tickets_for_ids(&tx,&ids)?;
            for ((_,sid,cid,prompt,discussion,_),ticket) in preparing.into_iter().zip(tickets) {
                let tid=ticket.id;
                let sid: StreamId = sid.parse().map_err(|_| StoreError::Internal)?;
                let t=&ticket;
                let owner = super::work::stream(&tx, sid)?;
                if !super::checkpoints::offline_seed_is_current(&tx, &owner)? {
                    let mut ticket = t.clone();
                    ticket.status=TicketState::WaitingSource;
                    super::routing::note(&tx, &mut ticket, "Vorbereiteter Auftrag benötigt einen aktuellen Projekt-Checkpoint. Quell-Runner verbinden und den aktuellen Projektstand in Synchronisation prüfen oder sichern.")?;
                    continue;
                }
                let latest = latest_command(&tx, sid)?;
                if let Some(sync) = &sync {
                    if let Some(pinned) = latest.workspace_spec.as_ref().and_then(|spec| spec.setup.as_ref())
                        .and_then(|setup| sync_commit(&setup.repository_source)) {
                        if sync.head.as_deref() != Some(pinned) && latest.state == CommandState::Succeeded
                            && checkpoint_runner_ready(&tx, owner.runner_id, since)? {
                            let mut ticket = t.clone();
                            super::tasks::queue_fresh_worktree(&tx, &mut ticket, latest.id, &prompt)?;
                            continue;
                        }
                    }
                }
                let target_git = super::routing::assigned_git(&tx, tid)?;
                let baseline = if latest.kind == CommandKind::Checkpoint {
                    super::checkpoints::load(&tx, latest.id)?.is_some_and(|spec| spec.committed_only)
                } else {
                    false
                };
                if latest.id.to_string() != cid && !baseline
                    || !matches!(latest.state, CommandState::Succeeded | CommandState::Failed)
                    || (latest.state == CommandState::Failed && !baseline)
                {
                    continue;
                }
                let source_ready = checkpoint_runner_ready(&tx, owner.runner_id, since)?;
                if automatic && baseline && !source_ready {
                    continue;
                }
                if automatic && !baseline && target_git.is_none() && source_ready
                    && latest.workspace_spec.as_ref().and_then(|spec| spec.setup.as_ref()).is_some()
                {
                    tx.execute_batch("SAVEPOINT automatic_checkpoint")?;
                    match Self::enqueue_in(&tx, sid, &EnqueueCommand {
                        request_id: RequestId::new(), expected_revision: owner.revision,
                        kind: CommandKind::Checkpoint, prompt: None,
                    }, None, false) {
                        Ok(checkpoint) => super::checkpoints::mark_committed_only(&tx, checkpoint.id)?,
                        Err(StoreError::WorkConflict | StoreError::Invalid(_) | StoreError::RevisionConflict(_)) =>
                            tx.execute_batch("ROLLBACK TO automatic_checkpoint")?,
                        Err(error) => return Err(error),
                    }
                    tx.execute_batch("RELEASE automatic_checkpoint")?;
                    continue;
                }
                 let local_mcps = super::mcp::for_ticket(&tx, tid, t.project_id)?;
                 // A rejected transition must not prevent other projects from advancing.
                 tx.execute_batch("SAVEPOINT scheduled_start")?;
                 let pins = super::models::ticket(&tx, tid)?;
                 let repo_skills = super::skills::for_ticket(&tx, tid, t.project_id)?;
                let followup = if discussion { None } else { super::intent_actions::implementation_followup(&tx, tid)? };
                let has_followup = followup.is_some();
                let prompt = if let Some(followup) = &followup {
                    format!("Continue this Intent from the current project state. The original request below is context; follow the latest user request where it differs.\n\nOriginal request:\n{prompt}\n\nLatest user request (including any attached files):\n{}", followup.prompt)
                } else { prompt };
                match Self::enqueue_with_pins(
                    &tx,
                    sid,
                    &EnqueueCommand {
                        request_id: RequestId::new(),
                        expected_revision: owner.revision,
                        kind: CommandKind::RunAgent,
                        prompt: Some(prompt),
                    },
                    None,
                    "",
                    pins.as_ref().and_then(|m| m.implementer.as_ref()),
                    Some((&repo_skills, &local_mcps)),
                    target_git,
                    discussion,
                    Some(&t.key),
                ) {
                    Ok(mut c) => {
                        // Routing, discussion handoffs and recovery may have already
                        // augmented or rewritten the user's input before enqueueing.
                        let spec = c.agent_spec.as_mut().ok_or(StoreError::Internal)?;
                         let has_routed_context = t.prompt.as_ref().is_some_and(|original|
                             spec.user_prompt.as_ref().unwrap_or(&spec.prompt) != original);
                         if has_routed_context { spec.user_prompt = t.prompt.clone(); }
                         if discussion {
                             if let Some(followup) = super::manual_sessions::queued_discussion_prompt(&tx, tid)? {
                                 spec.user_prompt = Some(followup.prompt);
                                  spec.images.extend(followup.images);
                                  spec.files.extend(followup.files);
                             }
                             super::manual_sessions::start_discussion(&tx, &mut c, tid)?;
                         } else {
                             if let Some(followup) = followup {
                                 spec.user_prompt = Some(followup.prompt);
                                  spec.images.extend(followup.images);
                                  spec.files.extend(followup.files);
                             }
                             super::validation::defer_publication(&tx, &mut c)?;
                             if has_routed_context || has_followup {
                                 super::work::save_command(&tx, &c, "pending")?;
                             }
                        }
                        let mut ticket = t.clone();
                        if discussion {
                            ticket.status = TicketState::DiscussionPreparing;
                            ticket.routing_note = DISCUSSION_OPEN_NOTE.into();
                         } else {
                             ticket.routing_note.clear();
                        }
                        ticket.execution_command = Some(c.id);
                        save_ticket(&tx, &mut ticket)?;
                        tx.execute(
                            "UPDATE scheduler_runs SET agent_id=$1 WHERE ticket_id=$2",
                            params![c.id.to_string(), tid.to_string()],
                        )?;
                        event(&tx, "scheduler.started", tid.to_string(), &c)?;
                    }
                    Err(StoreError::Invalid(reason))
                        if super::token_budgets::budget_reason(reason) =>
                    {
                        tx.execute_batch("ROLLBACK TO scheduled_start")?;
                        let mut ticket = t.clone();
                        super::routing::note(&tx,&mut ticket,"Tokenbudget blockiert: Limit erreicht oder Verbrauch unvollstaendig. Projektverbrauch (u) und Tokenlimits (b) pruefen.")?;
                    }
                    Err(StoreError::Invalid(reason)) if has_followup => {
                        tx.execute_batch("ROLLBACK TO scheduled_start")?;
                        let mut ticket = t.clone();
                        super::routing::note(&tx, &mut ticket, &format!("Implementer kann nicht starten: {reason}"))?;
                    }
                    Err(
                        StoreError::WorkConflict
                        | StoreError::Invalid(_)
                        | StoreError::RevisionConflict(_),
                    ) => {
                        tx.execute_batch("ROLLBACK TO scheduled_start")?;
                    }
                    Err(e) => return Err(e),
                }
                tx.execute_batch("RELEASE scheduled_start")?;
            }
            }
            let mut active=capacity(&tx,p.project_id)?;
            if p.runner_ids.is_empty() {
                     let any_runner=tx.query_row("SELECT EXISTS(SELECT 1 FROM live_automatic_runners l
                         WHERE l.seen_ms>=$1 AND NOT EXISTS(
                             SELECT 1 FROM runner_identities i WHERE i.id=l.runner_id AND i.no_intents))",
                         [since],|r|r.get::<_,bool>(0))?;
                     let (state,note)=assignment_blocker(sync.as_ref(),any_runner,active>=p.max_parallel as usize);
                    // Report a real Git conflict, including one that appears while
                    // intents already wait. Normal synchronization needs no log line.
                    let mut cursor:Option<String>=None;
                    loop {
                        let mut statement=tx.prepare("SELECT t.id FROM tickets t WHERE t.project_id=$1
                            AND NOT t.draft AND factory_intent_lifecycle(t.status) IN ('backlog','ready')
                            AND t.status IN ('backlog','ready','waiting_source','waiting_synchronization',
                                'waiting_runner','waiting_capacity','source_unavailable','source_git_conflict')
                            AND (t.status<>$2 OR t.routing_note<>$5)
                            AND ($3::text IS NULL OR t.id>$3) ORDER BY t.id LIMIT $4")?;
                        let ids=statement.query_map(params![p.project_id.to_string(),state.code(),cursor,WORK_PAGE_SIZE,note],
                            |r|r.get::<_,String>(0))?.collect::<pg::Result<Vec<_>>>()?;
                        let Some(last)=ids.last() else {break;};
                        cursor=Some(last.clone());
                        let ids=ids.into_iter().map(|id|id.parse().map_err(|_|StoreError::Internal)).collect::<Result<Vec<TicketId>>>()?;
                        for mut ticket in super::relational::tickets_for_ids(&tx,&ids)? {
                            ticket.status=state;
                            super::routing::note(&tx,&mut ticket,&note)?;
                        }
                    }
                continue;
            }
            active += super::validation::dispatch(&tx, p.project_id, (p.max_parallel as usize).saturating_sub(active))?;
            let mut counts=runner_load(&tx)?;
            let mut cursor=None;
            loop {
              // Keep queued Intents' capacity status current even while every
              // slot is occupied. These are metadata-only, bounded pages.
              let slots=(p.max_parallel as usize).saturating_sub(active);
              let ready=ready_page(&tx,p.project_id,&priority,cursor.as_ref(),
                  if slots==0 {WORK_PAGE_SIZE} else {slots})?;
              let Some(last)=ready.last() else {break;};
              cursor=Some(last.clone());
              let ids=ready.iter().map(|candidate|candidate.id).collect::<Vec<_>>();
              let tickets=super::relational::tickets_for_ids(&tx,&ids)?;
              for (candidate,mut t) in ready.into_iter().zip(tickets) {
                if t.execution_command.is_none() && t.session_prompt_request.is_some() {
                    t.requested_session = None;
                    t.session_prompt_request = None;
                    t.status = TicketState::Ready;
                    super::routing::note(&tx, &mut t, "")?;
                }
                 if candidate.assigned {
                     continue;
                 }
                 if !capacity_available(&tx,p.project_id,None)? {
                     if logic::capacity_wait(t.status) {
                         t.status=TicketState::WaitingCapacity;
                         super::routing::note(&tx,&mut t,&format!(
                             "Alle {} parallelen Ausführungsplätze dieses Projekts sind belegt; die Factory startet den Intent automatisch, sobald ein Platz frei wird.",
                             p.max_parallel))?;
                     }
                     continue;
                 }
                 let conversion_seed = super::directs::conversion_seed(&tx, t.id)?;
                let local_only = super::models::ticket_requires_local(&tx, &t)?;
                 let portable = if sync.is_none() && conversion_seed.is_none() && (automatic || t.requested_runner.is_some()) {
                     portable_source(&tx, p.project_id, since)?
                 } else { None };
                  let (runner, seed) = if let Some(runner) = t.requested_runner {
                      if !super::runner_identities::accepts_intents(&tx,runner)? {
                          t.status=TicketState::RunnerIncompatible;
                          super::routing::note(&tx,&mut t,
                              "Der fest zugeordnete Runner nimmt keine neuen Intents an. Einen Ausführungsrunner oder Auto Runner wählen.")?;
                          continue;
                      }
                      if local_only && live.contains_key(&runner) && !super::models::claude_ticket_ready(&tx, &t, runner)? {
                          t.status=TicketState::ModelProblem;
                          super::routing::note(&tx,&mut t,"Das ausgewählte Claude-Modell ist auf dem fest zugeordneten Runner nicht verfügbar.")?;
                         continue;
                     }
                     let ready: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM live_automatic_runners r
                         JOIN runner_identities i ON i.id=r.runner_id AND NOT i.removed
                          WHERE r.runner_id=$1 AND r.seen_ms>=$2)",
                          params![runner.to_string(),since],|r|r.get(0))?;
                      if !ready {
                           let removed:bool=tx.query_row("SELECT NOT EXISTS(SELECT 1 FROM runner_identities WHERE id=$1 AND NOT removed)",
                               [runner.to_string()],|r|r.get(0))?;
                            t.status=if removed {TicketState::RunnerUnavailable}
                                else {TicketState::WaitingRunner};
                           let note = if removed {"Der fest zugeordnete Runner wurde entfernt; einen anderen Runner oder Auto Runner wählen.".into()}
                                else {format!("Die Ausführung wartet auf die Verbindung mit Runner {runner}.")};
                          super::routing::note(&tx,&mut t,&note)?;
                         continue;
                     }
                     let project=super::relational::load_project(&tx,p.project_id)?;
                     let seed = if sync.is_some() {
                         if !p.runner_ids.contains(&runner) {
                             t.status=TicketState::WaitingSource;
                              super::routing::note(&tx,&mut t,"")?;
                             continue;
                         }
                         conversion_seed
                     } else if conversion_seed.is_some() {
                         conversion_seed
                     } else if let Some((project,source,_)) = portable {
                         let Some(seed) = super::checkpoints::offline_project_seed(&tx,&project,&source)? else {
                               t.status=TicketState::SourceUnavailable;
                               super::routing::note(&tx,&mut t,"Der benötigte Projekt-Checkpoint fehlt; die Factory prüft die gespeicherte Projektquelle erneut.")?;
                             continue;
                         };
                         Some(seed)
                     } else {
                         if (project.setup.is_some() && !project.runner_bindings.contains_key(&runner))
                             || !has_runner_repository_source(&tx,&project,runner)? {
                               t.status=TicketState::SourceUnavailable;
                               super::routing::note(&tx,&mut t,"Die gespeicherte Projektquelle ist dem gewählten Runner nicht zugeordnet; die Factory prüft die Zuordnung erneut.")?;
                             continue;
                         }
                         None
                     };
                     if seed.is_some() && !checkpoint_runner_ready(&tx,runner,since)? {
                          t.status=TicketState::RunnerIncompatible;
                         super::routing::note(&tx,&mut t,"Der gewählte Runner kann den Projekt-Checkpoint noch nicht laden. Runner aktualisieren oder eine andere Zuordnung wählen.")?;
                         continue;
                     }
                     (runner, seed)
                 } else if let Some((project, source, offline)) = portable {
                    let Some(seed) = super::checkpoints::offline_project_seed(&tx, &project, &source)? else {
                          t.status=TicketState::SourceUnavailable;
                          super::routing::note(&tx, &mut t, "Der benötigte Projekt-Checkpoint fehlt; die Factory prüft die gespeicherte Projektquelle erneut.")?;
                        continue;
                    };
                     let runner = automatic_target(&tx, offline.then_some(source.runner_id), &t, &live, &counts, runner_mcps)?;
                    let Some(runner) = runner else {
                        t.status=TicketState::WaitingRunner;
                          super::routing::note(&tx, &mut t, "")?;
                        continue;
                    };
                    (runner, Some(seed))
                 } else {
                     let mut eligible = Vec::new();
                     let source_project = if sync.is_none() && conversion_seed.is_none() {
                         Some(super::relational::load_project(&tx, p.project_id)?)
                     } else { None };
                     let candidates = if automatic && conversion_seed.is_none() {
                         live.keys().copied().collect()
                     } else { p.runner_ids.clone() };
                     let mut missing_source = false;
                      for runner in candidates {
                          if !super::runner_identities::accepts_intents(&tx,runner)? { continue; }
                         // Old fixed policies may have no presence record yet. A
                         // known runner that went away must not win on stale data.
                         if !live.contains_key(&runner) && (sync.is_some() || automatic || tx.query_row(
                             "SELECT EXISTS(SELECT 1 FROM automatic_runner_contacts WHERE runner_id=$1)",
                             [runner.to_string()], |r| r.get::<_, bool>(0))?) {
                             continue;
                         }
                         if (local_only && !super::models::claude_ticket_ready(&tx, &t, runner)?)
                             || (conversion_seed.is_some() && !checkpoint_runner_ready(&tx, runner, since)?) {
                             continue;
                         }
                         if let Some(project) = &source_project {
                             if (project.setup.is_some() && (!automatic || is_local_repository(&project.repository))
                                 && !project.runner_bindings.contains_key(&runner))
                                 || !has_runner_repository_source(&tx, project, runner)? {
                                 missing_source = true;
                                 continue;
                             }
                         }
                         eligible.push(runner);
                     }
                     let Some(runner) = runner_for_intent(&tx, &t, eligible, &live, &counts, runner_mcps)? else {
                          t.status=if missing_source { TicketState::SourceUnavailable }
                             else if live.is_empty() {TicketState::WaitingRunner}
                             else if local_only {TicketState::ModelProblem}
                             else {TicketState::WaitingRunner};
                          let note = if missing_source { "Projektquelle für die verfügbaren Runner fehlt. Repository in den Projekteinstellungen anbinden.".into() }
                              else if local_only { "Wartet auf einen Runner mit dem ausgewählten Claude-Modell.".into() }
                              else { String::new() };
                         super::routing::note(&tx, &mut t, &note)?;
                        continue;
                    };
                    (runner, conversion_seed)
                };
                let mut prompt = t.prompt.clone().unwrap_or_else(|| {
                    embedded_prompt!("implementer/work-on-ticket.md", id = t.id, title = t.title,
                        description = t.description, acceptance_criteria = t.acceptance_criteria)
                });
                if t.session_prompt_request.is_none() && prompt.trim().is_empty() && (!t.images.is_empty() || !t.files.is_empty()) {
                    prompt = embedded_prompt!("implementer/attachment-task.md").into();
                }
                let goal = t.title.chars().take(60).collect::<String>();
                if seed.is_none() && sync.is_none() {
                    let project=super::relational::load_project(&tx,p.project_id)?;
                    if !has_runner_repository_source(&tx, &project, runner)? {
                        t.status=TicketState::WaitingSource;
                        super::routing::note(&tx, &mut t,
                            "Projektquelle fehlt. Runner-Zuordnung und Repositorypfad des ausgewählten Runners in den Projekteinstellungen prüfen und korrigieren.")?;
                        continue;
                    }
                }
                let before_routing=t.clone();
                tx.execute_batch("SAVEPOINT routing_evaluation")?;
                  let route = (|| {
                      super::routing::route(&tx, &mut t)
                  })();
                let routed = match route {
                    Ok(route) => route,
                    Err(StoreError::Invalid(reason))
                        if super::token_budgets::budget_reason(reason) =>
                    {
                        tx.execute_batch("ROLLBACK TO routing_evaluation")?;
                        t = before_routing.clone();
                         t.status=TicketState::TokenLimit;
                        super::routing::note(&tx,&mut t,"Orchestrierungs-Tokenbudget blockiert: Projektverbrauch (u) und Tokenlimits (b) pruefen.")?;
                        super::routing::Route::Pending
                    }
                    Err(StoreError::Invalid(reason)) => {
                        tx.execute_batch("ROLLBACK TO routing_evaluation")?;
                        t = before_routing.clone();
                        t.status=TicketState::DispatchBlocked;
                        super::routing::note(&tx,&mut t,reason)?;
                        super::routing::Route::Pending
                    }
                    Err(StoreError::WorkConflict | StoreError::RevisionConflict(_)) => {
                        tx.execute_batch("ROLLBACK TO routing_evaluation")?;
                        t = before_routing;
                        t.status=TicketState::DispatchRetry;
                        super::routing::note(&tx,&mut t,"")?;
                        super::routing::Route::Pending
                    }
                    Err(e) => return Err(e),
                };
                tx.execute_batch("RELEASE routing_evaluation")?;
                let mut direct_git = None;
                match routed {
                    super::routing::Route::Pending => continue,
                    super::routing::Route::Session(root) => {
                        if seed.is_some() {
                            t.status=TicketState::WaitingSession;
                            super::routing::note(&tx, &mut t, "Ursprünglichen Runner verbinden und dessen native Session fortsetzen oder ausdrücklich eine andere Session wählen lassen. Native Sessions werden nicht auf andere Runner umgeleitet.")?;
                            continue;
                        }
                        if let Some(runner) =
                            super::routing::continue_task(&tx, &mut t, root, &prompt)?
                        {
                            active += 1;
                            *counts.entry(runner).or_default() += 1;
                        }
                        continue;
                    }
                    super::routing::Route::New | super::routing::Route::Discussion => {}
                    super::routing::Route::TargetGit { worktree_prompt, git } => {
                        let project=super::relational::load_project(&tx,t.project_id)?;
                        if seed.is_some()
                            || !project.setup.as_ref().is_some_and(|s| std::path::Path::new(&s.repository_source).is_absolute())
                            || !project.runner_bindings.get(&runner).is_some_and(|b| b.repository_path.is_empty())
                        {
                            t.status=TicketState::WaitingSource;
                            super::routing::note(&tx, &mut t, "Git-Schritte benötigen einen lokalen Ziel-Checkout. Auf dem zugeordneten Runner einen Checkout einrichten und dessen Repositorypfad in den Projekteinstellungen korrigieren.")?;
                            continue;
                        }
                        if let Some(work) = worktree_prompt {
                            prompt = work;
                        } else {
                            direct_git = Some(git);
                        }
                        super::routing::note(&tx, &mut t, "Orchestrator: Git-Schritte laufen im Ziel-Checkout")?;
                    }
                }
                let resumed_seq: Option<u64> = tx.query_row("SELECT e.sequence
                    FROM events e WHERE e.aggregate_id=$1 AND e.kind='task.workspace_requeued'
                    AND NOT EXISTS(SELECT 1 FROM events n WHERE n.aggregate_id=e.aggregate_id
                    AND n.kind IN ('scheduler.started','intent.action') AND n.sequence>e.sequence)
                    ORDER BY sequence DESC NULLS LAST LIMIT 1", [t.id.to_string()], |row| row.get(0)).optional()?;
                if let Some(seq) = resumed_seq {
                    if let Some(val) = super::structured_storage::event_payloads_by_sequences(&tx, &[seq])?.remove(&seq) {
                        if let Some(resumed_prompt) = val.get("prompt").and_then(|v| v.as_str()) {
                            prompt = resumed_prompt.to_owned();
                        }
                    }
                }
                let context_kind = match t.status {
                    TicketState::DiscussionQueued => Some("discussion.restart"),
                    TicketState::ImplementationQueued => Some("discussion.implement"),
                    _ => None,
                };
                 if let Some(kind) = context_kind {
                     if let Some(context) = super::manual_sessions::queued_discussion_context(&tx, t.id, kind)? {
                        prompt = if kind == "discussion.implement" {
                            embedded_prompt!("implementer/discussion-handoff.md", prompt = prompt, context = context)
                        } else {
                             embedded_prompt!("discussion/restart.md", prompt = prompt, context = context)
                         };
                         if kind == "discussion.restart" {
                             if let Some(followup) = super::manual_sessions::queued_discussion_prompt(&tx, t.id)? {
                                 prompt.push_str("\n\nNew user message:\n");
                                 prompt.push_str(&followup.prompt);
                             }
                         }
                    }
                }
                let mut stream = Self::create_stream_in(
                    &tx,
                    &CreateStream {
                        request_id: RequestId::new(),
                        project_id: p.project_id,
                        runner_id: runner,
                        goal,
                        ticket_ids: vec![t.id],
                    },
                )?;
                super::checkpoints::seed_stream(&tx, &mut stream, seed.as_ref())?;
                let direct = direct_git.is_some();
                let c = Self::enqueue_with_pins(
                    &tx,
                    stream.id,
                    &EnqueueCommand {
                        request_id: RequestId::new(),
                        expected_revision: stream.revision,
                        kind: if direct { CommandKind::TargetGit } else { CommandKind::PrepareWorkspace },
                        prompt: None,
                    },
                    None,
                    "",
                    None,
                    None,
                    direct_git,
                    false,
                    direct.then_some(t.key.as_str()),
                )?;
                let discussion = t.status.is_discussion();
                tx.execute("INSERT INTO scheduler_runs(ticket_id,stream_id,prepare_id,prompt,agent_id,discussion) VALUES($1,$2,$3,$4,$5,$6)",params![t.id.to_string(),stream.id.to_string(),c.id.to_string(),prompt,direct.then(|| c.id.to_string()),discussion])?;
                t.status = if discussion {TicketState::DiscussionPreparing} else {TicketState::ImplementationPreparing};
                t.execution_command = Some(c.id);
                if !discussion && !direct {
                    t.routing_note.clear();
                }
                save_ticket(&tx, &mut t)?;
                active += 1;
                *counts.entry(runner).or_default() += 1;
                event(
                    &tx,
                    "scheduler.assigned",
                    t.id.to_string(),
                    &serde_json::json!({"ticket":t.id,"stream":stream.id,"runner":runner,"policy_revision":p.revision}),
                )?;
              }
            }
            // Same tick as dispatch, including when all Implementer slots are full.
            tx.execute_batch("SAVEPOINT memory_extraction")?;
            match super::memory::tick(&tx, &p, memory_inputs.get(&p.project_id)) {
                Ok(()) => {}
                Err(
                    StoreError::WorkConflict
                    | StoreError::Invalid(_)
                    | StoreError::RevisionConflict(_),
                ) => tx.execute_batch("ROLLBACK TO memory_extraction")?,
                Err(error) => return Err(error),
            }
            tx.execute_batch("RELEASE memory_extraction")?;
        }
        // Compute once in the background, never in an Overview request.
        let mut projection = BTreeMap::new();
        let projects = tx.prepare("SELECT p.id,p.max_sessions,
            (SELECT count(*) FROM tickets t WHERE t.project_id=p.id
                AND t.status IN ('waiting_capacity','execution_waiting_capacity')
                AND NOT EXISTS(SELECT 1 FROM deleted_intents d WHERE d.ticket_id=t.id))
            FROM active_projects p")?.query_map([], |r|
                Ok((r.get::<_,String>(0)?,r.get::<_,usize>(1)?,r.get::<_,usize>(2)?)))?
            .collect::<pg::Result<Vec<_>>>()?;
        for (project,limit,waiting) in projects {
            let project=project.parse().map_err(|_|StoreError::Internal)?;
            let occupied=capacity(&tx,project)?;
            projection.insert(project,factory_protocol::ProjectCapacity {occupied,waiting,limit});
        }
        tx.commit()?;
        // Never hold the read-cache mutex across database I/O.
        self.4.lock().map_err(|_|StoreError::Internal)?.capacity=projection;
        Ok(())
    }
}
