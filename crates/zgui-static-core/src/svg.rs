//! SVG image parsing and rasterization without external resource resolution.

use resvg::{tiny_skia, usvg};
use std::{
    io,
    sync::{
        Arc, LazyLock, OnceLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
};
use zgui_geom::{Device, Size};
use zgui_image::{DecodeError, Decoded, Limits};

/// Parsed scalable image, kept independent of its eventual device pixel extent.
pub struct SvgImage(usvg::Tree);

impl SvgImage {
    /// Parses SVG-looking data with the same resource restrictions as the host image loader.
    pub fn sniff(
        bytes: &[u8],
        limits: Limits,
        fonts: Option<&SvgFonts>,
    ) -> Option<Result<Self, DecodeError>> {
        svg_tree(bytes, limits, fonts).map(|result| result.map(Self))
    }

    /// Native dimensions rounded to whole pixels for the interactive image loader.
    pub fn rounded_size(&self) -> Size<u32, Device> {
        let size = self.0.size().to_int_size();
        Size::new(size.width(), size.height())
    }

    /// Rasterizes at the given long edge in device pixels.
    pub fn rasterize(&self, long_edge: u32) -> Result<Decoded, DecodeError> {
        rasterize(&self.0, long_edge)
    }
}
/// Maximum decoded byte length of one embedded raster data URI inside an SVG.
const MAX_SVG_EMBEDDED_BYTES: usize = 4 * 1024 * 1024;
/// Maximum number of embedded raster images permitted in a single SVG document.
const MAX_SVG_EMBEDDED_IMAGES: usize = 32;

struct ResolvedSvgFonts {
    db: Arc<usvg::fontdb::Database>,
    default_family: String,
}

struct SvgFontSpec {
    include_system_fonts: bool,
    faces: Vec<(zgui_text::FontData, Vec<String>)>,
}

/// Snapshot of the caller's registered faces, resolved on the first SVG parse.
pub struct SvgFonts {
    spec: SvgFontSpec,
    resolved: OnceLock<ResolvedSvgFonts>,
    #[cfg(test)]
    build_count: AtomicUsize,
}

impl std::fmt::Debug for SvgFonts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SvgFonts")
            .field("include_system_fonts", &self.spec.include_system_fonts)
            .field("face_count", &self.spec.faces.len())
            .field("initialized", &self.resolved.get().is_some())
            .finish()
    }
}

impl SvgFonts {
    /// Uses the supplied faces, optionally including system fonts.
    pub fn new(
        include_system_fonts: bool,
        faces: impl IntoIterator<Item = zgui_text::FontData>,
    ) -> Arc<Self> {
        Self::with_aliases(
            include_system_fonts,
            faces.into_iter().map(|data| (data, &[][..])),
        )
    }

    /// Makes each supplied face reachable by its embedded names and explicit family aliases.
    pub fn with_aliases<'a>(
        include_system_fonts: bool,
        faces: impl IntoIterator<Item = (zgui_text::FontData, &'a [String])>,
    ) -> Arc<Self> {
        let faces = faces
            .into_iter()
            .map(|(data, aliases)| (data, aliases.to_vec()))
            .collect::<Vec<_>>();
        if include_system_fonts && faces.is_empty() {
            static SYSTEM: LazyLock<Arc<SvgFonts>> =
                LazyLock::new(|| Arc::new(SvgFonts::from_spec(true, Vec::new())));
            return Arc::clone(&SYSTEM);
        }
        Arc::new(Self::from_spec(include_system_fonts, faces))
    }

    fn from_spec(include_system_fonts: bool, faces: Vec<(zgui_text::FontData, Vec<String>)>) -> Self {
        Self {
            spec: SvgFontSpec {
                include_system_fonts,
                faces,
            },
            resolved: OnceLock::new(),
            #[cfg(test)]
            build_count: AtomicUsize::new(0),
        }
    }

    fn resolve(&self) -> &ResolvedSvgFonts {
        self.resolved.get_or_init(|| {
            #[cfg(test)]
            self.build_count.fetch_add(1, Ordering::Relaxed);

            let SvgFontSpec {
                include_system_fonts,
                faces,
            } = &self.spec;
            let mut db = if *include_system_fonts {
                let system_db = system_fontdb();
                if faces.is_empty() {
                    return ResolvedSvgFonts {
                        db: Arc::clone(system_db),
                        default_family: system_db
                            .family_name(&usvg::fontdb::Family::SansSerif)
                            .to_owned(),
                    };
                }
                (**system_db).clone()
            } else {
                usvg::fontdb::Database::new()
            };
            for (data, aliases) in faces {
                let ids = db.load_font_source(usvg::fontdb::Source::Binary(Arc::clone(data)));
                if !aliases.is_empty() {
                    for id in ids {
                        let Some(mut face) = db.face(id).cloned() else {
                            continue;
                        };
                        face.families.extend(
                            aliases
                                .iter()
                                .cloned()
                                .map(|alias| (alias, usvg::fontdb::Language::English_UnitedStates)),
                        );
                        db.remove_face(id);
                        db.push_face_info(face);
                    }
                }
            }
            let default_family = ensure_generic_families(&mut db, !include_system_fonts);
            ResolvedSvgFonts {
                db: Arc::new(db),
                default_family,
            }
        })
    }
}

fn system_fontdb() -> &'static Arc<usvg::fontdb::Database> {
    static SYSTEM_DB: OnceLock<Arc<usvg::fontdb::Database>> = OnceLock::new();
    SYSTEM_DB.get_or_init(|| {
        let mut db = usvg::fontdb::Database::new();
        db.load_system_fonts();
        ensure_generic_families(&mut db, false);
        Arc::new(db)
    })
}

fn ensure_generic_families(db: &mut usvg::fontdb::Database, force_assign: bool) -> String {
    use usvg::fontdb::{Family, Query};
    let mut first_any: Option<String> = None;
    let mut sans: Option<String> = None;
    let mut serif: Option<String> = None;
    let mut mono: Option<String> = None;
    for face in db.faces() {
        let Some((family, _)) = face.families.first() else {
            continue;
        };
        if first_any.is_none() {
            first_any = Some(family.clone());
        }
        let lower = family.to_ascii_lowercase();
        if (face.monospaced || lower.contains("mono") || lower.contains("code")) && mono.is_none() {
            mono = Some(family.clone());
        } else if lower.contains("serif") && !lower.contains("sans") && serif.is_none() {
            serif = Some(family.clone());
        } else if sans.is_none() {
            sans = Some(family.clone());
        }
    }
    let fallback_sans = sans
        .or(first_any)
        .unwrap_or_else(|| "sans-serif".to_owned());
    let fallback_serif = serif.unwrap_or_else(|| fallback_sans.clone());
    let fallback_mono = mono.unwrap_or_else(|| fallback_sans.clone());
    let has_family = |db: &usvg::fontdb::Database, family: Family<'_>| {
        db.query(&Query {
            families: &[family],
            ..Query::default()
        })
        .is_some()
    };
    if force_assign || !has_family(db, Family::SansSerif) {
        db.set_sans_serif_family(fallback_sans.clone());
    }
    if force_assign || !has_family(db, Family::Serif) {
        db.set_serif_family(fallback_serif);
    }
    if force_assign || !has_family(db, Family::Monospace) {
        db.set_monospace_family(fallback_mono);
    }
    if force_assign || !has_family(db, Family::Cursive) {
        db.set_cursive_family(fallback_sans.clone());
    }
    if force_assign || !has_family(db, Family::Fantasy) {
        db.set_fantasy_family(fallback_sans.clone());
    }
    let resolved = db.family_name(&Family::SansSerif);
    if resolved.is_empty() {
        fallback_sans
    } else {
        resolved.to_owned()
    }
}

/// Whether the file begins with a plain XML tag after optional BOM and whitespace.
pub fn is_svg_bytes(bytes: &[u8]) -> bool {
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    bytes.iter().find(|byte| !byte.is_ascii_whitespace()) == Some(&b'<')
}

fn svg_tree(
    bytes: &[u8],
    limits: Limits,
    svg_fonts: Option<&SvgFonts>,
) -> Option<Result<usvg::Tree, DecodeError>> {
    is_svg_bytes(bytes).then(|| parse_svg(bytes, limits, svg_fonts))
}

fn parse_svg(
    bytes: &[u8],
    limits: Limits,
    svg_fonts: Option<&SvgFonts>,
) -> Result<usvg::Tree, DecodeError> {
    let text = std::str::from_utf8(bytes).map_err(svg_error)?;
    // usvg's convenience parser enables DTDs and accepts compressed input. Use plain XML instead.
    let document = roxmltree::Document::parse(text).map_err(svg_error)?;
    let refused = AtomicBool::new(false);
    let embedded_count = AtomicUsize::new(0);
    let embedded_pixels = AtomicU64::new(0);
    let mut options = usvg::Options {
        resources_dir: None,
        image_href_resolver: usvg::ImageHrefResolver {
            resolve_string: Box::new(|_, _| {
                refused.store(true, Ordering::Relaxed);
                None
            }),
            // Allow bounded embedded PNG/JPEG/WebP data URIs (used by Linux icon themes for
            // raster shadow/glow layers) while refusing nested SVG and unverified formats.
            resolve_data: Box::new(|mime, data, _| {
                let resolved =
                    resolve_embedded_raster(mime, data, limits, &embedded_count, &embedded_pixels);
                if resolved.is_none() {
                    refused.store(true, Ordering::Relaxed);
                }
                resolved
            }),
        },
        ..usvg::Options::default()
    };
    if let Some(fonts) = svg_fonts {
        let fonts = fonts.resolve();
        options.fontdb = Arc::clone(&fonts.db);
        options.font_family = fonts.default_family.clone();
    }
    let tree = usvg::Tree::from_xmltree(&document, &options).map_err(svg_error)?;
    if refused.load(Ordering::Relaxed) {
        return Err(svg_error(
            "SVG image references (including nested data) are unsupported",
        ));
    }
    Ok(tree)
}

fn resolve_embedded_raster(
    mime: &str,
    data: Arc<Vec<u8>>,
    limits: Limits,
    count: &AtomicUsize,
    total_pixels: &AtomicU64,
) -> Option<usvg::ImageKind> {
    if data.is_empty() || data.len() > MAX_SVG_EMBEDDED_BYTES {
        return None;
    }
    if count.fetch_add(1, Ordering::Relaxed) >= MAX_SVG_EMBEDDED_IMAGES {
        return None;
    }
    let kind = match mime.to_ascii_lowercase().as_str() {
        "image/png" if data.starts_with(b"\x89PNG\r\n\x1a\n") => usvg::ImageKind::PNG(data),
        "image/jpeg" | "image/jpg" if data.starts_with(&[0xff, 0xd8, 0xff]) => {
            usvg::ImageKind::JPEG(data)
        }
        "image/webp" if data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" => {
            usvg::ImageKind::WEBP(data)
        }
        _ => return None,
    };
    let raw = match &kind {
        usvg::ImageKind::PNG(bytes)
        | usvg::ImageKind::JPEG(bytes)
        | usvg::ImageKind::WEBP(bytes) => bytes.as_slice(),
        _ => return None,
    };
    let probed = zgui_image::probe(raw).ok()?;
    if probed.width == 0
        || probed.height == 0
        || probed.width > limits.max_dimension
        || probed.height > limits.max_dimension
    {
        return None;
    }
    let pixels = u64::from(probed.width).checked_mul(u64::from(probed.height))?;
    let max_total_pixels =
        u64::from(limits.max_dimension).saturating_mul(u64::from(limits.max_dimension));
    let next = total_pixels
        .fetch_add(pixels, Ordering::Relaxed)
        .saturating_add(pixels);
    if next > max_total_pixels {
        return None;
    }
    Some(kind)
}

fn svg_error(error: impl std::fmt::Display) -> DecodeError {
    io::Error::new(io::ErrorKind::InvalidData, format!("invalid SVG: {error}")).into()
}

fn rasterize(tree: &usvg::Tree, long_edge: u32) -> Result<Decoded, DecodeError> {
    let native = tree.size();
    let native_long = native.width().max(native.height());
    if !native.width().is_finite()
        || !native.height().is_finite()
        || native.width() <= 0.0
        || native.height() <= 0.0
        || !native_long.is_finite()
        || native_long <= 0.0
    {
        return Err(DecodeError::Empty);
    }
    let max_px = long_edge.max(1) as f32;
    let scale = max_px / native_long;
    let width = (native.width() * scale).round().clamp(1.0, max_px) as u32;
    let height = (native.height() * scale).round().clamp(1.0, max_px) as u32;
    let scale_x = width as f32 / native.width();
    let scale_y = height as f32 / native.height();
    let mut pixmap = tiny_skia::Pixmap::new(width, height)
        .ok_or_else(|| svg_error("could not allocate raster surface"))?;
    resvg::render(
        tree,
        tiny_skia::Transform::from_scale(scale_x, scale_y),
        &mut pixmap.as_mut(),
    );
    // tiny-skia already produces tightly packed, premultiplied RGBA.
    Ok(Decoded {
        size: Size::new(width, height),
        texels: Arc::new(pixmap.take()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::Barrier, thread};

    fn noto_sans() -> zgui_text::FontData {
        Arc::new(include_bytes!("../../../preview/fonts/NotoSans-Regular.ttf").as_slice())
    }

    fn rasterize_text(fonts: &SvgFonts, family: &str) -> Decoded {
        let svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="120" height="40">
                <text x="10" y="28" font-family="{family}" font-size="22">Hello</text>
            </svg>"#
        );
        SvgImage::sniff(svg.as_bytes(), Limits::default(), Some(fonts))
            .expect("looks like SVG")
            .expect("valid SVG")
            .rasterize(120)
            .expect("rasterized SVG text")
    }

    #[test]
    fn non_svg_and_invalid_xml_do_not_initialize_font_databases() {
        let system = SvgFonts::new(true, []);
        assert!(Arc::ptr_eq(&system, &SvgFonts::with_aliases(true, [])));
        let aliases = ["Diagram Sans".to_owned()];
        let custom = SvgFonts::with_aliases(false, [(noto_sans(), aliases.as_slice())]);
        for fonts in [&system, &custom] {
            assert_eq!(fonts.build_count.load(Ordering::Relaxed), 0);
            for bytes in [b"\x89PNG\r\n\x1a\n".as_slice(), b"random bytes"] {
                assert!(SvgImage::sniff(bytes, Limits::default(), Some(fonts)).is_none());
            }
            assert!(matches!(
                SvgImage::sniff(b"<svg", Limits::default(), Some(fonts)),
                Some(Err(_))
            ));
            assert_eq!(fonts.build_count.load(Ordering::Relaxed), 0);
        }
    }

    #[test]
    fn concurrent_text_parses_initialize_one_font_database() {
        const THREADS: usize = 8;
        let fonts = SvgFonts::new(false, [noto_sans()]);
        assert_eq!(fonts.build_count.load(Ordering::Relaxed), 0);
        let start = Barrier::new(THREADS);
        thread::scope(|scope| {
            for _ in 0..THREADS {
                scope.spawn(|| {
                    start.wait();
                    let image = rasterize_text(&fonts, "sans-serif");
                    assert!(image.texels.as_chunks::<4>().0.iter().any(|pixel| pixel[3] == 255));
                });
            }
        });
        assert_eq!(fonts.build_count.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn snapshotted_face_and_alias_render_the_embedded_family_glyphs() {
        use usvg::fontdb::{Family, Query};

        let expected = rasterize_text(&SvgFonts::new(false, [noto_sans()]), "Noto Sans");
        let fonts = {
            let aliases = ["Diagram Sans".to_owned()];
            SvgFonts::with_aliases(false, [(noto_sans(), aliases.as_slice())])
        };
        let actual = rasterize_text(&fonts, "Diagram Sans");
        let db = &fonts.resolved.get().expect("SVG parsed").db;
        let embedded = db
            .query(&Query {
                families: &[Family::Name("Noto Sans")],
                ..Query::default()
            })
            .expect("embedded family is available");
        assert_eq!(
            db.query(&Query {
                families: &[Family::Name("Diagram Sans")],
                ..Query::default()
            }),
            Some(embedded)
        );
        assert!(expected.texels.as_chunks::<4>().0.iter().any(|pixel| pixel[3] == 255));
        assert_eq!(actual.texels, expected.texels);
    }
}
