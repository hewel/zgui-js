use std::cell::{Cell, RefCell};

use rustc_hash::FxHashMap;
use zgui_dom::{Document, NodeIndex, NodeKey};
use zgui_vocab::projection::Projection;

struct Entry {
    options: Projection,
    attached: bool,
}

/// Staged projection registrations; detached nodes may reattach in the same edit turn.
#[derive(Default)]
pub(crate) struct Projections {
    entries: RefCell<FxHashMap<NodeKey, Entry>>,
    topology_dirty: Cell<bool>,
    revision: Cell<u64>,
}

impl Projections {
    pub(crate) fn note_topology_change(&self) {
        if !self.entries.borrow().is_empty() {
            self.topology_dirty.set(true);
        }
    }

    pub(crate) fn set(
        &self,
        document: &Document,
        index: NodeIndex,
        options: Option<Projection>,
    ) -> bool {
        let key = document.store().key_of(index);
        let mut entries = self.entries.borrow_mut();
        let changed = if let Some(options) = options {
            match entries.entry(key) {
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    if entry.get().options == options {
                        return false;
                    }
                    entry.get_mut().options = options;
                }
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(Entry {
                        options,
                        attached: attached(document, index),
                    });
                }
            }
            true
        } else {
            entries.remove(&key).is_some()
        };
        if changed {
            self.bump();
        }
        changed
    }

    pub(crate) fn revision(&self, document: &RefCell<Document>) -> u64 {
        self.sync_attachments(document);
        self.revision.get()
    }

    pub(crate) fn snapshot(&self, document: &RefCell<Document>) -> Vec<(NodeKey, Projection)> {
        self.sync_attachments(document);
        let mut attached: Vec<_> = self
            .entries
            .borrow()
            .iter()
            .filter(|(_, entry)| entry.attached)
            .map(|(&key, entry)| (key, entry.options.clone()))
            .collect();
        attached.sort_unstable_by_key(|(key, _)| *key);
        attached
    }

    pub(crate) fn retain_live(&self, document: &Document) {
        let mut entries = self.entries.borrow_mut();
        let before = entries.len();
        entries.retain(|key, _| document.store().index_of(*key).is_some());
        if entries.len() != before {
            self.bump();
        }
    }

    fn sync_attachments(&self, document: &RefCell<Document>) {
        // Do not scan either the DOM or the registrations on ordinary animation frames.
        if !self.topology_dirty.replace(false) {
            return;
        }
        let mut changed = false;
        let document = document.borrow();
        for (&key, entry) in self.entries.borrow_mut().iter_mut() {
            let attached = document
                .store()
                .index_of(key)
                .is_some_and(|index| attached(&document, index));
            changed |= entry.attached != attached;
            entry.attached = attached;
        }
        if changed {
            self.bump();
        }
    }

    fn bump(&self) {
        self.revision.set(self.revision.get().wrapping_add(1));
    }
}

fn attached(document: &Document, mut index: NodeIndex) -> bool {
    // IN_DOCUMENT is a local link bit, including for descendants of a detached root.
    while let Some(parent) = document.store().core(index).parent() {
        if parent == document.document_index() {
            return true;
        }
        index = parent;
    }
    false
}
