//! Local owner projection. Reading it must never open a chat, create tables,
//! acknowledge a message or resume a provider. Shared viewers use separate scopes.
use super::{Host, bot, has_table, settings, storage};
use crate::{Result, fault, session_adapter::{Row, SidebarSignal, View}};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidebar_filters_skip_and_stale_host_pages_at_the_host_boundary() {
        let root = crate::test_profile();
        let mut host = crate::open(root.path()).unwrap();
        let active = "a".repeat(32);
        let paused = "b".repeat(32);
        host.connection().unwrap().execute(
            "INSERT INTO bots(id,name,paused,revision) VALUES(?1,'Active',0,0),(?2,'Paused',1,0)",
            [&active, &paused],
        ).unwrap();
        let request = |host: &Host, view| json!({"roster":host.roster_id,"revision":0,"view":view});

        let first = host.owner_sidebar(&request(&host, json!({"hidePausedBots":true,"limit":1}))).unwrap();
        assert_eq!(first["bots"], json!([{"id":active,"name":"Active","paused":false,"revision":0}]));
        assert!(first.get("next").is_none());

        let unfiltered = host.owner_sidebar(&request(&host, json!({"limit":1}))).unwrap();
        let cursor = unfiltered["next"].clone();
        host.instance = "c".repeat(32);
        assert_eq!(
            host.owner_sidebar(&request(&host, json!({"limit":1,"cursor":cursor}))).unwrap_err().code,
            "stale_revision"
        );

        host.connection().unwrap().execute("UPDATE settings SET enabled=0", []).unwrap();
        let skipped = host.owner_sidebar(&request(&host, json!({}))).unwrap();
        assert_eq!(skipped["bots"], json!([]));
        assert_eq!(skipped["enabled"], false);
        assert!(skipped.get("next").is_none());
    }
}

fn valid_view(view: &Value) -> bool {
    view.as_object().is_some_and(|fields| fields.iter().all(|(key, value)| match key.as_str() {
        "hidePausedBots" | "hideSleepingBots" | "hideSharedBots" |
        "hidePoppedOutBots" | "hideSleepingWorkers" => value.is_boolean(),
        "sortBy" => value.is_string(),
        "limit" => value.as_u64().is_some_and(|n| (1..=100).contains(&n)),
        "cursor" => value.as_object().is_some_and(|m| m.len() == 2)
            && value["offset"].as_u64().is_some_and(|n| n > 0)
            && value["snapshot"].as_str().is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())),
        _ => false,
    }))
}

fn sidebar_snapshot(
    roster_id: &str,
    instance: &str,
    revision: i64,
    enabled: bool,
    selection: &Value,
    entries: &[(Value, u64, u64, u64)],
) -> String {
    let mut fingerprint = Sha256::new();
    fingerprint.update(waing_bots_wire::canonical(&json!([roster_id, instance, revision, enabled, selection])));
    for entry in entries {
        fingerprint.update(waing_bots_wire::canonical(&json!(entry)));
    }
    format!("{:x}", fingerprint.finalize())
}

impl Host {
    pub(crate) fn owner_sidebar(&self, request: &Value) -> Result<Value> {
        let invalid = || fault("invalid_request");
        if !request["roster"].is_string() || !valid_view(&request["view"]) {
            return Err(invalid());
        }
        if request["roster"] != self.roster_id {
            return Err(fault("stale_revision"));
        }
        let view = &request["view"];
        let limit = view["limit"].as_u64().unwrap_or(50) as usize;
        let offset = usize::try_from(view["cursor"]["offset"].as_u64().unwrap_or(0)).map_err(|_| invalid())?;
        let mut db = self.connection()?;
        let tx = db.transaction().map_err(storage)?;
        self.verify_journal(&tx)?;
        let (enabled, revision) = settings(&tx)?;
        if request["revision"].as_i64() != Some(revision) {
            return Err(fault("stale_revision"));
        }
        if !enabled {
            if offset > 0 {
                return Err(fault("stale_revision"));
            }
            return Ok(json!({"bots":[],"enabled":false,"revision":revision,
                "roster_id":self.roster_id,"host":{"instance":self.instance}}));
        }

        // Chat tables are lazy. Scope before aggregation so a teammate's
        // private messages cannot change this page, its order or its cursor.
        let facts = if has_table(&tx, "bot_chats")? && has_table(&tx, "bot_chat_messages")? {
            "SELECT b.id,b.name,b.paused,b.revision,b.active_work,
                    coalesce(max(c.unread),0),coalesce(max(m.rowid),0)
               FROM bots b LEFT JOIN bot_chats c ON c.bot=b.id AND c.viewer='owner'
                    AND c.visible=1 AND c.retired=0 AND c.background=0
               LEFT JOIN bot_chat_messages m ON m.session=c.id AND m.bot=b.id AND m.viewer='owner'
              GROUP BY b.rowid ORDER BY b.rowid"
        } else {
            "SELECT id,name,paused,revision,active_work,0,0 FROM bots ORDER BY rowid"
        };
        let mut query = tx.prepare(facts).map_err(storage)?;
        let entries = query.query_map([], |r| {
            Ok((bot(r)?, r.get::<_, u64>(4)?, r.get::<_, u64>(5)?, r.get::<_, u64>(6)?))
        }).map_err(storage)?.collect::<rusqlite::Result<Vec<_>>>().map_err(storage)?;
        drop(query);
        drop(tx);
        drop(db);

        let mut selection = view.clone();
        selection.as_object_mut().unwrap().remove("cursor");
        let snapshot = sidebar_snapshot(
            &self.roster_id,
            &self.instance,
            revision,
            enabled,
            &selection,
            &entries,
        );
        if offset > 0 && view["cursor"]["snapshot"] != snapshot {
            return Err(fault("stale_revision"));
        }
        let rows: Vec<_> = entries.iter().map(|(bot, work, unread, activity)| Row {
            host: &self.instance,
            viewer: "owner",
            name: bot["name"].as_str().unwrap_or_default(),
            paused: bot["paused"] == true,
            signal: if *unread > 0 { SidebarSignal::Unread }
                else if *work > 0 { SidebarSignal::Working }
                else { SidebarSignal::Idle },
            activity_at: *activity,
            ..Row::default()
        }).collect();
        let options = View::normalize(view);
        let page = options.page(&rows, &self.instance, "owner", offset, limit + 1);
        let mut bots = Vec::with_capacity(page.len().min(limit));
        for row in page.iter().take(limit) {
            // Equal names are allowed. Preserve the exact row selected by View.
            let index = rows.iter().position(|source| std::ptr::eq(source, *row))
                .ok_or_else(|| fault("storage_error"))?;
            bots.push(&entries[index].0);
        }
        let mut result = json!({"bots":bots,"enabled":enabled,"revision":revision,
            "roster_id":self.roster_id,"host":{"instance":self.instance}});
        if page.len() > limit {
            result["next"] = json!({"offset":offset + limit,"snapshot":snapshot});
        }
        Ok(result)
    }
}
