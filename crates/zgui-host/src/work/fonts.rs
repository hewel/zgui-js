//! Asynchronous font family enumeration (`listFontFamilies`) backed by the session's [`Fonts`].

use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    rc::Rc,
    sync::{Arc, Mutex, atomic::Ordering},
};

use rquickjs::{Array, Ctx, Exception, Object, Value, function::Func};
use zgui::app::{FontFamilyInfo, Fonts};

use super::{
    Work,
    coordinator::{ClockTag, PromiseSlot, SlotSpec},
    data_property, owner,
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
    pub(super) fn install_fonts<'js>(
        self: &Rc<Self>,
        services: &Object<'js>,
    ) -> rquickjs::Result<()> {
        let weak = Rc::downgrade(self);
        services.prop(
            "listFontFamilies",
            data_property(Func::from(move |ctx: Ctx<'js>| {
                let work = owner(&weak, &ctx)?;
                work.start_list_font_families(&ctx)
            })),
        )?;
        Ok(())
    }

    fn start_list_font_families<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
    ) -> rquickjs::Result<Object<'js>> {
        self.require_creation(ctx)?;
        if self.fonts.active.borrow().len() >= MAX_PENDING_FONT_REQUESTS {
            return Err(Exception::throw_range(
                ctx,
                "font enumeration request limit reached",
            ));
        }
        let id = self.id(ctx)?;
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
            self.admit_slot_request(ctx, spec, "font enumeration request cancelled")?;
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
                return Err(Exception::throw_internal(
                    ctx,
                    "failed to spawn font enumeration worker",
                ));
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

    pub(crate) fn settle_font_completion<'js>(
        &self,
        ctx: &Ctx<'js>,
        completion: FontCompletion,
    ) -> rquickjs::Result<()> {
        let Some(slot) = self.fonts.active.borrow_mut().remove(&completion.id) else {
            return Ok(());
        };
        self.resolve_slot_with(ctx, slot, |ctx| {
            build_font_families(ctx, &completion.families)
        })?;
        Ok(())
    }
}

fn build_font_families<'js>(
    ctx: &Ctx<'js>,
    entries: &[FontFamilyInfo],
) -> rquickjs::Result<Value<'js>> {
    let families = Array::new(ctx.clone())?;
    for (fam_idx, entry) in entries.iter().enumerate() {
        let fam_idx = u32::try_from(fam_idx)
            .map_err(|_| Exception::throw_range(ctx, "too many font families"))?;
        let faces = Array::new(ctx.clone())?;
        for (face_idx, face) in entry.faces.iter().enumerate() {
            let face_idx = u32::try_from(face_idx)
                .map_err(|_| Exception::throw_range(ctx, "too many font faces"))?;
            let face_obj = Object::new(ctx.clone())?;
            face_obj.prop("weight", data_property(f64::from(face.weight)))?;
            face_obj.prop("style", data_property(face.style.as_css_str()))?;
            face_obj.prop("stretch", data_property(f64::from(face.stretch)))?;
            faces.as_object().prop(face_idx, data_property(face_obj))?;
        }
        let fam_obj = Object::new(ctx.clone())?;
        fam_obj.prop("family", data_property(entry.family.as_str()))?;
        fam_obj.prop("faces", data_property(faces))?;
        families.as_object().prop(fam_idx, data_property(fam_obj))?;
    }
    Ok(families.into_value())
}
