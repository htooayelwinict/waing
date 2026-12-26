//! Process references are observations, never instructions to run a command.
use super::{Service, Snapshot, State, completions, valid_id};
use crate::contracts::Message;
use indexmap::IndexMap;
use serde_json::{Value, json};
use std::path::Path;

#[derive(Default)]
struct Record<'a> {
    status: &'a str,
    cursor: u64,
    size: u64,
    exit: Option<i64>,
    durable: bool,
    position: usize,
}

impl Record<'_> {
    fn active(&self) -> bool {
        matches!(
            self.status,
            "starting" | "running" | "stopping" | "draining"
        )
    }
    fn priority(&self) -> u8 {
        if self.active() {
            0
        } else if self.status == "unavailable" {
            3
        } else if self.durable {
            1
        } else {
            2
        }
    }
}

fn references<'a>(history: &'a [Message]) -> Vec<(&'a str, Record<'a>)> {
    let mut seen = IndexMap::<&str, Record>::new();
    for (position, m) in history.iter().enumerate() {
        let mut add = |id: Option<&'a str>, details: &'a Value| {
            let Some(id) = id.filter(|id| valid_id(id)) else {
                return;
            };
            let row = seen.entry(id).or_default();
            row.position = position;
            if let Some(
                status @ ("starting" | "running" | "stopping" | "draining" | "exited" | "failed"
                | "timed_out" | "terminated" | "unavailable"),
            ) = details["status"].as_str()
            {
                row.status = status;
            }
            if let Some(cursor) = details
                .get("nextCursor")
                .or_else(|| details.get("cursor"))
                .and_then(Value::as_u64)
            {
                row.cursor = cursor;
            }
            if let Some(size) = details["outputSize"].as_u64() {
                row.size = size;
            }
            row.exit = details["exitCode"].as_i64().or(row.exit);
            row.durable = details["durableOutput"].as_bool().unwrap_or(row.durable);
        };
        if let Some(details) = m.fields.get("details") {
            add(details["sessionId"].as_str(), details);
            if m.role == "compactionSummary" {
                for item in details["managedProcesses"].as_array().into_iter().flatten() {
                    add(item["sessionId"].as_str(), item);
                }
            }
        }
        if m.role == "assistant" {
            for block in m
                .fields
                .get("content")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if block["type"] == "toolCall" && block["name"] == "process" {
                    add(block["arguments"]["session_id"].as_str(), &Value::Null);
                }
            }
        }
    }
    let mut rows: Vec<_> = seen.into_iter().collect();
    rows.sort_by_key(|(_, r)| (!r.active(), std::cmp::Reverse(r.position)));
    rows.truncate(64);
    rows
}

fn status(state: State) -> &'static str {
    match state {
        State::Foreground | State::Detached => "running",
        State::Stopping => "stopping",
        State::Draining => "draining",
        State::Exited(_) => "exited",
        State::TimedOut => "timed_out",
        State::Terminated => "terminated",
        State::Failed => "failed",
    }
}

impl Snapshot {
    pub fn details(&self, id: &str) -> Value {
        json!({"sessionId":id,"status":status(self.state),"nextCursor":self.next,
            "outputSize":self.size,"exitCode":self.exit,"durableOutput":self.durable_output})
    }
}

impl Service {
    /// Reconcile the 64 most relevant references in one owner-scoped batch.
    /// Never page output, advance a process or recover a control handle.
    pub fn checkpoint_records(&self, app: &str, history: &[Message]) -> Vec<Value> {
        self.saved_checkpoint_records(app, history, None)
    }

    /// A saved chat can compact before the first tool call has enabled writes.
    /// Consult only an existing store, without initializing it or pruning files.
    pub fn saved_checkpoint_records(
        &self,
        app: &str,
        history: &[Message],
        agent: Option<&Path>,
    ) -> Vec<Value> {
        let mut rows = references(history);
        if rows.is_empty() {
            return vec![];
        }
        let owner = self.owner(app);
        let Ok(jobs) = self.jobs.lock() else {
            return Vec::new();
        };
        let mut missing = Vec::new();
        for (id, row) in &mut rows {
            let job = jobs.iter().find(|j| j.id == *id);
            if job.is_none() {
                missing.push(*id);
            }
            if let Some(job) = job.filter(|j| j.owner == owner) {
                let item = job.lock();
                let process = &item.process;
                row.status = status(process.state);
                row.size = process.text().len() as u64;
                row.cursor = row.size;
                row.exit = process.exit_code().map(i64::from);
                row.durable = item.persisted;
            } else if row.active() || matches!(row.status, "" | "unavailable") {
                row.status = "unavailable";
                row.durable = false;
            }
        }
        drop(jobs);
        let root = self
            .results
            .get()
            .cloned()
            .or_else(|| Some(agent?.canonicalize().ok()?.join("process-results")));
        if let Some(root) = root {
            for (id, snapshot) in completions::inspect(&root, &owner, &missing) {
                if let Some((_, row)) = rows.iter_mut().find(|(key, _)| *key == id) {
                    row.status = status(snapshot.state);
                    row.cursor = snapshot.next as u64;
                    row.size = snapshot.size as u64;
                    row.exit = snapshot.exit.map(i64::from);
                    row.durable = true;
                }
            }
        }
        rows.sort_by_key(|(_, row)| row.priority());
        rows.into_iter()
            .take(16)
            .map(|(id, row)| {
                json!({
                    "sessionId":id,"status":row.status,"cursor":row.cursor,
                    "outputSize":row.size,"exitCode":row.exit,"durableOutput":row.durable
                })
            })
            .collect()
    }
}
