//! Asynchronous font family enumeration (`listFontFamilies`) backed by the session's [`Fonts`].

use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use rquickjs::{Array, Ctx, Exception, Function, Object, Persistent, Value, function::Func};
use zgui::app::{FontFamilyInfo, Fonts};

use super::{Work, data_property, owner, service_error};
use crate::assets::AssetSource;

const MAX_PENDING_FONT_REQUESTS: usize = 64;

struct PendingFontList {
    resolve: Persistent<Function<'static>>,
    reject: Persistent<Function<'static>>,
    cancelled: Arc<AtomicBool>,
}

pub(crate) struct FontCompletion {
    pub id: u64,
    pub families: Vec<FontFamilyInfo>,
}

pub(super) struct FontsState {
    fonts: Fonts,
    live_async: bool,
    pending: RefCell<HashMap<u64, PendingFontList>>,
    completions: Arc<Mutex<VecDeque<FontCompletion>>>,
    inflight: Arc<AtomicUsize>,
}

impl FontsState {
    pub fn new(fonts: Fonts, assets: &AssetSource) -> Self {
        Self {
            fonts,
            live_async: matches!(assets, AssetSource::Live(_)),
            pending: RefCell::new(HashMap::new()),
            completions: Arc::new(Mutex::new(VecDeque::new())),
            inflight: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub fn pending_count(&self) -> usize {
        self.pending.borrow().len()
    }

    pub fn has_inflight(&self) -> bool {
        self.inflight.load(Ordering::Acquire) != 0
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
        for (_, pending) in self.pending.borrow_mut().drain() {
            pending.cancelled.store(true, Ordering::Release);
        }
        self.completions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }
}

impl Work {
    pub(super) fn install_fonts<'js>(self: &Rc<Self>, services: &Object<'js>) -> rquickjs::Result<()> {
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

    fn start_list_font_families<'js>(self: &Rc<Self>, ctx: &Ctx<'js>) -> rquickjs::Result<Object<'js>> {
        self.require_creation(ctx)?;
        if self.fonts.pending.borrow().len() >= MAX_PENDING_FONT_REQUESTS {
            return Err(Exception::throw_range(
                ctx,
                "font enumeration request limit reached",
            ));
        }
        let id = self.id(ctx)?;
        let (promise, resolve, reject) = ctx.promise()?;
        let cancelled = Arc::new(AtomicBool::new(false));
        self.fonts.pending.borrow_mut().insert(
            id,
            PendingFontList {
                resolve: Persistent::save(ctx, resolve),
                reject: Persistent::save(ctx, reject),
                cancelled: Arc::clone(&cancelled),
            },
        );

        let fonts = self.fonts.fonts.clone();
        let completions = Arc::clone(&self.fonts.completions);
        let wake = Arc::clone(&self.wake);

        if self.fonts.live_async {
            let inflight = Arc::clone(&self.fonts.inflight);
            inflight.fetch_add(1, Ordering::AcqRel);
            if std::thread::Builder::new()
                .name("zgui-font-list".into())
                .spawn(move || {
                    let result = (!cancelled.load(Ordering::Acquire)).then(|| fonts.list_families());
                    if let Some(families) = result
                        && !cancelled.load(Ordering::Acquire)
                    {
                        completions
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push_back(FontCompletion { id, families });
                        wake();
                    }
                    inflight.fetch_sub(1, Ordering::AcqRel);
                })
                .is_err()
            {
                self.fonts.inflight.fetch_sub(1, Ordering::AcqRel);
                self.fonts.pending.borrow_mut().remove(&id);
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

        let weak = Rc::downgrade(self);
        let cancel = Func::from(move |ctx: Ctx<'js>| {
            if let Some(work) = weak.upgrade() {
                work.cancel_font_request(&ctx, id)?;
            }
            Ok::<(), rquickjs::Error>(())
        });
        let request = Object::new(ctx.clone())?;
        request.prop("promise", data_property(promise))?;
        request.prop("cancel", data_property(cancel))?;
        Ok(request)
    }

    fn cancel_font_request<'js>(&self, ctx: &Ctx<'js>, id: u64) -> rquickjs::Result<()> {
        let Some(pending) = self.fonts.pending.borrow_mut().remove(&id) else {
            return Ok(());
        };
        pending.cancelled.store(true, Ordering::Release);
        self.fonts
            .completions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|entry| entry.id != id);
        let error = service_error(ctx, "Cancelled", "font enumeration request cancelled")?;
        pending.reject.restore(ctx)?.call::<_, ()>((error,))
    }

    pub(crate) fn next_font_completion(&self) -> Option<FontCompletion> {
        if self.mode.get() != super::Mode::Mounted {
            return None;
        }
        self.fonts.next_completion()
    }

    pub(crate) fn settle_font_completion<'js>(
        &self,
        ctx: &Ctx<'js>,
        completion: FontCompletion,
    ) -> rquickjs::Result<()> {
        let Some(pending) = self.fonts.pending.borrow_mut().remove(&completion.id) else {
            return Ok(());
        };
        if pending.cancelled.load(Ordering::Acquire) {
            return Ok(());
        }
        let families = Array::new(ctx.clone())?;
        for (fam_idx, entry) in completion.families.iter().enumerate() {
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
            families
                .as_object()
                .prop(fam_idx, data_property(fam_obj))?;
        }
        pending
            .resolve
            .restore(ctx)?
            .call::<_, Value<'js>>((families,))?;
        Ok(())
    }
}
