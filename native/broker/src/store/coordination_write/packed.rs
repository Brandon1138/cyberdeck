//! Keep one canonical event payload per id. The decision index uses stable
//! positions, and only the few events selected by this batch need a tree.
use crate::{jsjson, store};
use indexmap::IndexMap;
use parking_lot::Mutex;
use serde_json::Value;
use std::sync::OnceLock;

struct Event {
    body: Box<str>,
    // Retry validation borrows a stored event before announcing its clone.
    // The writer clears these cells at the end of the exclusive batch.
    retry: OnceLock<Value>,
}

impl Event {
    fn decode(&self) -> Value {
        jsjson::parse(&self.body).expect("canonical event from validated coordination transaction")
    }
}

#[derive(Default)]
pub(crate) struct Events {
    rows: IndexMap<String, Event>,
    borrowed: Mutex<Vec<usize>>,
}

impl Events {
    pub(super) fn insert(&mut self, id: String, row: &Value) -> store::Result<()> {
        self.rows.insert(
            id,
            Event {
                body: jsjson::stringify(row)?.into_boxed_str(),
                retry: OnceLock::new(),
            },
        );
        Ok(())
    }

    pub(super) fn len(&self) -> usize {
        self.rows.len()
    }

    pub(super) fn previous(&self, id: &str) -> Option<(usize, Value)> {
        self.rows.get_full(id).map(|(i, _, e)| (i, e.decode()))
    }

    pub(super) fn at(&self, index: usize) -> Value {
        self.rows[index].decode()
    }

    pub(super) fn others<'a>(&'a self, id: &'a str) -> impl Iterator<Item = Value> + 'a {
        self.rows
            .iter()
            .filter(move |(key, _)| *key != id)
            .map(|(_, e)| e.decode())
    }

    pub(crate) fn get(&self, id: &str) -> Option<&Value> {
        let (i, _, event) = self.rows.get_full(id)?;
        Some(event.retry.get_or_init(|| {
            self.borrowed.lock().push(i);
            event.decode()
        }))
    }

    pub(super) fn finish_batch(&mut self) {
        for i in self.borrowed.get_mut().drain(..) {
            self.rows[i].retry.take();
        }
    }
}

#[cfg(test)]
impl std::ops::Index<&str> for Events {
    type Output = Value;
    fn index(&self, id: &str) -> &Value {
        self.get(id).expect("stored test event")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retries_keep_canonical_bytes_and_drop_trees_at_batch_end() {
        let mut events = Events::default();
        for state in ["active", "superseded"] {
            let row =
                jsjson::parse(r#"{"7":1e-7,"2":"\ud800","eventId":"id","summary":"\ufdd0🦀"}"#)
                    .unwrap();
            let mut row = row;
            row["state"] = state.into();
            let expected = jsjson::stringify(&row).unwrap();
            events.insert("id".into(), &row).unwrap();
            assert_eq!(events.len(), 1);
            assert!(events.rows[0].retry.get().is_none());
            assert_eq!(jsjson::stringify(&events.at(0)).unwrap(), expected);
            for _ in 0..2 {
                assert_eq!(
                    jsjson::stringify(events.get("id").unwrap()).unwrap(),
                    expected
                );
            }
            assert_eq!(*events.borrowed.lock(), [0]);
            events.finish_batch();
            assert!(events.rows[0].retry.get().is_none());
        }
    }
}
