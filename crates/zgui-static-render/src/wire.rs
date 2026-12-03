use std::{borrow::Cow, collections::BTreeMap, fmt, path::PathBuf};

use serde::{Deserialize, Serialize};

pub(crate) const FRAME_LIMIT: usize = 32 * 1024 * 1024;
pub(crate) const MAX_RAW_DIMENSION: i32 = 8192;
pub(crate) const MAX_RASTER_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const MAX_DOCUMENTS: usize = 128;

/// An invalid request, denied resource, layout limit, or offscreen rendering error.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fault {
    /// Machine-readable error code; the diagnostic message may change.
    pub code: Cow<'static, str>,
    /// Human-readable detail about this failure.
    pub message: String,
}

impl Fault {
    pub(crate) fn new(code: impl Into<Cow<'static, str>>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
    pub(crate) fn invalid(message: impl Into<String>) -> Self {
        Self::new("ERR_INVALID_REQUEST", message)
    }
    pub(crate) fn denied(message: impl Into<String>) -> Self {
        Self::new("ERR_RESOURCE_DENIED", message)
    }
    pub(crate) fn limit(message: impl Into<String>) -> Self {
        Self::new("ERR_LIMIT_EXCEEDED", message)
    }
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for Fault {}

pub(crate) type Result<T, E = Fault> = std::result::Result<T, E>;
pub(crate) type Declarations = Vec<(String, String)>;
pub(crate) type Nodes = BTreeMap<String, LayoutMetricsDto>;

/// Width and height, in logical CSS pixels.
#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
pub struct Extent {
    /// Horizontal size.
    pub width: f64,
    /// Vertical size.
    pub height: f64,
}

impl Extent {
    pub(crate) fn validate(self, scale: f32) -> Result<()> {
        for n in [self.width, self.height] {
            if !n.is_finite() || n <= 0.0 || n as f32 <= 0.0 {
                return Err(Fault::invalid(
                    "viewport dimensions must be finite and positive",
                ));
            }
            // Layout stores absolute device coordinates in f32. Keep unit-resolution headroom.
            if n.max(n * f64::from(scale)) > f64::from(1 << 23) {
                return Err(Fault::limit("viewport exceeds the layout coordinate limit"));
            }
        }
        Ok(())
    }
}

/// An axis-aligned rectangle in logical CSS pixels.
#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
pub struct Rect {
    /// Left edge.
    pub x: f64,
    /// Top edge.
    pub y: f64,
    /// Horizontal size.
    pub width: f64,
    /// Vertical size.
    pub height: f64,
}

impl Rect {
    pub(crate) fn from_device(
        rect: zgui_geom::Rect<zgui_geom::DevicePx, zgui_geom::Device>,
        scale: f64,
    ) -> Self {
        Self {
            x: f64::from(rect.origin.x.0) / scale,
            y: f64::from(rect.origin.y.0) / scale,
            width: f64::from(rect.size.width.0) / scale,
            height: f64::from(rect.size.height.0) / scale,
        }
    }
}

/// Insets around a box, in logical CSS pixels.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Edges {
    /// Inset above the box.
    pub top: f64,
    /// Inset at the right.
    pub right: f64,
    /// Inset below the box.
    pub bottom: f64,
    /// Inset at the left.
    pub left: f64,
}

/// The prepared geometry and computed layout state for one addressable node.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct LayoutMetricsDto {
    /// Border-box bounds in document coordinates.
    pub border_box: Rect,
    /// Content-box bounds in document coordinates.
    pub content_box: Rect,
    /// Padding on each side.
    pub padding: Edges,
    /// Border width on each side.
    pub border: Edges,
    /// Margin on each side.
    pub margin: Edges,
    /// Extent of content, including laid-out overflow.
    pub content_size: Extent,
    /// Whether scrollable content overflows horizontally.
    pub scroll_overflow_x: bool,
    /// Whether scrollable content overflows vertically.
    pub scroll_overflow_y: bool,
    /// Whether text is truncated.
    pub text_truncated: bool,
    /// Whether the node is visible.
    pub visible: bool,
    /// Computed CSS `display` value.
    pub display: Cow<'static, str>,
    /// Computed CSS `position` value.
    pub position: Cow<'static, str>,
}

impl LayoutMetricsDto {
    pub(crate) fn from_device(m: zgui_vocab::LayoutMetrics, scale: f64) -> Self {
        let edges = |e: zgui_geom::Edges<zgui_geom::DevicePx>| Edges {
            top: f64::from(e.top.0) / scale,
            right: f64::from(e.right.0) / scale,
            bottom: f64::from(e.bottom.0) / scale,
            left: f64::from(e.left.0) / scale,
        };
        Self {
            border_box: Rect::from_device(m.border_box, scale),
            content_box: Rect::from_device(m.content_box, scale),
            padding: edges(m.padding),
            border: edges(m.border),
            margin: edges(m.margin),
            content_size: Extent {
                width: f64::from(m.content_size.width.0) / scale,
                height: f64::from(m.content_size.height.0) / scale,
            },
            scroll_overflow_x: m.scroll_overflow_x,
            scroll_overflow_y: m.scroll_overflow_y,
            text_truncated: m.text_truncated,
            visible: m.visible,
            display: Cow::Borrowed(m.display),
            position: Cow::Borrowed(m.position),
        }
    }
}

/// Color scheme used by the prepared document's style engine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ColorScheme {
    /// Light color scheme.
    #[default]
    Light,
    /// Dark color scheme.
    Dark,
}

/// Text antialiasing requested when rasterizing the prepared document.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TextAa {
    /// Grayscale antialiasing on any background.
    #[default]
    Grayscale,
    /// RGB subpixel antialiasing when the target is opaque and the backend supports it.
    Subpixel,
}

/// Font discovery policy for a resource set.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FontMode {
    /// Include system fonts and configured font directories.
    Live,
    /// Use only explicit files, or the bundled Noto Sans fonts if none were supplied.
    #[default]
    Hermetic,
}

/// One local font file to register in a resource set.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FontFile {
    /// Path to a regular font file.
    pub path: PathBuf,
    /// Additional family names for the faces in the file.
    #[serde(default)]
    pub aliases: Vec<String>,
}

/// Local font and image access policy for a prepared document.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceConfig {
    /// Selects system discovery or hermetic font loading.
    pub font_mode: FontMode,
    /// Additional directories to search recursively in live mode.
    #[serde(default)]
    pub font_dirs: Vec<PathBuf>,
    /// Explicit files to register in either font mode.
    #[serde(default)]
    pub font_files: Vec<FontFile>,
    /// Canonical absolute directory paths that authorize local `file://` image reads.
    #[serde(default)]
    pub allowed_image_prefixes: Vec<String>,
}

/// A native element supported in a static document tree.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum Tag {
    /// Generic container.
    Box,
    /// Horizontal flex container.
    Row,
    /// Vertical flex container.
    Column,
    /// Scroll container.
    Scroll,
    /// Stacking container.
    Stack,
    /// Read-only text element.
    Text,
    /// Replaced image element.
    Image,
    /// Inline SVG or path element.
    Vector,
    /// Static single-line field.
    Field,
    /// Static multiline editor.
    Editor,
}

impl Tag {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Box => "box",
            Self::Row => "row",
            Self::Column => "column",
            Self::Scroll => "scroll",
            Self::Stack => "stack",
            Self::Text => "text",
            Self::Image => "image",
            Self::Vector => "vector",
            Self::Field => "field",
            Self::Editor => "editor",
        }
    }
}

/// One addressable element of a static document tree.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StaticNode {
    /// Unique, case-sensitive key within the document.
    pub key: String,
    /// Native element kind.
    pub tag: Tag,
    /// Additional string attributes.
    #[serde(default)]
    pub attrs: BTreeMap<String, String>,
    /// CSS classes.
    #[serde(default)]
    pub classes: Vec<String>,
    /// Inline CSS declarations in cascade order.
    #[serde(default)]
    pub style: Vec<(String, String)>,
    /// Literal text content.
    pub text: Option<String>,
    /// Image source, subject to the resource set's image prefixes.
    pub src: Option<String>,
    /// Inline SVG XML for a vector element.
    pub svg: Option<String>,
    /// SVG path data for a vector element.
    pub d: Option<String>,
    /// SVG view box for a vector element.
    pub view_box: Option<String>,
    /// Initial text for a field or editor.
    pub value: Option<String>,
    /// Placeholder attribute for a field or editor.
    pub placeholder: Option<String>,
    /// Whether a field or editor has read-only semantics.
    pub read_only: Option<bool>,
    /// Whether this subtree contains secure content excluded from capture.
    pub secure: Option<bool>,
    /// Child elements in document order.
    #[serde(default)]
    pub children: Vec<StaticNode>,
}

impl StaticNode {
    /// Creates an element with no attributes, declarations, or children.
    pub fn new(key: impl Into<String>, tag: Tag) -> Self {
        Self {
            key: key.into(),
            tag,
            attrs: BTreeMap::new(),
            classes: Vec::new(),
            style: Vec::new(),
            text: None,
            src: None,
            svg: None,
            d: None,
            view_box: None,
            value: None,
            placeholder: None,
            read_only: None,
            secure: None,
            children: Vec::new(),
        }
    }
}

impl fmt::Debug for StaticNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StaticNode")
            .field("key", &self.key)
            .field("tag", &self.tag)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Prepare {
    pub viewport: Extent,
    #[serde(default)]
    pub color_scheme: ColorScheme,
    #[serde(default)]
    pub text_aa: TextAa,
    #[serde(default)]
    pub stylesheets: Vec<String>,
    pub root: StaticNode,
}

#[derive(Debug, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum Delivery {
    PngBytes,
    RawRgbaBase64,
    RasterSocket { ticket: String, raster_key: String },
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Raster {
    pub target_key: String,
    pub scale: f64,
    pub crop: Option<Rect>,
    pub opaque: bool,
    pub delivery: Delivery,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub(crate) enum Op {
    Hello {
        protocol_version: u32,
    },
    ConfigureResources(ResourceConfig),
    ListFonts {
        resource_set_id: Option<String>,
    },
    Prepare {
        logical_key: String,
        resource_set_id: Option<String>,
        #[serde(flatten)]
        spec: Prepare,
    },
    Hit {
        layout_id: String,
        x: f64,
        y: f64,
        input_seq: Option<u64>,
    },
    Raster {
        layout_id: String,
        #[serde(flatten)]
        raster: Raster,
    },
    PreviewConstraints {
        base_layout_id: String,
        gesture_id: String,
        seq: u64,
        viewport: Extent,
        #[serde(default)]
        root_style_patch: Declarations,
        raster: Option<Raster>,
    },
    EndPreview {
        gesture_id: String,
    },
    Release {
        layout_id: String,
    },
}

/// A missing, denied, or undecodable image in a prepared layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MissingAsset<'a> {
    /// Key of the affected image node.
    pub key: &'a str,
    /// Requested source (empty if absent).
    pub src: &'a str,
    /// Diagnostic detail about why the image could not be loaded.
    pub reason: &'a str,
}

impl MissingAsset<'_> {
    /// Copies the diagnostic fields into an owned, deserializable record.
    #[must_use]
    pub fn to_owned_record(&self) -> OwnedMissingAsset {
        OwnedMissingAsset {
            key: self.key.to_owned(),
            src: self.src.to_owned(),
            reason: self.reason.to_owned(),
        }
    }
}

/// Owned diagnostic for a missing, denied, or undecodable image in a prepared layout.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OwnedMissingAsset {
    /// Key of the affected image node.
    pub key: String,
    /// Requested source (empty if absent).
    pub src: String,
    /// Diagnostic detail about why the image could not be loaded.
    pub reason: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RasterResult<'a> {
    pub layout_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raster_key: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ticket: Option<&'a str>,
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub logical_rect: Rect,
    pub scale: f64,
    pub premultiplied: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub png_base64: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_rgba_base64: Option<String>,
}
