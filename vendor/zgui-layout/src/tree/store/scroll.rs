//! Which axes of a box reserve a scrollbar gutter, and what holds one reserved.

use zgui_dom::side::BoxKey;

use crate::tree::store::LayoutStore;

impl LayoutStore {
    /// Which axes of one box were decided to scroll.
    pub fn auto_scroll(&self, key: BoxKey) -> (bool, bool) {
        self.state(key)
            .map_or((false, false), |state| state.auto_scroll)
    }

    /// The gutter one box keeps reserved while it is locked, if it is locked.
    pub fn scroll_lock(&self, key: BoxKey) -> Option<(bool, bool)> {
        self.state(key).and_then(|state| state.scroll_lock)
    }

    /// Records which axes of one box were decided to scroll.
    pub(crate) fn set_auto_scroll(&mut self, key: BoxKey, axes: (bool, bool)) {
        if let Some(state) = self.state_opt_mut(key) {
            state.auto_scroll = axes;
            self.touch_engine_style(key);
        }
    }

    /// Records, or clears, one box's held gutter.
    pub(crate) fn set_scroll_lock(&mut self, key: BoxKey, axes: Option<(bool, bool)>) {
        if let Some(state) = self.state_opt_mut(key) {
            state.scroll_lock = axes;
            self.touch_engine_style(key);
        }
    }
}
