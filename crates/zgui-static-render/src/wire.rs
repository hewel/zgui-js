use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub(crate) const FRAME_LIMIT: usize = 32 * 1024 * 1024;
pub(crate) const MAX_RAW_DIMENSION: i32 = 8192;
pub(crate) const MAX_RASTER_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const MAX_DOCUMENTS: usize = 128;

#[derive(Debug, Serialize)]
pub(crate) struct Fault {
    pub code: &'static str,
    pub message: String,
}

impl Fault {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new("ERR_INVALID_REQUEST", message)
    }
    pub fn denied(message: impl Into<String>) -> Self {
        Self::new("ERR_RESOURCE_DENIED", message)
    }
    pub fn limit(message: impl Into<String>) -> Self {
        Self::new("ERR_LIMIT_EXCEEDED", message)
    }
}

pub(crate) type Result<T, E = Fault> = std::result::Result<T, E>;
pub(crate) type Declarations = Vec<(String, String)>;
pub(crate) type Nodes = BTreeMap<String, LayoutMetricsDto>;

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub(crate) struct Extent {
    pub width: f64,
    pub height: f64,
}

impl Extent {
    pub fn validate(self, scale: f32) -> Result<()> {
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

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub(crate) struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    pub fn from_device(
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

#[derive(Debug, Serialize)]
pub(crate) struct Edges {
    top: f64,
    right: f64,
    bottom: f64,
    left: f64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LayoutMetricsDto {
    border_box: Rect,
    content_box: Rect,
    padding: Edges,
    border: Edges,
    margin: Edges,
    content_size: Extent,
    scroll_overflow_x: bool,
    scroll_overflow_y: bool,
    text_truncated: bool,
    visible: bool,
    display: &'static str,
    position: &'static str,
}

impl LayoutMetricsDto {
    pub fn from_device(m: zgui_vocab::LayoutMetrics, scale: f64) -> Self {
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
            display: m.display,
            position: m.position,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ColorScheme {
    #[default]
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) enum TextAa {
    #[default]
    Grayscale,
    Subpixel,
}

#[derive(Clone, Copy, Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) enum FontMode {
    Live,
    #[default]
    Hermetic,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FontFile {
    pub path: PathBuf,
    #[serde(default)]
    pub aliases: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ResourceConfig {
    pub font_mode: FontMode,
    #[serde(default)]
    pub font_dirs: Vec<PathBuf>,
    #[serde(default)]
    pub font_files: Vec<FontFile>,
    #[serde(default)]
    pub allowed_image_prefixes: Vec<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Tag {
    Box,
    Row,
    Column,
    Scroll,
    Stack,
    Text,
    Image,
    Vector,
    Field,
    Editor,
}

impl Tag {
    pub fn name(self) -> &'static str {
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

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StaticNode {
    pub key: String,
    pub tag: Tag,
    #[serde(default)]
    pub attrs: BTreeMap<String, String>,
    #[serde(default)]
    pub classes: Vec<String>,
    #[serde(default)]
    pub style: Declarations,
    pub text: Option<String>,
    pub src: Option<String>,
    pub svg: Option<String>,
    pub d: Option<String>,
    pub view_box: Option<String>,
    pub value: Option<String>,
    pub placeholder: Option<String>,
    pub read_only: Option<bool>,
    pub secure: Option<bool>,
    #[serde(default)]
    pub children: Vec<StaticNode>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Prepare {
    pub logical_key: String,
    pub resource_set_id: Option<String>,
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
    Prepare(Prepare),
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

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MissingAsset<'a> {
    pub key: &'a str,
    pub src: &'a str,
    pub reason: &'a str,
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
