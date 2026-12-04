//! Asynchronous font family enumeration (`listFontFamilies`) backed by the session's [`Fonts`].

use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    rc::Rc,
    sync::{Arc, Mutex, atomic::Ordering},
};

use js_runtime::{
    JsResult, v8,
    v8_helpers::{alloc_string, throw_error, throw_range_error},
};
use zgui::app::{FontFamilyInfo, Fonts};

use super::{
    Work,
    coordinator::{ClockTag, PromiseSlot, SlotSpec},
    install_fn, owner, set_array_index, set_prop,
};
use crate::assets::AssetSource;

const MAX_PENDING_FONT_REQUESTS: usize = 64;

pub(crate) struct FontCompletion {
    pub id: u64,
    pub families: Vec<FontFamilyInfo>,
}

pub(super) struct FontsState {
    fonts: Fonts,
    live_async: bool,
    active: RefCell<HashMap<u64, PromiseSlot>>,
    completions: Arc<Mutex<VecDeque<FontCompletion>>>,
}

impl FontsState {
    pub fn new(fonts: Fonts, assets: &AssetSource) -> Self {
        Self {
            fonts,
            live_async: matches!(assets, AssetSource::Live(_)),
            active: RefCell::new(HashMap::new()),
            completions: Arc::new(Mutex::new(VecDeque::new())),
        }
    }

    pub fn has_completions(&self) -> bool {
        !self
            .completions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    }

    pub fn next_completion(&self) -> Option<FontCompletion> {
        self.completions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop_front()
    }

    pub fn clear(&self) {
        self.active.borrow_mut().clear();
        self.completions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }
}

impl Work {
    pub(super) fn install_fonts<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        services: v8::Local<'s, v8::Object>,
    ) -> JsResult<()> {
        let weak = Rc::downgrade(self);
        install_fn(s, services, "listFontFamilies", move |s, _| {
            Ok(owner(&weak, s)?.start_list_font_families(s)?.into())
        })
    }

    fn start_list_font_families<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        self.require_creation(s)?;
        if self.fonts.active.borrow().len() >= MAX_PENDING_FONT_REQUESTS {
            return Err(throw_range_error(
                s,
                "font enumeration request limit reached",
            ));
        }
        let id = self.id(s)?;
        let clock = if self.fonts.live_async {
            ClockTag::WallClock
        } else {
            ClockTag::Virtual
        };
        let weak = Rc::downgrade(self);
        let spec = SlotSpec::host_request(clock).with_on_cancel(move |_| {
            if let Some(work) = weak.upgrade() {
                work.fonts.active.borrow_mut().remove(&id);
                work.fonts
                    .completions
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .retain(|entry| entry.id != id);
            }
        });
        let (slot, cancelled, request) =
            self.admit_slot_request(s, spec, "font enumeration request cancelled")?;
        self.fonts.active.borrow_mut().insert(id, slot);

        let fonts = self.fonts.fonts.clone();
        let completions = Arc::clone(&self.fonts.completions);
        let wake = Arc::clone(&self.wake);

        if self.fonts.live_async {
            if std::thread::Builder::new()
                .name("zgui-font-list".into())
                .spawn(move || {
                    let result =
                        (!cancelled.load(Ordering::Acquire)).then(|| fonts.list_families());
                    if let Some(families) = result
                        && !cancelled.load(Ordering::Acquire)
                    {
                        completions
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push_back(FontCompletion { id, families });
                        wake();
                    }
                })
                .is_err()
            {
                self.slots.drop_silently(slot, &self.images);
                return Err(throw_error(s, "failed to spawn font enumeration worker"));
            }
        } else {
            // Deterministic preview mode uses shipped in-memory fonts without spawning threads.
            let families = fonts.list_families();
            completions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push_back(FontCompletion { id, families });
            wake();
        }

        Ok(request)
    }

    pub(crate) fn settle_font_completion<'s>(
        &self,
        s: &mut v8::PinScope<'s, '_>,
        completion: FontCompletion,
    ) -> JsResult<()> {
        let Some(slot) = self.fonts.active.borrow_mut().remove(&completion.id) else {
            return Ok(());
        };
        self.resolve_slot_with(s, slot, |s| {
            Ok(build_font_families(s, &completion.families)?.into())
        })?;
        Ok(())
    }
}

fn build_font_families<'s>(
    s: &mut v8::PinScope<'s, '_>,
    entries: &[FontFamilyInfo],
) -> JsResult<v8::Local<'s, v8::Array>> {
    let len =
        i32::try_from(entries.len()).map_err(|_| throw_range_error(s, "too many font families"))?;
    let families = v8::Array::new(s, len);
    for (fam_idx, entry) in (0..).zip(entries) {
        let len = i32::try_from(entry.faces.len())
            .map_err(|_| throw_range_error(s, "too many font faces"))?;
        let faces = v8::Array::new(s, len);
        for (face_idx, face) in (0..).zip(&entry.faces) {
            let face_obj = v8::Object::new(s);
            let weight = v8::Number::new(s, f64::from(face.weight));
            let style = alloc_string(s, face.style.as_css_str())?;
            let stretch = v8::Number::new(s, f64::from(face.stretch));
            set_prop(s, face_obj, "weight", weight.into())?;
            set_prop(s, face_obj, "style", style.into())?;
            set_prop(s, face_obj, "stretch", stretch.into())?;
            set_array_index(s, faces, face_idx, face_obj.into())?;
        }
        let fam_obj = v8::Object::new(s);
        let family = alloc_string(s, &entry.family)?;
        set_prop(s, fam_obj, "family", family.into())?;
        set_prop(s, fam_obj, "faces", faces.into())?;
        set_array_index(s, families, fam_idx, fam_obj.into())?;
    }
    Ok(families)
}
