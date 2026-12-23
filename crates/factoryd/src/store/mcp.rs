use super::*;
use factory_protocol::mcp::*;
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn catalog(db: &Connection) -> Result<LocalMcpCatalog> {
    super::catalog_storage::load_local_mcp_catalog(db)
}

pub(super) fn project(db: &Connection, id: ProjectId) -> Result<ProjectLocalMcps> {
    super::catalog_storage::load_project_mcps(db, id)
}

fn clean(value: &str, max: usize) -> bool {
    !value.trim().is_empty() && value.len() <= max && !value.chars().any(char::is_control)
}

impl Store {
    pub fn local_mcp_catalog(&self) -> Result<LocalMcpCatalog> {
        let db = self.0.read().map_err(|_| StoreError::Internal)?;
        catalog(&db)
    }

    pub fn save_local_mcp_catalog(&self, input: SetLocalMcpCatalog) -> Result<LocalMcpCatalog> {
        self.mutate(input.request_id, "mcp.local.catalog", &input, |tx| {
            let current = catalog(tx)?;
            if input.catalog.revision != current.revision {
                return Err(StoreError::RevisionConflict(current.revision));
            }
            if input.catalog.entries.len() > 32 {
                return Err(StoreError::Invalid("Maximal 32 lokale MCP-Server"));
            }
            let mut saved = input.catalog.clone();
            let mut ids = BTreeSet::new();
            for entry in &mut saved.entries {
                if !valid_repo_skill_id(&entry.id) || !ids.insert(entry.id.clone())
                    || !clean(&entry.name, 80) || entry.command.is_empty() || entry.command.len() > 32
                    || !Path::new(&entry.command[0]).is_absolute()
                    || entry.command.iter().any(|arg| arg.len() > 512 || arg.contains('{') || arg.chars().any(char::is_control))
                    || entry.runners.len() > 32 || entry.excluded_runners.len() > 256
                {
                    return Err(StoreError::Invalid("Ungültiger MCP: eindeutige ID, Name und absoluter Programmpfad erforderlich"));
                }
                entry.runners.sort_unstable();
                entry.runners.dedup();
                entry.excluded_runners.sort_unstable();
                entry.excluded_runners.dedup();
            }
            let remote = super::remote_mcp::entries(tx)?;
            if remote.iter().any(|m| ids.contains(&m.reference.id)) {
                return Err(StoreError::Invalid("Diese MCP-ID ist bereits als Remote-MCP vergeben"));
            }
            ids.extend(remote.into_iter().map(|m| m.reference.id));
            let allowed_ids = ids.into_iter().collect::<Vec<_>>();
            let in_use: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM project_mcp_grants g JOIN active_projects p ON p.id=g.project_id
                 WHERE NOT (g.mcp_id=ANY($1::text[])))",
                [allowed_ids],
                |r| r.get(0),
            )?;
            if in_use {
                return Err(StoreError::Invalid("MCP zuerst in allen Projekten entfernen"));
            }
            saved.entries.sort_by(|a, b| a.id.cmp(&b.id));
            saved.revision.0 += 1;
            super::catalog_storage::save_local_mcp_catalog(tx, &saved)?;
            // Do not send commands or arguments through the general event feed.
            event(tx, "mcp.catalog", "local".into(), &saved.revision)?;
            Ok(saved)
        })
    }

    pub fn project_local_mcps(&self, id: ProjectId) -> Result<ProjectLocalMcps> {
        let db = self.0.read().map_err(|_| StoreError::Internal)?;
        super::skills::check_project(&db, id)?;
        project(&db, id)
    }

    pub fn save_project_local_mcps(
        &self,
        id: ProjectId,
        input: SetProjectLocalMcps,
    ) -> Result<ProjectLocalMcps> {
        self.mutate(input.request_id, &format!("project.mcp.local/{id}"), &input, |tx| {
            super::skills::check_project(tx, id)?;
            let current = project(tx, id)?;
            if input.settings.revision != current.revision {
                return Err(StoreError::RevisionConflict(current.revision));
            }
            let mut saved = input.settings.clone();
            let available = catalog(tx)?;
            let remote = super::remote_mcp::entries(tx)?;
            saved.required.sort_unstable();
            saved.optional.sort_unstable();
            let wanted = saved.required.iter().chain(&saved.optional).collect::<Vec<_>>();
            if wanted.len() > 8 || wanted.iter().copied().collect::<BTreeSet<_>>().len() != wanted.len()
                || wanted.iter().any(|id| !available.entries.iter().any(|e| &e.id == *id)
                   && !remote.iter().any(|e| &e.reference.id == *id))
            {
                return Err(StoreError::Invalid("Maximal acht unterschiedliche MCPs aus dem Factory-Katalog wählen"));
            }
            saved.revision.0 += 1;
            super::catalog_storage::save_project_mcps(tx, id, &saved)?;
            event(tx, "project.mcp.local", id.to_string(), &saved)?;
            Ok(saved)
        })
    }

    pub(crate) fn observe_mcp_runner(
        &self,
        id: RunnerId,
        available: bool,
        remote: bool,
    ) -> Result<()> {
        let mut connection = self.0.get().map_err(|_| StoreError::Internal)?;
        let db = connection.transaction()?;
        let now = super::super::unix_ms();
        db.execute(
            "DELETE FROM live_mcp_runners WHERE seen_ms < $1",
            [now.saturating_sub(60_000)],
        )?;
        if available {
            db.execute("INSERT INTO live_mcp_runners VALUES($1,$2,$3) ON CONFLICT(runner_id) DO UPDATE SET seen_ms=excluded.seen_ms,remote=excluded.remote",
                        params![id.to_string(), now, remote])?;
        } else {
            db.execute(
                "DELETE FROM live_mcp_runners WHERE runner_id=$1",
                [id.to_string()],
            )?;
        }
        db.commit()?;
        Ok(())
    }

}

pub(super) fn selected(db: &Connection, id: ProjectId) -> Result<McpProfile> {
    resolve(db, id, &[])
}

pub(super) fn resolve(db: &Connection, id: ProjectId, optional: &[String]) -> Result<McpProfile> {
    let grants = project(db, id)?;
    let wanted = selected_ids(&grants, optional)?;
    if wanted.is_empty() {
        return Ok(McpProfile::default());
    }
    let available = catalog(db)?;
    let remote = super::remote_mcp::entries(db)?;
    let mut result = McpProfile::default();
    for id in wanted {
        if let Some(m) = available.entries.iter().find(|e| e.id == id) {
            result.local.push(m.clone());
        } else if let Some(m) = remote.iter().find(|e| e.reference.id == id) {
            result.remote.push(m.reference.clone());
        }
    }
    Ok(result)
}

fn selected_ids(grants: &ProjectLocalMcps, optional: &[String]) -> Result<Vec<String>> {
    // Historical required entries are defaults, never execution requirements.
    // Stale or unauthorized selections are skipped without granting access.
    let mut wanted = grants.required.clone();
    wanted.extend(optional.iter().filter(|id|
        grants.optional.contains(id) || grants.required.contains(id)).cloned());
    wanted.sort_unstable();
    wanted.dedup();
    Ok(wanted)
}

fn reconcile_optional(grants: &ProjectLocalMcps, requested: &[String], _previous: &[String]) -> Result<Vec<String>> {
    Ok(requested.iter().filter(|id| grants.optional.contains(id))
        .cloned().collect::<BTreeSet<_>>().into_iter().collect())
}

pub(super) fn submission_optional(
    db: &Connection,
    project_id: ProjectId,
    ticket: TicketId,
    requested: Option<&[String]>,
    new: bool,
) -> Result<Vec<String>> {
    let grants = project(db, project_id)?;
    let previous = if new { Vec::new() } else {
        super::catalog_storage::load_task_mcps(db, ticket)?.map_or_else(Vec::new, |(_, ids)| ids)
    };
    let selected = requested.unwrap_or_else(|| if new { &grants.optional } else { &previous });
    reconcile_optional(&grants, selected, &previous)
}

pub(super) fn pin(
    tx: &Transaction<'_>,
    ticket: TicketId,
    profile: McpProfile,
    optional: Vec<String>,
) -> Result<()> {
    super::catalog_storage::save_task_mcps(tx, ticket, &profile, &optional)
}

pub(super) fn omit(profile: &mut McpProfile, id: &str) {
    profile.local.retain(|mcp| mcp.id != id);
    profile.remote.retain(|mcp| mcp.id != id);
}

pub(super) fn for_ticket(
    db: &Connection,
    ticket: TicketId,
    project_id: ProjectId,
) -> Result<McpProfile> {
    let mut profile = match super::catalog_storage::load_task_mcps(db, ticket)? {
        Some((profile, _)) => profile,
        None => selected(db, project_id)?,
    };
    let inferred = inferred_ids(db, ticket)?;
    if !inferred.is_empty() {
        for entry in catalog(db)?.entries {
            if inferred.contains(&entry.id) && !profile.local.iter().any(|e| e.id == entry.id) {
                profile.local.push(entry);
            }
        }
        for entry in super::remote_mcp::entries(db)? {
            if inferred.contains(&entry.reference.id) && !profile.remote.iter().any(|e| e.id == entry.reference.id) {
                profile.remote.push(entry.reference);
            }
        }
        profile.local.sort_by(|a, b| a.id.cmp(&b.id));
        profile.remote.sort_by(|a, b| a.id.cmp(&b.id));
    }
    Ok(profile)
}

fn inferred_ids(db: &Connection, ticket: TicketId) -> Result<BTreeSet<String>> {
    Ok(db.prepare("SELECT mcp_id FROM intent_inferred_mcps WHERE ticket_id=$1")?
        .query_map([ticket.to_string()], |row| row.get(0))?.collect::<pg::Result<_>>()?)
}

pub(super) fn clear_inferred(tx: &Transaction<'_>, ticket: TicketId) -> Result<()> {
    tx.execute("DELETE FROM intent_inferred_mcps WHERE ticket_id=$1", [ticket.to_string()])?;
    Ok(())
}

pub(super) fn save_inferred(tx: &Transaction<'_>, ticket: TicketId, ids: BTreeSet<String>) -> Result<()> {
    clear_inferred(tx, ticket)?;
    for id in ids {
        tx.execute("INSERT INTO intent_inferred_mcps(ticket_id,mcp_id) VALUES($1,$2)", params![ticket.to_string(), id])?;
    }
    Ok(())
}

pub(super) fn title_choices(db: &Connection, project_id: ProjectId) -> Result<BTreeMap<String, String>> {
    let optional = project(db, project_id)?.optional;
    if optional.is_empty() { return Ok(BTreeMap::new()); }
    Ok(catalog(db)?.entries.into_iter().map(|e| (e.id, e.name))
        .chain(super::remote_mcp::entries(db)?.into_iter().map(|e| (e.reference.id, e.reference.name)))
        .filter(|(id, _)| optional.contains(id)).collect())
}

pub(super) fn task_optional(db: &Connection, ticket: TicketId) -> Result<Vec<String>> {
    let project_id = db.query_row("SELECT project_id FROM tickets WHERE id=$1",
        [ticket.to_string()], |row| row.get::<_, String>(0))?;
    let project_id = project_id.parse().map_err(|_| StoreError::Internal)?;
    let grants = project(db, project_id)?;
    let previous = super::catalog_storage::load_task_mcps(db, ticket)?.map_or_else(Vec::new, |(_, opt)| opt);
    reconcile_optional(&grants, &previous, &previous)
}

pub(super) fn default_optional(db: &Connection, project_id: ProjectId) -> Result<Vec<String>> {
    Ok(project(db, project_id)?.optional)
}

    pub(super) fn granted(db: &Connection, project_id: ProjectId, id: &str) -> Result<bool> {
    let grants = project(db, project_id)?;
    Ok(grants
        .required
        .iter()
        .chain(&grants.optional)
        .any(|entry| entry == id))
}

pub(super) fn runtime_profile(db: &Connection, id: ProjectId, runner: RunnerId, pinned: &McpProfile) -> Result<McpProfile> {
    if pinned.is_empty() {
        return Ok(McpProfile::default());
    }
    let grants = project(db, id)?;
    let active = catalog(db)?;
    let remote = super::remote_mcp::entries(db)?;
    Ok(filter_runtime_profile(pinned, &grants, &active, &remote, runner))
}

fn filter_runtime_profile(pinned: &McpProfile, grants: &ProjectLocalMcps,
    active: &LocalMcpCatalog, remote: &[RemoteMcp], runner: RunnerId) -> McpProfile {
    // Pinned is which local MCPs to use, not their definition: after a change in the
    // catalog, such as the runner assignment, the current entry applies.
    McpProfile { local: pinned.local.iter().filter_map(|p| active.entries.iter().find(|e| e.id == p.id)).filter(|e| {
        (grants.required.contains(&e.id) || grants.optional.contains(&e.id)) && e.enabled_on(runner)
    }).cloned().collect(), remote: pinned.remote.iter().filter(|e| {
        (grants.required.contains(&e.id) || grants.optional.contains(&e.id))
            && remote.iter().any(|m| &m.reference == *e)
    }).cloned().collect() }
}

#[cfg(test)]
mod stateless_mcp_selection {
    use super::*;

    #[test]
    fn unavailable_required_and_optional_tools_are_skipped_individually() {
        let runner = RunnerId::new();
        let local = |id: &str, enabled| LocalMcp {
            id:id.into(), name:id.into(), command:vec!["/missing/program".into()],
            all_runners:enabled, runners:vec![], excluded_runners:vec![],
        };
        let selected = McpProfile {
            local:vec![local("required", false),local("available", true),local("revoked", true),local("removed", true)],
            remote:vec![],
        };
        let grants = ProjectLocalMcps { revision:Revision(0), required:ids(&["required", "removed"]),
            optional:ids(&["available"]) };
        let catalog = LocalMcpCatalog { revision:Revision(0), entries:selected.local[..3].to_vec() };
        let profile = filter_runtime_profile(&selected,&grants,&catalog,&[],runner);
        assert_eq!(profile.local,vec![local("available", true)]);
        // A missing executable is handled by the background transport, never
        // by rejecting this execution profile or choosing another runner.
        assert_eq!(profile.local[0].command,["/missing/program"]);
        let empty = filter_runtime_profile(&selected,&grants,&LocalMcpCatalog {
            revision:Revision(1),entries:vec![],
        },&[],runner);
        assert!(empty.is_empty());
    }

    #[test]
    fn historical_required_mcp_can_be_omitted_for_automatic_recovery() {
        let mut profile = McpProfile { local:vec![LocalMcp {
            id:"required".into(),name:"Required".into(),command:vec![],
            all_runners:true,runners:vec![],excluded_runners:vec![],
        }], remote:vec![RemoteMcpRef {id:"remote".into(),name:"Remote".into(),revision:Revision(1)}] };
        omit(&mut profile,"required");
        assert!(profile.local.is_empty());
        assert_eq!(profile.remote.len(),1);
        omit(&mut profile,"remote");
        assert!(profile.is_empty());
    }

    fn grants() -> ProjectLocalMcps {
        ProjectLocalMcps {
            revision: Revision(2),
            required: vec!["required".into()],
            optional: vec!["local".into(), "remote".into()],
        }
    }

    fn ids(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).into()).collect()
    }

    #[test]
    fn stateless_pinned_mcp_follows_the_current_catalog_entry() {
        let [windows, mac] = [RunnerId::new(), RunnerId::new()];
        let blender = |command: &str, all_runners, runners: &[RunnerId]| LocalMcp {
            id:"blender".into(), name:"Blender".into(), command:vec![command.into()],
            all_runners, runners:runners.to_vec(), excluded_runners:vec![],
        };
        let pinned = McpProfile { local:vec![blender("/old", true, &[])], remote:vec![] };
        let grants = ProjectLocalMcps { revision:Revision(0), required:vec![], optional:ids(&["blender"]) };
        let current = blender("/new", false, &[windows]);
        let catalog = LocalMcpCatalog { revision:Revision(1), entries:vec![current.clone()] };
        assert_eq!(filter_runtime_profile(&pinned,&grants,&catalog,&[],windows).local, [current]);
        assert!(filter_runtime_profile(&pinned,&grants,&catalog,&[],mac).is_empty());
        // Neither a revoked grant nor an MCP that was not selected comes back.
        let revoked = ProjectLocalMcps { optional:vec![], ..grants.clone() };
        assert!(filter_runtime_profile(&pinned,&revoked,&catalog,&[],windows).is_empty());
        assert!(filter_runtime_profile(&McpProfile::default(),&grants,&catalog,&[],windows).is_empty());
    }

    #[test]
    fn promoted_optional_is_required_exactly_once() {
        assert_eq!(selected_ids(&grants(), &ids(&["required", "remote"])).unwrap(),
            ids(&["remote", "required"]));
        assert_eq!(reconcile_optional(&grants(), &ids(&["required", "remote"]), &[]).unwrap(),
            ids(&["remote"]));
    }

    #[test]
    fn revoked_persisted_selection_does_not_block_saving() {
        let previous = ids(&["revoked", "required", "local"]);
        assert_eq!(reconcile_optional(&grants(), &previous, &previous).unwrap(), ids(&["local"]));
        assert_eq!(reconcile_optional(&grants(), &ids(&["revoked", "remote"]), &previous).unwrap(),
            ids(&["remote"]));
    }

    #[test]
    fn revoked_selection_is_not_replaced_by_new_optional_defaults() {
        let previous = ids(&["revoked"]);
        assert!(reconcile_optional(&grants(), &previous, &previous).unwrap().is_empty());
        assert!(reconcile_optional(&grants(), &[], &previous).unwrap().is_empty());
        assert_eq!(selected_ids(&grants(), &[]).unwrap(), ids(&["required"]));
    }

    #[test]
    fn unauthorized_mcp_is_skipped_without_blocking_the_request() {
        let previous = ids(&["revoked"]);
        assert!(reconcile_optional(&grants(), &ids(&["foreign"]), &previous).unwrap().is_empty());
        assert_eq!(selected_ids(&grants(), &ids(&["foreign", "local"])).unwrap(), ids(&["local", "required"]));
    }

    #[test]
    fn duplicate_selections_do_not_block_execution() {
        for id in ["required", "local"] {
            let selected = selected_ids(&grants(), &ids(&[id, id])).unwrap();
            assert_eq!(selected.iter().filter(|value| value.as_str() == id).count(),1);
        }
    }

    #[test]
    fn new_intent_keeps_all_optional_defaults() {
        let grants = grants();
        assert_eq!(reconcile_optional(&grants, &grants.optional, &[]).unwrap(), grants.optional);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_program() -> String {
        std::env::current_exe().unwrap().into_os_string().into_string().unwrap()
    }

    #[test]
    fn catalog_defaults_to_all_runners_and_persists_explicit_exclusions() {
        let store = Store::open_test(Path::new(":memory:")).unwrap();
        let first = RunnerId::new();
        let future = RunnerId::new();
        let old = serde_json::json!({
            "revision": 0,
            "entries": [{"id":"test","name":"Test","command":[fixture_program()],"runners":[first]}]
        });
        let mut val = old.clone();
        val["entries"][0]["all_runners"] = serde_json::json!(true);
        let legacy_upgraded: LocalMcpCatalog = serde_json::from_value(val).unwrap();
        {
            let mut db = store.0.get().unwrap();
            let tx = db.transaction().unwrap();
            super::super::catalog_storage::save_local_mcp_catalog(&tx, &legacy_upgraded).unwrap();
            tx.commit().unwrap();
        }
        let mut catalog = store.local_mcp_catalog().unwrap();
        assert!(catalog.entries[0].enabled_on(first));
        assert!(catalog.entries[0].enabled_on(future));
        catalog.entries[0].excluded_runners = vec![first, first];
        store.save_local_mcp_catalog(SetLocalMcpCatalog {
            request_id: RequestId::new(), catalog,
        }).unwrap();
        let restored = store.local_mcp_catalog().unwrap();
        assert_eq!(restored.entries[0].excluded_runners, vec![first]);
        assert!(!restored.entries[0].enabled_on(first));
        assert!(restored.entries[0].enabled_on(future));
        assert!(restored.entries[0].enabled_on(RunnerId::new()));
        // Old immutable execution profiles keep their original allowlist.
        let pinned: LocalMcp = serde_json::from_value(old["entries"][0].clone()).unwrap();
        assert!(pinned.enabled_on(first));
        assert!(!pinned.enabled_on(future));
    }

}
