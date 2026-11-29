//! The faces an application draws with, and the three seams they reach the frame through.

mod pending;
mod scoped;

use std::sync::Arc;

use zgui_text::{FontData, FontError, FontSource};
use zgui_text_parley::{FontSystem, FontSystemOptions, Rasteriser, Shaper};

use crate::app::fonts::pending::Pending;

pub use crate::app::fonts::pending::system_collections_built;
pub use scoped::FontLease;
pub use zgui_text_parley::{FontFaceInfo, FontFaceStyle, FontFamilyInfo};

/// The faces one application draws with.
///
/// One collection serves every window and all three of the things a frame asks about text —
/// what a face measures, how a paragraph is shaped, and what a glyph looks like as pixels — so
/// that a face registered once is visible to all of them and a metric answered once is not
/// answered again.
///
/// ```
/// use zgui::app::Fonts;
///
/// // The faces installed on this machine, plus whatever the application registers itself.
/// let fonts = Fonts::system();
/// assert!(fonts.register(std::sync::Arc::new(*b"not a font"), None).is_err());
/// ```
///
/// # Threads and lifetime
///
/// A `Fonts` is a handle. Cloning one costs a reference count, and every clone names the same
/// collection, so a clone kept by an application and the one the frame uses stay in step.
///
/// [`metrics`](Self::metrics), [`shaper`](Self::shaper) and [`raster`](Self::raster) may be called
/// on the UI thread at any time once the application is built — from a component's body, from an
/// event handler, from an effect. The first call blocks until the machine's faces have been
/// enumerated; later calls do not. Each [`shaper`](Self::shaper) call builds a fresh shaper with
/// its own scratch space, which is why one is not shared between threads: hold it where the text
/// it shapes is, and hold it rather than rebuilding it, because that scratch is what makes the
/// second line in one style cheap.
///
/// An application reaches these from a component through the context this type is provided in:
///
/// ```no_run
/// use zgui::prelude::*;
/// use zgui::app::Fonts;
///
/// # fn example() {
/// let fonts = use_context::<Fonts>().expect("every window has one");
/// let mut shaper = fonts.shaper();
/// # }
/// ```
///
/// # Face handles
///
/// A [`FaceId`](zgui_text::FaceId) is stable for as long as this `Fonts` lives. A handle is never
/// withdrawn and never reissued, so it is safe to key a cache of shaped runs or rasterised glyphs
/// on one, and registering or dropping a family leaves the handles already issued alone. A
/// *different* `Fonts` numbers its faces from zero again, so a handle must never outlive the
/// collection it came from.
///
/// [`FontError`]: zgui_text::FontError
#[derive(Clone, Debug)]
pub struct Fonts {
    /// The collection, shared with everything built from it, once it exists.
    system: Arc<Pending>,
    uses_system_fonts: bool,
    registrations: scoped::SharedRegistrations,
}

impl Default for Fonts {
    fn default() -> Self {
        Self::system()
    }
}

impl Fonts {
    /// The faces installed on this machine.
    ///
    /// Enumerating them is started here and finished the first time anything asks a question about
    /// a face, so an application that names these faces before it has a window pays for them
    /// alongside opening its graphics device rather than in front of it.
    ///
    /// A browser gives a page no list of installed faces. There this is
    /// [`Fonts::shipped_only`], and the faces come from the page: see `App::mount`.
    pub fn system() -> Self {
        #[cfg(target_arch = "wasm32")]
        {
            Self::shipped_only()
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            Self {
                system: Arc::new(Pending::system()),
                uses_system_fonts: true,
                registrations: Default::default(),
            }
        }
    }

    /// Only the faces the application registers itself.
    ///
    /// What is installed differs between machines, so an application that ships its own faces and
    /// enumerates nothing looks the same everywhere. An application that registers no face at all
    /// this way draws no text at all, which is the honest outcome of asking for exactly that.
    pub fn shipped_only() -> Self {
        Self {
            system: Arc::new(Pending::ready(FontSystem::new(
                FontSystemOptions::registered_only(),
            ))),
            uses_system_fonts: false,
            registrations: Default::default(),
        }
    }

    /// Adds every face in one font file, optionally under a family name of the application's own.
    ///
    /// The name is what `font-family` in a style sheet has to say to reach these faces. With no
    /// name they are reachable under whatever family the file itself declares.
    ///
    /// # Errors
    ///
    /// Returns [`FontError`] when the bytes are not a font file this engine can read.
    pub fn register(&self, data: FontData, family: Option<&str>) -> Result<(), FontError> {
        if let Some(family) = family { return self.register_permanent(data, family); }
        self.system
            .get()
            .register(data.clone(), None)
            .map(|_| {
                self.record_unnamed(data);
            })
    }

    /// What answers the cascade's font-metric questions.
    pub fn metrics(&self) -> Arc<dyn zgui_text::FontMetricsSource> {
        Arc::clone(self.system.get()) as Arc<dyn zgui_text::FontMetricsSource>
    }

    /// A shaper over these faces.
    pub fn shaper(&self) -> Shaper {
        Shaper::new(Arc::clone(self.system.get()))
    }

    /// What turns these faces' glyphs into pixels.
    pub fn raster(&self) -> Arc<dyn zgui_text::GlyphRaster> {
        Arc::new(Rasteriser::new(Arc::clone(self.system.get()))) as Arc<dyn zgui_text::GlyphRaster>
    }

    /// Enumerates all registered and system font families sorted lexicographically by family name.
    pub fn list_families(&self) -> Vec<FontFamilyInfo> {
        self.system.get().list_families()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{FontFaceInfo, FontFaceStyle, Fonts};

    const NOTO_SANS_REGULAR: &[u8] =
        include_bytes!("../../../../../preview/fonts/NotoSans-Regular.ttf");

    #[test]
    fn list_families_sorts_families_and_deduplicates_faces() {
        let fonts = Fonts::shipped_only();
        assert!(fonts.list_families().is_empty());

        let data: zgui_text::FontData = Arc::new(NOTO_SANS_REGULAR);
        fonts
            .register(Arc::clone(&data), Some("Zeta Sans"))
            .expect("register Zeta Sans");
        fonts
            .register(Arc::clone(&data), Some("Alpha Sans"))
            .expect("register Alpha Sans");
        // Duplicate registration under the same family must deduplicate identical face tuples.
        fonts
            .register(data, Some("Alpha Sans"))
            .expect("re-register Alpha Sans");

        let families = fonts.list_families();
        let names: Vec<&str> = families.iter().map(|entry| entry.family.as_str()).collect();
        assert_eq!(names, vec!["Alpha Sans", "Zeta Sans"]);
        assert_eq!(
            families[0].faces,
            vec![FontFaceInfo {
                weight: 400.0,
                style: FontFaceStyle::Normal,
                stretch: 1.0,
            }]
        );
    }
}
