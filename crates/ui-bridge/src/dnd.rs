//! Node-scoped drag-and-drop listener registry (`onDragEnter`, `onDragOver`,
//! `onDragLeave`, `onDrop`) owned by [`UiBridge`].
use std::collections::HashMap;

use crate::js::{Function, Global, L, S, Value};
use js_runtime::{JsResult, helpers::throw_type_error, js as engine};
use zgui::view::NodeId;

use crate::registry::Handle;

/// Drag-and-drop event listeners attachable to native DOM nodes via JSX props.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DndEventKind {
    DragEnter,
    DragOver,
    DragLeave,
    Drop,
}

impl DndEventKind {
    const ALL: [Self; 4] = [Self::DragEnter, Self::DragOver, Self::DragLeave, Self::Drop];

    const fn bit(self) -> u8 {
        match self {
            Self::DragEnter => 1 << 0,
            Self::DragOver => 1 << 1,
            Self::DragLeave => 1 << 2,
            Self::Drop => 1 << 3,
        }
    }

    /// Parses a JSX event prop name into a [`DndEventKind`].
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "onDragEnter" => Some(Self::DragEnter),
            "onDragOver" => Some(Self::DragOver),
            "onDragLeave" => Some(Self::DragLeave),
            "onDrop" => Some(Self::Drop),
            _ => None,
        }
    }
}

/// Persistent DnD callbacks keyed by `(NodeId, DndEventKind)` and indexed by owner token.
#[derive(Default)]
pub(crate) struct DndListeners {
    by_node: HashMap<(NodeId, DndEventKind), Global<engine::Function>>,
    by_owner: HashMap<u64, (NodeId, u8)>,
}

impl DndListeners {
    pub(crate) fn set<'js>(
        &mut self,
        ctx: &mut S<'js, '_>,
        owner: Handle,
        native: NodeId,
        kind: DndEventKind,
        value: Value<'js>,
    ) -> JsResult<()> {
        let callback = if value.is_null() || value.is_undefined() {
            None
        } else {
            Some(Function::try_from(value).map_err(|_| {
                throw_type_error(
                    ctx,
                    "native DnD event properties accept only Function, null, or undefined",
                )
            })?)
        };
        let token = owner.token();
        let bit = kind.bit();
        match self.by_owner.entry(token) {
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                let (prev_native, mask) = *entry.get();
                if mask & bit != 0 {
                    self.by_node.remove(&(prev_native, kind));
                }
                if let Some(cb) = callback {
                    debug_assert_eq!(prev_native, native);
                    *entry.get_mut() = (native, mask | bit);
                    self.by_node.insert((native, kind), Global::new(ctx, cb));
                } else {
                    let next_mask = mask & !bit;
                    if next_mask == 0 {
                        entry.remove();
                    } else {
                        entry.get_mut().1 = next_mask;
                    }
                }
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                if let Some(cb) = callback {
                    entry.insert((native, bit));
                    self.by_node.insert((native, kind), Global::new(ctx, cb));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn callback<'js>(
        &self,
        ctx: &mut S<'js, '_>,
        native: NodeId,
        kind: DndEventKind,
    ) -> Option<Function<'js>> {
        self.by_node
            .get(&(native, kind))
            .map(|callback| L::new(ctx, callback))
    }

    pub(crate) fn remove_owner(&mut self, token: u64) {
        let Some((native, mask)) = self.by_owner.remove(&token) else {
            return;
        };
        for kind in DndEventKind::ALL {
            if mask & kind.bit() != 0 {
                self.by_node.remove(&(native, kind));
            }
        }
    }

    pub(crate) fn clear(&mut self) {
        self.by_owner.clear();
        self.by_node.clear();
    }

    pub(crate) fn len(&self) -> usize {
        self.by_node.len()
    }
}

impl Drop for DndListeners {
    fn drop(&mut self) {
        self.clear();
    }
}
