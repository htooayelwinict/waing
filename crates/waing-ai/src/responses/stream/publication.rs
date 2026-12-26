//! Owns which Responses updates are allowed to reach the callbacks.
use super::*;
use std::ops::Range;

pub(super) enum Preview {
    Start {
        at: u64,
        kind: Kind,
        id: String,
        name: String,
        arguments: String,
    },
    ResponseId(String),
    TextDelta(u64, String),
    TextEnd(u64),
    ThinkingDelta(u64, String),
    ThinkingEnd(u64, Value),
    // Refer to wire-time prefixes of the decoder's append-only buffer.
    ToolDelta(u64, Range<usize>),
    ArgumentsDone(u64, usize),
    CallDone(u64),
}

impl Preview {
    fn apply(
        &self,
        slots: &BTreeMap<u64, Slot>,
        text_ends: &mut BTreeMap<u64, TextEnd>,
        live: &mut Live<'_>,
    ) -> Result<(), Leaked> {
        match self {
            Self::Start {
                at,
                kind,
                id,
                name,
                arguments,
            } => {
                if *kind == Kind::Call && !arguments.is_empty() {
                    live.complete_arguments(*at, "", arguments, false)?;
                }
                live.signal(Signal::Start {
                    at: *at,
                    kind: *kind,
                    id,
                    name,
                    arguments,
                })
            }
            Self::ResponseId(id) => live.record_id(id),
            Self::TextDelta(_, delta) if delta.is_empty() => Ok(()),
            Self::TextDelta(at, delta) => live.text_delta(*at, delta, |live, released| {
                if matches!(text_ends.get(&released), Some(TextEnd::Guarded)) {
                    publish_text(released, slots, text_ends, live)?;
                }
                Ok(())
            }),
            Self::TextEnd(at) => publish_text(*at, slots, text_ends, live),
            Self::ThinkingDelta(at, text) => live.signal(Signal::ThinkingDelta { at: *at, text }),
            Self::ThinkingEnd(at, block) => live.signal(Signal::End {
                at: *at,
                block: block.clone(),
            }),
            Self::ToolDelta(at, range) => {
                live.tool_delta(*at, &slots[at].deltas[..range.end], range.start)
            }
            Self::ArgumentsDone(at, prior) => {
                let slot = &slots[at];
                let whole = slot.call.arguments_done.as_deref().ok_or(Leaked)?;
                live.complete_arguments(*at, &slot.deltas[..*prior], whole, true)?;
                Ok(())
            }
            // A wire completion is an ordering anchor. Only a validated
            // terminal answer can turn it into a public call end.
            Self::CallDone(_) => Ok(()),
        }
    }
}

#[derive(Clone)]
pub(super) enum TextEnd {
    Guarded,
    Published(Value),
}

impl TextEnd {
    pub(super) fn published(&self) -> Option<&Value> {
        match self {
            Self::Published(block) => Some(block),
            Self::Guarded => None,
        }
    }
}

fn publish_text(
    at: u64,
    slots: &BTreeMap<u64, Slot>,
    text_ends: &mut BTreeMap<u64, TextEnd>,
    live: &mut Live<'_>,
) -> Result<(), Leaked> {
    if live.cancelled() || matches!(text_ends.get(&at), Some(TextEnd::Published(_))) {
        return Ok(());
    }
    let Some(text) = slots[&at].text.as_ref() else {
        return Ok(());
    };
    if let Some(content) = text.completed_text() {
        let end = if live.text_is_held(at) {
            TextEnd::Guarded
        } else {
            let block = text.context.block(content);
            live.signal(Signal::End {
                at,
                block: block.clone(),
            })?;
            TextEnd::Published(block)
        };
        text_ends.insert(at, end);
    }
    Ok(())
}

#[derive(Default)]
enum Order {
    #[default]
    Inline,
    Tools {
        completed: Vec<u64>,
        held: Vec<Preview>,
    },
    Mixed,
}

#[derive(Default)]
pub(super) struct Publication {
    order: Order,
    text_ends: BTreeMap<u64, TextEnd>,
}

impl Publication {
    pub(super) fn rpc() -> Self {
        Self {
            order: Order::Tools {
                completed: vec![],
                held: vec![],
            },
            ..Self::default()
        }
    }

    pub(super) fn text_end(&self, at: u64) -> Option<&TextEnd> {
        self.text_ends.get(&at)
    }

    pub(super) fn response_id<'a>(&'a self, live: &'a Live<'_>) -> Option<&'a str> {
        if let Order::Tools { held, .. } = &self.order {
            for op in held.iter().rev() {
                if let Preview::ResponseId(id) = op {
                    return Some(id);
                }
            }
        }
        live.response_id()
    }

    pub(super) fn update(
        &mut self,
        update: Vec<Preview>,
        slots: &BTreeMap<u64, Slot>,
        live: &mut Live<'_>,
    ) -> Result<(), String> {
        if let Order::Tools { completed, held } = &mut self.order {
            let mixed = update
                .iter()
                .any(|op| matches!(op, Preview::Start { kind, .. } if *kind != Kind::Call));
            if mixed {
                if !held.is_empty() {
                    // The first mixed update can open a block and then fail
                    // at its delta. Trial both parts with callbacks disabled.
                    let ops = held.iter().chain(&update);
                    let mut text_ends = self.text_ends.clone();
                    live.preflight(|trial| previews(ops.clone(), slots, &mut text_ends, trial))?;
                    previews(ops, slots, &mut self.text_ends, live)?;
                    self.order = Order::Mixed;
                    return Ok(());
                }
                self.order = Order::Mixed;
            } else {
                for op in update {
                    match op {
                        op if !held.is_empty() => {
                            if let Preview::ArgumentsDone(at, _) = &op {
                                // Reject at wire time while the preview is still private.
                                let whole = slots[at]
                                    .call
                                    .arguments_done
                                    .as_deref()
                                    .ok_or(WITHHELD)?;
                                live.checked_arguments(whole).map_err(withheld)?;
                            }
                            held.push(op);
                        }
                        op @ Preview::Start {
                            kind: Kind::Call, ..
                        } if !completed.is_empty() => held.push(op),
                        Preview::CallDone(at) => completed.push(at),
                        op => previews(std::iter::once(&op), slots, &mut self.text_ends, live)?,
                    }
                }
                return Ok(());
            }
        }
        previews(&update, slots, &mut self.text_ends, live)
    }

    pub(super) fn close_incomplete(
        &self,
        preview: PreviewClose<'_>,
        live: &mut Live<'_>,
    ) -> Result<Response, String> {
        if matches!(self.order, Order::Inline) {
            // Preserve the direct stream's legacy close of a guarded preview.
            let arguments = live
                .complete_arguments(preview.at, preview.raw, preview.raw, false)
                .map_err(withheld)?;
            live.signal(Signal::End {
                at: preview.at,
                block: json!({"type":"toolCall","id":preview.id,"name":preview.name,"arguments":arguments}),
            }).map_err(withheld)?;
        }
        Err(INCOMPLETE_CALL.into())
    }

    pub(super) fn finish(
        self,
        slots: &BTreeMap<u64, Slot>,
        mut ends: BTreeMap<u64, Value>,
        guarded_ends: BTreeMap<u64, Value>,
        terminal_ends: Vec<TerminalEnd>,
        live: &mut Live<'_>,
    ) -> Result<(), String> {
        // Flush earlier guarded text before the terminal ends deferred for calls.
        let mut plan = vec![Operation::Flush];
        if let Order::Tools { completed, held } = &self.order {
            // A terminal-only text item also makes this a mixed answer.
            let mixed = terminal_ends.iter().any(|end| end.kind != Kind::Call);
            if !mixed {
                for &at in completed {
                    let block = ends.remove(&at).ok_or(INCONSISTENT_CALL)?;
                    plan.push(Operation::CallEnd(at, block));
                }
            }
            for preview in held {
                match preview {
                    Preview::CallDone(at) if !mixed => {
                        let block = ends.remove(at).ok_or(INCONSISTENT_CALL)?;
                        plan.push(Operation::CallEnd(*at, block));
                    }
                    Preview::CallDone(_) => (),
                    _ => plan.push(Operation::Preview(preview)),
                }
            }
        }
        for (at, block) in ends {
            plan.push(if slots[&at].kind == Kind::Call {
                Operation::CallEnd(at, block)
            } else {
                Operation::End(at, block)
            });
        }
        let mut last_slot = slots.range(..UNSCOPED).next_back().map_or(0, |(&at, _)| at);
        for TerminalEnd { at, kind, block } in terminal_ends {
            if let Some(at) = at {
                plan.push(Operation::End(at, block));
            } else {
                last_slot = last_slot
                    .checked_add(1)
                    .filter(|&at| at != UNSCOPED)
                    .ok_or("Invalid OpenAI output index")?;
                plan.push(Operation::Terminal(last_slot, kind, block));
            }
        }
        plan.push(Operation::Flush);
        // Recheck the whole display order, including terminal-only items and
        // both flushes, before exposing any ends or held previews.
        let run = |live: &mut Live<'_>| apply_plan(&plan, slots, &guarded_ends, live);
        live.preflight(run)?;
        run(live)
    }
}

fn previews<'a>(
    updates: impl IntoIterator<Item = &'a Preview>,
    slots: &BTreeMap<u64, Slot>,
    text_ends: &mut BTreeMap<u64, TextEnd>,
    live: &mut Live<'_>,
) -> Result<(), String> {
    active(live)?;
    for preview in updates {
        preview.apply(slots, text_ends, live).map_err(withheld)?;
        active(live)?;
    }
    Ok(())
}

enum Operation<'a> {
    Flush,
    Preview(&'a Preview),
    CallEnd(u64, Value),
    Terminal(u64, Kind, Value),
    End(u64, Value),
}

fn active(live: &Live<'_>) -> Result<(), String> {
    if live.cancelled() {
        Err("Cancelled".into())
    } else {
        Ok(())
    }
}

fn apply_plan(
    plan: &[Operation<'_>],
    slots: &BTreeMap<u64, Slot>,
    guarded_ends: &BTreeMap<u64, Value>,
    live: &mut Live<'_>,
) -> Result<(), String> {
    // Only tool and response metadata previews can reach the terminal plan.
    let mut text_ends = BTreeMap::new();
    active(live)?;
    for op in plan {
        let result = match op {
            Operation::Flush => live.flush_text(|live, at| {
                if let Some(block) = guarded_ends.get(&at) {
                    live.signal(Signal::End {
                        at,
                        block: block.clone(),
                    })?;
                }
                Ok(())
            }),
            Operation::Preview(preview) => preview.apply(slots, &mut text_ends, live),
            Operation::CallEnd(at, block) => {
                live.finish_deltas(*at, &slots[at].deltas)
                    .map_err(withheld)?;
                active(live)?;
                live.signal(Signal::End {
                    at: *at,
                    block: block.clone(),
                })
            }
            Operation::Terminal(at, kind, block) => {
                live.append(*at, *kind, block).map_err(withheld)?;
                active(live)?;
                live.signal(Signal::End {
                    at: *at,
                    block: block.clone(),
                })
            }
            Operation::End(at, block) => live.signal(Signal::End {
                at: *at,
                block: block.clone(),
            }),
        };
        active(live)?;
        result.map_err(withheld)?;
    }
    Ok(())
}
