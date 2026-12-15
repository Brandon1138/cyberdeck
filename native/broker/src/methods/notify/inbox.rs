//! The canonical writer gate serializes operations across aliases and feeds.
//! Lend the loaded store to one operation without holding a mutex through
//! reentrant instruction callbacks. A nested writer checks out its own view.
//! File identity guards against returning an older view after such callbacks.
use super::*;
use std::ops::{Deref, DerefMut};

pub(super) struct Checkout<'a> {
    slot: &'a Mutex<Option<Inbox>>,
    store: Option<Inbox>,
}
impl Deref for Checkout<'_> {
    type Target = Inbox;
    fn deref(&self) -> &Inbox {
        self.store.as_ref().expect("checked out until drop")
    }
}
impl DerefMut for Checkout<'_> {
    fn deref_mut(&mut self) -> &mut Inbox {
        self.store.as_mut().expect("checked out until drop")
    }
}
impl Drop for Checkout<'_> {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            *self.slot.lock() = self.store.take();
        }
    }
}

impl Feed {
    fn load_inbox(&self) -> Result<Inbox> {
        #[cfg(test)]
        if let Some(hook) = self.replay_hook.lock().take() {
            hook();
        }
        Inbox::load(self.root()).map_err(store_error)
    }
    pub(super) fn inbox(&self) -> Result<Checkout<'_>> {
        let cached = self.inbox.lock().take();
        let store = match cached {
            Some(store) if store.current().map_err(store_error)? => store,
            _ => self.load_inbox()?,
        };
        Ok(Checkout {
            slot: &self.inbox,
            store: Some(store),
        })
    }

    pub(super) fn refresh_inbox(&self, store: &mut Inbox) -> Result<()> {
        if !store.current().map_err(store_error)? {
            *store = self.load_inbox()?;
        }
        Ok(())
    }
}
