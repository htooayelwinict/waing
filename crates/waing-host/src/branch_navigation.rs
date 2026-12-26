use crate::{
    Error, Session, StreamProtocol, Usage, r#loop::Response, models::Model, runtime, sessions,
};
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use crate::compaction::{
    BranchPlan, BranchPlanError, Call, Failure, Mode, Request, plan_branch,
};

#[derive(Clone, Copy, Debug, Default)]
pub struct BranchSummaryOptions<'a> {
    pub custom_instructions: Option<&'a str>,
    pub replace_instructions: bool,
}

#[derive(Debug, PartialEq)]
pub enum BranchPreparationError {
    Session(Error),
    Plan(BranchPlanError),
}

impl Session {
    /// Prepare a summary from an already validated saved session snapshot.
    /// The returned plan is a candidate. The owner must revalidate and publish
    /// it with the guarded writer before adopting a new selection.
    pub fn prepare_branch_summary<'a>(
        &self,
        snapshot: &'a sessions::Session,
        target: &'a str,
        active: (&Model, &dyn runtime::Model),
        options: BranchSummaryOptions<'_>,
        cancel: &AtomicBool,
    ) -> Result<BranchPlan<'a>, BranchPreparationError> {
        self.tool_lease().map_err(BranchPreparationError::Session)?;
        let cancelled =
            || BranchPreparationError::Plan(BranchPlanError::Summary(Failure::Cancelled));
        if cancel.load(SeqCst) {
            return Err(cancelled());
        }
        let request = Request {
            active: active.0,
            summary: None,
            mode: Mode::Branch,
            cancel,
            // Branch preparation leaves time and row identity to publication.
            date: "",
            now: 0,
        };
        let result = plan_branch(
            &snapshot.entries,
            snapshot.leaf.as_deref(),
            target,
            Some(&request),
            |call| {
                let instructions = options.custom_instructions.filter(|text| !text.is_empty());
                let prompt = match instructions {
                    Some(text) if options.replace_instructions => {
                        // Keep the planner's serialized source. A delimiter inside
                        // source text precedes the actual closing boundary.
                        const CLOSE: &str = "\n</conversation>\n\n";
                        let (source, _) =
                            call.prompt.rsplit_once(CLOSE).ok_or(Failure::Boundary)?;
                        Some(format!("{source}{CLOSE}{text}"))
                    }
                    Some(text) => Some(format!("{}\n\nAdditional focus: {text}", call.prompt)),
                    None => None,
                };
                let call = Call {
                    prompt: prompt.as_deref().unwrap_or(call.prompt),
                    ..call
                };
                let response = active.1.summarize(&call);
                summary_result(response, call.cancel)
            },
        );
        self.tool_lease().map_err(BranchPreparationError::Session)?;
        if cancel.load(SeqCst) {
            return Err(cancelled());
        }
        result.map_err(BranchPreparationError::Plan)
    }
}

fn summary_result(response: Response, cancel: &AtomicBool) -> Result<(String, Usage), Failure> {
    let message = response.message;
    let stop = message
        .fields
        .get("stop_reason")
        .or_else(|| message.fields.get("stopReason"))
        .and_then(Value::as_str)
        .unwrap_or("stop");
    if cancel.load(SeqCst) || stop == "aborted" {
        return Err(Failure::Cancelled);
    }
    if stop == "error" {
        let error = message
            .fields
            .get("error_message")
            .and_then(Value::as_str)
            .filter(|error| !error.is_empty())
            .unwrap_or("Summarization failed");
        return Err(Failure::Unavailable(error.to_owned()));
    }

    let blocks = message.fields.get("content").and_then(Value::as_array);
    let mut protocol = StreamProtocol::default();
    if response.events.first() != Some(&"start")
        || response.events.last() != Some(&"done")
        || response
            .events
            .iter()
            .any(|event| protocol.accept(event).is_err())
        || message.role != "assistant"
        || !matches!(stop, "stop" | "length" | "toolUse")
    {
        return Err(Failure::Provider);
    }
    let usage = message
        .fields
        .get("usage")
        .map(|value| serde_json::from_value(value.clone()))
        .transpose()
        .map_err(|_| Failure::Provider)?
        .unwrap_or_default();
    let text = match blocks {
        Some(parts) => parts
            .iter()
            .filter(|part| part["type"] == "text")
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        None => message.text(),
    };
    Ok((text, usage))
}
