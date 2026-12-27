//! A single write can be in flight on the adapter. Its reply belongs to
//! the originating draft, even if the user has since changed conversations.
use std::{collections::HashMap, ops::Range, path::PathBuf};

/// Keep caret and selection positions tied to the exact, in-memory UTF-8 draft.
#[derive(Default)]
pub(super) struct Draft {
    pub body: String,
    pub selections: Vec<(Range<usize>, bool)>,
}

pub(super) struct Pending {
    pub key: String,
    pub body: String,
    pub images: Vec<PathBuf>,
}

#[derive(Debug, PartialEq)]
pub(super) enum Receipt {
    Accepted(String),
    Rejected(String),
    Unconfirmed(String),
}

impl Pending {
    pub fn receipt(&self, id: Option<String>, message: Option<String>, unknown: bool) -> Receipt {
        let failed = || "Submission failed. Your draft was kept.".to_string();
        if unknown {
            return Receipt::Unconfirmed(message.unwrap_or_else(failed));
        }
        match id {
            Some(id) if !id.is_empty() && (self.key.is_empty() || self.key == id) => {
                Receipt::Accepted(id)
            }
            Some(_) => Receipt::Unconfirmed(
                "The broker replied for a different conversation. Check delivery before retrying."
                    .into(),
            ),
            None => Receipt::Rejected(message.unwrap_or_else(failed)),
        }
    }

    pub fn clear_saved_draft(&self, drafts: &mut HashMap<String, Draft>) {
        if drafts.get(&self.key).is_some_and(|d| d.body == self.body) {
            drafts.remove(&self.key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending(key: &str) -> Pending {
        Pending {
            key: key.into(),
            body: "first".into(),
            images: vec![],
        }
    }

    #[test]
    fn only_a_new_chat_can_change_the_receipt_destination() {
        let reply = |key: &str| pending(key).receipt(Some("B".into()), None, false);
        assert_eq!(reply(""), Receipt::Accepted("B".into()));
        assert_eq!(reply("B"), Receipt::Accepted("B".into()));
        assert!(matches!(reply("A"), Receipt::Unconfirmed(_)));
        assert!(matches!(
            pending("").receipt(Some(String::new()), None, false),
            Receipt::Unconfirmed(_)
        ));
    }

    #[test]
    fn a_missing_or_uncertain_receipt_never_clears_a_draft() {
        let submission = pending("A");
        assert_eq!(
            submission.receipt(None, Some("Busy".into()), false),
            Receipt::Rejected("Busy".into())
        );
        for id in [None, Some("A".into())] {
            assert!(matches!(
                submission.receipt(id, None, true),
                Receipt::Unconfirmed(_)
            ));
        }
    }

    #[test]
    fn a_background_success_only_consumes_the_exact_submitted_text() {
        let mut drafts = HashMap::from([("A", "edited"), ("B", "first"), ("", "first")].map(
            |(id, body)| {
                (
                    id.into(),
                    Draft {
                        body: body.into(),
                        selections: vec![(3..3, false)],
                    },
                )
            },
        ));
        pending("A").clear_saved_draft(&mut drafts);
        assert_eq!(drafts["A"].body, "edited");
        assert_eq!(drafts["A"].selections[0], (3..3, false));
        pending("B").clear_saved_draft(&mut drafts);
        assert!(!drafts.contains_key("B"));
        assert_eq!(drafts[""].body, "first");
        pending("").clear_saved_draft(&mut drafts);
        assert_eq!(drafts.len(), 1);
    }
}
