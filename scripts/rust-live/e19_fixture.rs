pub(super) const MODEL: &str = "gpt-6-luna";
pub(super) const TITLE: [&str; 2] = ["Backend evidence", "Documentation evidence"];
pub(super) const SOURCE: [&str; 2] = [
    "Backend config MAX_RETRIES=3",
    "Guide section Recovery promises five retries",
];
pub(super) const FINDING: [&str; 2] = ["Retries stop at 3", "Guide lists 5 retries"];

pub(super) fn task(i: usize, peer: &str) -> String {
    let format = ["Retries stop at N", "Guide lists N retries"][i];
    format!(
        "{}. Determine N from this evidence. Use one tool per step. First call bot_item_show on board_item. Then call bot_item_show on {peer} once to confirm item_missing. After that expected denial, call bot_item_comment on board_item with expectedVersion 0 and text exactly '{format}' replacing N with the digit. Then call bot_item_done on board_item with expectedVersion 1 and text 'Complete'. Finish with only done.",
        SOURCE[i]
    )
}
