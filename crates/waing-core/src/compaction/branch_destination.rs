//! Read-only navigation planning over the unprojected session records.
use super::{Call, Entry, Failure, Message, Mode, Request, Value, clean, json, safe_details};
use crate::contracts::Usage;
use std::collections::{HashMap, HashSet};

#[derive(Debug, PartialEq)]
pub enum BranchPlanError {
    UnknownTarget,
    InvalidAncestry,
    InvalidMessage,
    Summary(Failure),
}

#[derive(Debug, PartialEq)]
pub enum BranchPlan<'a> {
    NoOp { target: &'a str },
    Move(BranchMove<'a>),
}

#[derive(Debug, PartialEq)]
pub struct BranchMove<'a> {
    pub old_leaf: Option<&'a str>,
    pub target: &'a str,
    /// Chronological raw records after the common ancestor.
    pub departing: Vec<&'a Value>,
    pub parent: Option<&'a str>,
    pub editor: Option<String>,
    /// A branch_summary row for the session owner to assign an ID and timestamp.
    pub append: Option<Value>,
}

type Rows<'a> = HashMap<&'a str, Option<&'a Value>>;

fn parent_id(row: &Value) -> Result<Option<&str>, BranchPlanError> {
    match &row["parentId"] {
        Value::Null => Ok(None),
        Value::String(id) if !id.is_empty() => Ok(Some(id)),
        _ => Err(BranchPlanError::InvalidAncestry),
    }
}

// Read from leaf to root. A duplicate ID has no unambiguous row in the index.
fn ancestry<'a>(
    rows: &Rows<'a>,
    mut next: Option<&'a str>,
) -> Result<Vec<&'a Value>, BranchPlanError> {
    let mut path = Vec::new();
    let mut seen = HashSet::new();
    while let Some(id) = next {
        let row = rows
            .get(id)
            .copied()
            .flatten()
            .ok_or(BranchPlanError::InvalidAncestry)?;
        if !seen.insert(id) {
            return Err(BranchPlanError::InvalidAncestry);
        }
        path.push(row);
        next = parent_id(row)?;
    }
    Ok(path)
}

fn branch_message(row: &Value) -> Result<Option<Message>, BranchPlanError> {
    let message = match row["type"].as_str() {
        Some("message") => row["message"].clone(),
        Some("custom_message") => json!({"role": "custom", "content": row["content"]}),
        Some("compaction") => json!({"role": "compactionSummary", "summary": row["summary"]}),
        Some("branch_summary") => json!({
            "role": "branchSummary", "summary": row["summary"],
            "details": row["details"], "fromHook": row["fromHook"],
        }),
        _ => return Ok(None),
    };
    serde_json::from_value(message)
        .map(Some)
        .map_err(|_| BranchPlanError::InvalidMessage)
}

/// Resolve a navigation against immutable session records. With `summary` set,
/// reuse the Branch generator on the departing suffix. The caller owns any
/// revalidation or write needed to apply the returned plan.
pub fn plan_branch<'a>(
    snapshot: &'a [Value],
    old_leaf: Option<&'a str>,
    target: &'a str,
    summary: Option<&Request<'_>>,
    provider: impl FnMut(Call) -> Result<(String, Usage), Failure>,
) -> Result<BranchPlan<'a>, BranchPlanError> {
    let mut rows = HashMap::with_capacity(snapshot.len());
    for row in snapshot {
        if let Some(id) = row["id"].as_str().filter(|id| !id.is_empty()) {
            rows.entry(id)
                .and_modify(|entry| *entry = None)
                .or_insert(Some(row));
        }
    }
    if !rows.contains_key(target) {
        return Err(BranchPlanError::UnknownTarget);
    }
    let target_path = ancestry(&rows, Some(target))?;
    if old_leaf == Some(target) {
        return Ok(BranchPlan::NoOp { target });
    }
    let destination = target_path[0];
    let target_ids: HashSet<_> = target_path
        .iter()
        .filter_map(|row| row["id"].as_str())
        .collect();
    let mut departing: Vec<_> = ancestry(&rows, old_leaf)?
        .into_iter()
        .take_while(|row| !target_ids.contains(row["id"].as_str().unwrap()))
        .collect();
    departing.reverse();

    let editable = destination["type"] == "custom_message"
        || (destination["type"] == "message" && destination["message"]["role"] == "user");
    let (parent, editor) = if editable {
        (
            parent_id(destination)?,
            branch_message(destination)?.map(|message| message.text()),
        )
    } else {
        (Some(target), None)
    };
    let append = if let Some(request) = summary.filter(|_| !departing.is_empty()) {
        if request.mode != Mode::Branch {
            return Err(BranchPlanError::Summary(Failure::Boundary));
        }
        let mut entries = Vec::new();
        for row in &departing {
            if let Some(message) = branch_message(row)? {
                entries.push(Entry {
                    id: row["id"].as_str().unwrap().into(),
                    message,
                });
            }
        }
        let checkpoint = request
            .generate(&entries, provider)
            .map_err(BranchPlanError::Summary)?;
        let candidate = json!({
            "type": "branch_summary", "parentId": parent, "fromId": parent.unwrap_or("root"),
            "summary": clean(&checkpoint.summary), "details": safe_details(checkpoint.details),
            "fromHook": false,
        });
        request.check().map_err(BranchPlanError::Summary)?;
        Some(candidate)
    } else {
        None
    };
    Ok(BranchPlan::Move(BranchMove {
        old_leaf,
        target,
        departing,
        parent,
        editor,
        append,
    }))
}
