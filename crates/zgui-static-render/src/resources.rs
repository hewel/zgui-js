use std::{
    borrow::Cow,
    cell::RefCell,
    collections::{BTreeSet, HashMap},
    fmt, fs, io,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zgui_image::{Decoded, Limits};
use zgui_static_core::{
    files::{FilePrefixes, denied_file_uri},
    svg::{SvgFonts, SvgImage},
};
use zgui_text::{FontData, FontSource};
use zgui_text_parley::{FontSystem, FontSystemOptions, Rasteriser};

use crate::wire::{Fault, FontMode, ResourceConfig, Result, StaticNode, Tag};

// An atlas pads its tiles; leave two texels so the maximum decode fits an 8192px texture.
const IMAGE_LIMITS: Limits = Limits {
    max_dimension: 8190,
};
const LATIN: &[u8] = include_bytes!("../../../preview/fonts/NotoSans-Regular.ttf");
const CJK: &[u8] = include_bytes!("../../../preview/fonts/NotoSansCJKsc-Regular.otf");

/// One available font family and its observed faces.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct FontFamily {
    /// Family name used in a CSS font stack.
    pub name: String,
    /// Available faces in this family.
    pub faces: Vec<FontFace>,
}

impl Serialize for FontFamily {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut fields = serializer.serialize_struct("Family", 3)?;
        fields.serialize_field("name", &self.name)?;
        fields.serialize_field("family", &self.name)?;
        fields.serialize_field("faces", &self.faces)?;
        fields.end()
    }
}

impl<'de> Deserialize<'de> for FontFamily {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Wire {
            name: Option<String>,
            family: Option<String>,
            #[serde(default)]
            faces: Vec<FontFace>,
        }
        let wire = Wire::deserialize(deserializer)?;
        let name = wire
            .name
            .or(wire.family)
            .ok_or_else(|| serde::de::Error::missing_field("name"))?;
        Ok(Self {
            name,
            faces: wire.faces,
        })
    }
}

/// CSS matching properties of an available font face.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct FontFace {
    /// CSS `font-weight` value.
    pub weight: f32,
    /// CSS `font-style` name.
    pub style: Cow<'static, str>,
    /// Width multiplier, with `1.0` denoting normal width.
    pub stretch: f32,
}

/// Reusable fonts and local image access policy for preparing static documents.
#[derive(Clone)]
pub struct ResourceSet(Rc<Resources>);

impl ResourceSet {
    /// Loads and registers the configured fonts without opening a graphics device.
    ///
    /// # Errors
    /// Returns a fault if a configured font file or live font directory cannot be loaded.
    pub fn load(config: ResourceConfig) -> Result<Self> {
        Resources::load(config).map(|resources| Self(Rc::new(resources)))
    }

    /// The loaded font families in name order.
    pub fn font_families(&self) -> &[FontFamily] {
        &self.0.families
    }

    /// Fingerprint of the registered font inputs and, in live mode, the observed inventory.
    pub fn font_fingerprint(&self) -> &str {
        &self.0.fingerprint
    }

    pub(crate) fn inner(&self) -> &Resources {
        &self.0
    }
}

impl fmt::Debug for ResourceSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResourceSet")
            .field("font_fingerprint", &self.font_fingerprint())
            .finish_non_exhaustive()
    }
}

pub(crate) struct Resources {
    pub fonts: Arc<FontSystem>,
    pub raster: Rasteriser,
    families: Vec<FontFamily>,
    fingerprint: String,
    svg_fonts: Arc<SvgFonts>,
    image_prefixes: Vec<(String, FilePrefixes)>,
    previous_images: RefCell<Arc<Images>>,
}

impl Resources {
    pub fn load(config: ResourceConfig) -> Result<Self> {
        let live = matches!(config.font_mode, FontMode::Live);
        // Hermetic searches are restricted to the files explicitly registered in this request.
        let fonts = Arc::new(FontSystem::new(if live {
            FontSystemOptions::with_system_fonts()
        } else {
            FontSystemOptions::registered_only()
        }));
        let mut directories = BTreeSet::new();
        if live {
            for dir in &config.font_dirs {
                collect_fonts(dir, &mut directories)
                    .map_err(|e| Fault::denied(format!("font directory {}: {e}", dir.display())))?;
            }
        }
        let mut files = Vec::new();
        let mut fingerprint = Sha256::new();
        fingerprint.update([u8::from(live)]);
        for path in &directories {
            let data = read_font(path)?;
            register(&fonts, &mut fingerprint, &data, &[])?;
            files.push((data, &[][..]));
        }
        for file in &config.font_files {
            let data = read_font(&file.path)?;
            register(&fonts, &mut fingerprint, &data, &file.aliases)?;
            files.push((data, file.aliases.as_slice()));
        }
        if !live && files.is_empty() {
            for bytes in [LATIN, CJK] {
                let data: FontData = Arc::new(bytes);
                register(&fonts, &mut fingerprint, &data, &[])?;
                files.push((data, &[][..]));
            }
        }
        let families: Vec<_> = fonts
            .list_families()
            .into_iter()
            .map(|item| FontFamily {
                name: item.family,
                faces: item
                    .faces
                    .into_iter()
                    .map(|face| FontFace {
                        weight: face.weight,
                        style: Cow::Borrowed(face.style.as_css_str()),
                        stretch: face.stretch,
                    })
                    .collect(),
            })
            .collect();
        if live {
            // Explicit faces are hashed by content; include the observed system inventory in live mode.
            for f in &families {
                hash_bytes(&mut fingerprint, f.name.as_bytes());
                for face in &f.faces {
                    fingerprint.update(face.weight.to_le_bytes());
                    fingerprint.update(face.stretch.to_le_bytes());
                    hash_bytes(&mut fingerprint, face.style.as_bytes());
                }
            }
        }
        let svg_fonts = SvgFonts::with_aliases(live, files);
        let raster = Rasteriser::new(Arc::clone(&fonts));
        Ok(Self {
            fonts,
            raster,
            families,
            svg_fonts,
            fingerprint: format!("{:x}", fingerprint.finalize()),
            image_prefixes: config
                .allowed_image_prefixes
                .into_iter()
                .map(|prefix| {
                    let grant = FilePrefixes::new(std::slice::from_ref(&prefix));
                    (prefix, grant)
                })
                .collect(),
            previous_images: RefCell::default(),
        })
    }

    pub fn load_images(&self, root: &StaticNode) -> Arc<Images> {
        let mut images = HashMap::new();
        let mut pending = vec![root];
        while let Some(node) = pending.pop() {
            pending.extend(&node.children);
            if node.tag == Tag::Image
                && let Some(src) = node.src.as_ref().or_else(|| node.attrs.get("src"))
                && !images.contains_key(src)
            {
                images.insert(src.clone(), self.load_image(src));
            }
        }
        // Retain a single working set, not every file ever used by a long-running daemon.
        let images = Arc::new(images);
        self.previous_images.replace(Arc::clone(&images));
        images
    }

    fn load_image(&self, src: &str) -> std::result::Result<Arc<Image>, String> {
        let (prefix, _) = self
            .image_prefixes
            .iter()
            .filter(|(_, grant)| grant.permits(src))
            .min_by_key(|(prefix, _)| prefix.len())
            .ok_or_else(|| denied_file_uri(src).to_string())?;
        let (file, revision) = open_image(prefix, src).map_err(|err| err.to_string())?;
        if let Some(Ok(image)) = self.previous_images.borrow().get(src)
            && image.revision == revision
        {
            return Ok(Arc::clone(image));
        }
        let bytes = read_image(file, revision.len).map_err(|err| err.to_string())?;
        let data = self.decode_image(bytes)?;
        // The atlas reserves the top two handle bits. Never wrap into an existing revision.
        static NEXT: AtomicU32 = AtomicU32::new(1);
        let handle = NEXT
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < 1 << 30).then_some(n + 1)
            })
            .map_err(|_| "image handle space exhausted")?;
        Ok(Arc::new(Image {
            handle: u64::from(handle),
            revision,
            data,
        }))
    }

    fn decode_image(&self, bytes: Vec<u8>) -> std::result::Result<ImageData, String> {
        if let Some(svg) = SvgImage::sniff(&bytes, IMAGE_LIMITS, Some(&self.svg_fonts)) {
            return svg
                .map(|svg| ImageData::Svg(Box::new(svg)))
                .map_err(|err| err.to_string());
        }
        // Decode during preparation so corrupt data cannot publish a speculative natural size.
        let natural = zgui_image::probe(&bytes).map_err(|err| err.to_string())?;
        let validation_edge = zgui_static_core::image_decode_class(
            1,
            Some(natural.width.max(natural.height)),
            false,
            IMAGE_LIMITS.max_dimension,
        );
        let decoded = zgui_image::decode_scaled(&bytes, validation_edge, IMAGE_LIMITS)
            .map_err(|err| err.to_string())?;
        // Small images already hold the largest variant; they never need their encoded bytes again.
        let encoded = (validation_edge < natural.width.max(natural.height)).then_some(bytes);
        Ok(ImageData::Raster {
            decoded,
            encoded,
            natural,
            validation_edge,
        })
    }
}

fn hash_bytes(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

fn register(
    fonts: &FontSystem,
    hash: &mut Sha256,
    bytes: &FontData,
    aliases: &[String],
) -> Result<()> {
    let err = |e: zgui_text::FontError| Fault::denied(format!("font registration: {e}"));
    fonts.register(Arc::clone(bytes), None).map_err(err)?;
    hash_bytes(hash, bytes.as_ref().as_ref());
    hash.update((aliases.len() as u64).to_le_bytes());
    for alias in aliases {
        fonts
            .register(Arc::clone(bytes), Some(zgui_interned::Ident::new(alias)))
            .map_err(err)?;
        hash_bytes(hash, alias.as_bytes());
    }
    Ok(())
}

fn read_font(path: &Path) -> Result<FontData> {
    let denied = |e| Fault::denied(format!("font {}: {e}", path.display()));
    if !fs::metadata(path).map_err(denied)?.is_file() {
        return Err(Fault::denied(format!(
            "font {} is not a regular file",
            path.display()
        )));
    }
    Ok(Arc::new(fs::read(path).map_err(denied)?))
}

fn collect_fonts(dir: &Path, paths: &mut BTreeSet<PathBuf>) -> io::Result<()> {
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            let path = entry.path();
            if kind.is_dir() {
                pending.push(path);
            } else if kind.is_file()
                && path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|ext| {
                        ["ttf", "otf", "ttc", "otc"]
                            .into_iter()
                            .any(|kind| ext.eq_ignore_ascii_case(kind))
                    })
            {
                paths.insert(path);
            }
        }
    }
    Ok(())
}

pub(crate) type Images = HashMap<String, std::result::Result<Arc<Image>, String>>;

#[derive(PartialEq)]
struct Revision {
    device: u64,
    inode: u64,
    len: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

// FilePrefixes validates the URI and the grant, but read() does not expose the inode.
// Resolve with the same confinement before every cache lookup, and on a miss read only
// that descriptor: stat(path) followed by read(path) would race symlink replacement.
#[cfg(target_os = "linux")]
fn open_image(prefix: &str, src: &str) -> io::Result<(fs::File, Revision)> {
    use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, openat2};
    use std::os::{fd::AsRawFd, unix::fs::MetadataExt};

    let path = &src["file://".len()..];
    let mut decoded = Vec::new();
    let path = if path.contains('%') {
        let mut rest = path.as_bytes();
        while let Some((&byte, tail)) = rest.split_first() {
            rest = tail;
            if byte == b'%' {
                let (hex, tail) = rest.split_at(2);
                let hex = std::str::from_utf8(hex).map_err(|_| denied_file_uri(src))?;
                decoded.push(u8::from_str_radix(hex, 16).map_err(|_| denied_file_uri(src))?);
                rest = tail;
            } else {
                decoded.push(byte);
            }
        }
        std::str::from_utf8(&decoded).map_err(|_| denied_file_uri(src))?
    } else {
        path
    };
    let flags = OFlags::PATH | OFlags::CLOEXEC;
    let dir = openat2(
        CWD,
        prefix,
        flags | OFlags::DIRECTORY,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )?;
    let relative = path[prefix.len()..].trim_start_matches('/');
    let fd = openat2(
        dir,
        relative,
        flags,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_MAGICLINKS,
    )?;
    let source = fs::File::from(fd);
    let meta = source.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "image source is not a regular file",
        ));
    }
    let file = fs::File::open(format!("/proc/self/fd/{}", source.as_raw_fd()))?;
    Ok((
        file,
        Revision {
            device: meta.dev(),
            inode: meta.ino(),
            len: meta.len(),
            modified: (meta.mtime(), meta.mtime_nsec()),
            changed: (meta.ctime(), meta.ctime_nsec()),
        },
    ))
}

#[cfg(not(target_os = "linux"))]
fn open_image(_: &str, src: &str) -> io::Result<(fs::File, Revision)> {
    Err(denied_file_uri(src))
}

fn read_image(file: fs::File, len: u64) -> io::Result<Vec<u8>> {
    use std::io::Read;
    const MAX: u64 = 64 * 1024 * 1024;
    let too_large = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "image file exceeds the 64 MiB encoded size limit",
        )
    };
    if len > MAX {
        return Err(too_large());
    }
    let mut bytes = Vec::with_capacity(len as usize + 1);
    file.take(MAX + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX {
        return Err(too_large());
    }
    Ok(bytes)
}

pub(crate) struct Image {
    revision: Revision,
    pub handle: u64,
    pub data: ImageData,
}

pub(crate) enum ImageData {
    Raster {
        decoded: Decoded,
        encoded: Option<Vec<u8>>,
        natural: zgui_geom::Size<u32, zgui_geom::Device>,
        validation_edge: u32,
    },
    Svg(Box<SvgImage>),
}

impl ImageData {
    pub fn natural(&self) -> zgui_geom::Size<u32, zgui_geom::Device> {
        match self {
            Self::Raster { natural, .. } => *natural,
            Self::Svg(svg) => svg.rounded_size(),
        }
    }

    pub fn intrinsic(&self) -> zgui_dom::host::replaced::Intrinsic {
        use zgui_dom::host::replaced::Intrinsic;
        use zgui_geom::{CssPx, Size};
        let natural = self.natural();
        let (width, height) = (natural.width as f32, natural.height as f32);
        Intrinsic {
            size: Some(Size::new(CssPx(width), CssPx(height))),
            ratio: Some(width / height),
            baseline: None,
        }
    }
}
