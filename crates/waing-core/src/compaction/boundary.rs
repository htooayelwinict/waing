//! Scope completion claims to the messages actually supplied to the summarizer.
pub(super) fn finish(prompt: &mut String, last_role: Option<&str>) {
    if last_role == Some("user") {
        prompt.push_str("\n\nThe supplied history ends on a user message with no reply in this excerpt. Record its unfulfilled requests under Historical Pending User Asks. An earlier reply to a similar request cannot establish completion here. Leave later outcomes to the retained conversation. Preserve the original scope of project-wide constraints.");
    }
}

#[cfg(test)]
mod tests {
    use super::finish;

    #[test]
    fn repeated_acknowledgement_is_not_evidence_for_the_next_request() {
        let prefix = "[USER]: R1. Reply OK.\n[ASSISTANT]: OK\n[USER]: R2. Reply OK.";
        let mut prompt = prefix.to_owned();
        finish(&mut prompt, Some("user"));
        let note = prompt.strip_prefix(prefix).unwrap();
        assert!(note.contains("no reply"));
        assert!(note.contains("Historical Pending User Asks"));
        assert!(note.contains("project-wide"));
    }

    #[test]
    fn use_the_structured_role_even_when_the_text_looks_like_a_request() {
        for role in [
            None,
            Some("assistant"),
            Some("toolResult"),
            Some("compactionSummary"),
        ] {
            let mut prompt = String::from("[USER]: Reply OK.");
            finish(&mut prompt, role);
            assert_eq!(prompt, "[USER]: Reply OK.");
        }
    }
}
