use std::{collections::BTreeMap, fmt, io, os::unix::net::UnixStream, sync::Arc};

use serde::{Deserialize, Serialize};

use crate::{
    ColorScheme, Extent, Fault, LayoutMetrics, LogicalPoint, MissingAsset, RasterSocket, Rect,
    ResourceSet, StaticNode, TextAa,
    document::Frame,
    raster::{self, Graphics, RasterRegion},
    raster_socket,
    resources::Images,
    wire::{Prepare, Result},
};

/// Viewport and author styling for a static document.
#[derive(Clone, Debug, PartialEq)]
pub struct PrepareOptions {
    /// Viewport in logical CSS pixels, independent of the eventual raster crop.
    pub viewport: Extent,
    /// Device pixels per logical CSS pixel, fixed for this layout and its raster captures.
    pub scale: f64,
    /// Scheme for CSS media queries and native scrollbar styling.
    pub color_scheme: ColorScheme,
    /// Text antialiasing used when rasterizing this document.
    pub text_aa: TextAa,
    /// CSS author stylesheets, in cascade order.
    pub stylesheets: Vec<String>,
}

impl PrepareOptions {
    /// Uses the given viewport at scale `1.0`, with light mode and grayscale text.
    pub fn new(viewport: Extent) -> Self {
        Self {
            viewport,
            scale: 1.0,
            color_scheme: ColorScheme::default(),
            text_aa: TextAa::default(),
            stylesheets: Vec::new(),
        }
    }
}

/// A static layout with retained image content, line geometry, and hit-test data.
///
/// Preparation does not open a graphics device or create a window. The document is
/// frozen at animation time zero; rasterization does not modify its logical layout.
pub struct PreparedLayout {
    pub(crate) spec: Arc<Prepare>,
    pub(crate) root_style_patch: Arc<[(String, String)]>,
    pub(crate) source: DocumentSource,
    pub(crate) baseline: Frame,
}

impl PreparedLayout {
    /// Prepares a document using the supplied fonts, image policy, viewport, and scale.
    ///
    /// The prepared layout keeps its own reference to the resource set. Missing or
    /// denied images are reported by [`Self::missing_assets`], rather than failing layout.
    ///
    /// # Errors
    /// Returns a fault for an invalid viewport or scale, invalid document content, or denied CSS resources.
    pub fn prepare(
        root: StaticNode,
        options: PrepareOptions,
        resources: &ResourceSet,
    ) -> Result<Self> {
        let spec = Prepare {
            root,
            viewport: options.viewport,
            color_scheme: options.color_scheme,
            text_aa: options.text_aa,
            stylesheets: options.stylesheets,
        };
        Self::prepare_spec(spec, options.scale, || Ok(resources.clone()))
    }

    pub(crate) fn prepare_spec(
        spec: Prepare,
        scale: f64,
        load_resources: impl FnOnce() -> Result<ResourceSet>,
    ) -> Result<Self> {
        let scale = raster::validate_scale(scale)?;
        spec.viewport.validate(scale)?;
        let resources = load_resources()?;
        let images = Arc::new(resources.inner().load_images(&spec.root));
        let source = DocumentSource { resources, images };
        let baseline = source.compose(&spec, spec.viewport, &[], scale)?;
        Ok(Self {
            spec: Arc::new(spec),
            root_style_patch: Arc::from([]),
            source,
            baseline,
        })
    }

    /// Re-lays out this document under a transient viewport and root inline-style override,
    /// reusing the prepared font set and decoded images without touching disk.
    ///
    /// # Errors
    /// Returns a fault for an invalid viewport or invalid CSS declarations in `root_style_patch`.
    pub fn preview_constraints(
        &self,
        viewport: Extent,
        root_style_patch: &[(String, String)],
    ) -> Result<Self> {
        let baseline = self.source.compose(
            &self.spec,
            viewport,
            root_style_patch,
            self.baseline.scale,
        )?;
        Ok(Self {
            spec: Arc::clone(&self.spec),
            root_style_patch: Arc::from(root_style_patch),
            source: self.source.clone(),
            baseline,
        })
    }

    /// The laid-out root size, or the viewport size when the root has no positive box.
    pub fn logical_size(&self) -> Extent {
        let (width, height) = self.baseline.logical_size();
        Extent { width, height }
    }

    /// Effective device pixels per logical CSS pixel, used by both layout and rasterization.
    pub fn scale(&self) -> f64 {
        f64::from(self.baseline.scale)
    }

    /// Prepared metrics for `key`, or `None` if that node has no computed metrics.
    pub fn metrics(&self, key: &str) -> Option<LayoutMetrics> {
        let node = *self.baseline.keys.get(key)?;
        self.baseline
            .metrics(node)
            .map(|metrics| LayoutMetrics::from_device(metrics, self.scale()))
    }

    /// Prepared metrics for every addressable node with computed metrics, keyed by node key.
    #[must_use]
    pub fn all_metrics(&self) -> BTreeMap<String, LayoutMetrics> {
        self.baseline.nodes()
    }

    /// Keys explicitly marked secure or identified as password controls, in key order.
    pub fn secure_keys(&self) -> &[String] {
        &self.baseline.secure_keys
    }

    /// Image sources that could not be loaded during preparation.
    pub fn missing_assets(&self) -> Vec<MissingAsset<'_>> {
        self.baseline.missing_assets(&self.source.images)
    }

    /// Returns the addressable root-to-leaf chain at a logical point, or an empty chain on a miss.
    ///
    /// # Errors
    /// Returns a fault for nonfinite or non-representable coordinates.
    pub fn hit_test(&self, point: LogicalPoint) -> Result<Vec<&str>> {
        self.baseline.hit(point.x, point.y)
    }
}

impl fmt::Debug for PreparedLayout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedLayout")
            .field("viewport", &self.baseline.viewport)
            .field("scale", &self.scale())
            .finish_non_exhaustive()
    }
}

/// Offscreen renderer that reuses its graphics device across captures.
///
/// Constructing this value does not open a graphics device. The first capture
/// that passes geometry, resource-limit, and secure-ink checks opens one on demand.
#[derive(Default)]
pub struct Rasterizer {
    graphics: Graphics,
}

impl Rasterizer {
    /// Creates a renderer without opening a graphics device.
    pub fn new() -> Self {
        Self::default()
    }

    /// Renders a target border box or crop into owned image bytes.
    ///
    /// Rasterization uses the same layout and scale as selection, metrics, and hit testing.
    /// The mutable borrow is for paint scratch state; prepared geometry does not change.
    ///
    /// # Errors
    /// Returns a fault for a missing target box, invalid crop, a capture limit,
    /// secure content in the target or sampled region, or a graphics failure.
    pub fn rasterize(
        &mut self,
        layout: &mut PreparedLayout,
        target_key: &str,
        options: RasterOptions,
    ) -> Result<RasterImage> {
        let target = raster::raster_target(&layout.baseline, target_key, options.crop)?;
        let region = RasterRegion::verify_prepared(&layout.baseline, target)?;
        layout
            .source
            .raster(&mut self.graphics, &mut layout.baseline, region, options)
    }

    /// Renders a target border box or crop at `scale`, reusing the layout's retained fonts
    /// and decoded images without reloading assets from disk.
    ///
    /// When `scale` differs from `layout.scale()`, a transient scaled layout pass is composed
    /// against the same logical viewport and any active root style patch.
    ///
    /// # Errors
    /// Returns a fault for an invalid scale, missing target box, invalid crop, capture limit,
    /// secure content in the target or sampled region, or a graphics failure.
    pub fn rasterize_at_scale(
        &mut self,
        layout: &mut PreparedLayout,
        target_key: &str,
        scale: f64,
        options: RasterOptions,
    ) -> Result<RasterImage> {
        let scale_f32 = raster::validate_scale(scale)?;
        let target = raster::raster_target(&layout.baseline, target_key, options.crop)?;
        let mut scaled;
        let (frame, region) = if scale_f32 == layout.baseline.scale {
            let region = if scale == f64::from(layout.baseline.scale) {
                RasterRegion::verify_prepared(&layout.baseline, target)?
            } else {
                RasterRegion::verify_scaled(&layout.baseline, target, scale)?
            };
            (&mut layout.baseline, region)
        } else {
            scaled = layout.source.compose(
                &layout.spec,
                layout.baseline.viewport,
                &layout.root_style_patch,
                scale_f32,
            )?;
            let region = RasterRegion::verify_scaled(&scaled, target, scale)?;
            (&mut scaled, region)
        };
        layout
            .source
            .raster(&mut self.graphics, frame, region, options)
    }

    /// Renders a target border box or crop at `scale` and streams premultiplied RGBA8 pixels
    /// over `socket` as a `0x04` sealed-`memfd` frame.
    ///
    /// Geometry, capture-limit, and secure-ink checks run before checking socket peer readiness,
    /// and socket peer readiness runs before opening the graphics device.
    ///
    /// # Errors
    /// Returns a fault for an invalid format or scale, missing target box, invalid crop,
    /// capture limit, secure content in the target or sampled region, missing authenticated peer,
    /// or graphics failure.
    #[allow(clippy::too_many_arguments)]
    pub fn rasterize_to_socket(
        &mut self,
        socket: &RasterSocket,
        layout: &mut PreparedLayout,
        target_key: &str,
        scale: f64,
        options: RasterOptions,
        ticket: &str,
        raster_key: &str,
    ) -> Result<RasterReceipt> {
        if options.format != RasterFormat::PremultipliedRgba {
            return Err(Fault::invalid(
                "raster socket delivery requires PremultipliedRgba format",
            ));
        }
        let scale_f32 = raster::validate_scale(scale)?;
        let target = raster::raster_target(&layout.baseline, target_key, options.crop)?;
        let mut scaled;
        let (frame, region) = if scale_f32 == layout.baseline.scale {
            let region = if scale == f64::from(layout.baseline.scale) {
                RasterRegion::verify_prepared(&layout.baseline, target)?
            } else {
                RasterRegion::verify_scaled(&layout.baseline, target, scale)?
            };
            (&mut layout.baseline, region)
        } else {
            scaled = layout.source.compose(
                &layout.spec,
                layout.baseline.viewport,
                &layout.root_style_patch,
                scale_f32,
            )?;
            let region = RasterRegion::verify_scaled(&scaled, target, scale)?;
            (&mut scaled, region)
        };
        let (width, height) = region.dimensions();
        let header = raster_socket::image_frame(ticket, raster_key, width, height)?;
        socket.require_peer()?;
        let image = layout
            .source
            .raster(&mut self.graphics, frame, region, options)?;
        let RasterPixels::PremultipliedRgba(pixels) = &image.pixels else {
            unreachable!("validated PremultipliedRgba format")
        };
        socket.send(&header, pixels)?;
        Ok(RasterReceipt {
            pixel_x: image.pixel_x,
            pixel_y: image.pixel_y,
            pixel_width: image.pixel_width,
            pixel_height: image.pixel_height,
            logical_rect: image.logical_rect,
            scale: image.scale,
        })
    }
}

/// Geometry metadata for an offscreen capture streamed over a [`RasterSocket`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct RasterReceipt {
    /// Left edge of the delivered pixels in device document coordinates.
    pub pixel_x: i32,
    /// Top edge of the delivered pixels in device document coordinates.
    pub pixel_y: i32,
    /// Width in physical pixels.
    pub pixel_width: u32,
    /// Height in physical pixels.
    pub pixel_height: u32,
    /// Requested rectangle in logical document coordinates, before rounding to physical pixels.
    pub logical_rect: Rect,
    /// The device pixels per logical CSS pixel used to cover the requested rectangle.
    pub scale: f64,
}

impl fmt::Debug for Rasterizer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Rasterizer").finish_non_exhaustive()
    }
}

/// Requested byte representation for a raster capture.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RasterFormat {
    /// Tightly packed premultiplied sRGB RGBA8 pixels.
    #[default]
    PremultipliedRgba,
    /// An RGBA8 PNG with straight alpha.
    Png,
}

/// Clearing policy for the offscreen raster background.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RasterBackground {
    /// Clears to transparent black; text uses grayscale antialiasing.
    #[default]
    Transparent,
    /// Clears to opaque black; permits subpixel antialiasing when requested and supported.
    Opaque,
}

/// Options for capturing a prepared node.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RasterOptions {
    /// Optional crop relative to the target's border-box origin, in logical CSS pixels.
    pub crop: Option<Rect>,
    /// The offscreen background.
    pub background: RasterBackground,
    /// The returned image byte representation.
    pub format: RasterFormat,
}

/// Owned raster bytes, without a transport envelope or Base64 encoding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RasterPixels {
    /// Tightly packed, top-to-bottom premultiplied sRGB RGBA8 pixels.
    PremultipliedRgba(Vec<u8>),
    /// Encoded RGBA8 PNG bytes with straight alpha.
    Png(Vec<u8>),
}

/// Image bytes and geometry for a successful offscreen capture.
///
/// To place a logical selection rectangle in this image, multiply its coordinates by
/// [`Self::scale`] and subtract the image's device-pixel origin.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct RasterImage {
    /// Left edge of the returned pixels in device document coordinates.
    pub pixel_x: i32,
    /// Top edge of the returned pixels in device document coordinates.
    pub pixel_y: i32,
    /// Width in physical pixels.
    pub pixel_width: u32,
    /// Height in physical pixels.
    pub pixel_height: u32,
    /// Requested rectangle in logical document coordinates, before rounding to physical pixels.
    pub logical_rect: Rect,
    /// The device pixels per logical CSS pixel used to cover the requested rectangle.
    pub scale: f64,
    /// Image bytes in the requested format.
    pub pixels: RasterPixels,
}

impl RasterImage {
    /// Sends premultiplied pixels as a length-framed Unix socket image with a sealed descriptor.
    ///
    /// The stream must use the host's raw-image framing. Writes on that stream must
    /// be serialized by the caller.
    ///
    /// # Errors
    /// Returns an error for non-raw or invalid image data, invalid metadata, or an I/O failure.
    /// On a failed write the stream may contain a partial frame and should be closed.
    pub fn send_raw(&self, stream: &UnixStream, ticket: &str, raster_key: &str) -> io::Result<()> {
        let RasterPixels::PremultipliedRgba(pixels) = &self.pixels else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected raw RGBA",
            ));
        };
        let frame =
            raster_socket::image_frame(ticket, raster_key, self.pixel_width, self.pixel_height)
                .map_err(|fault| io::Error::new(io::ErrorKind::InvalidInput, fault))?;
        if pixels.len() != self.pixel_width as usize * self.pixel_height as usize * 4 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid raw RGBA length",
            ));
        }
        let file = raster_socket::sealed_pixels(pixels)?;
        raster_socket::send_frame(stream, &frame, &file)
    }
}

#[derive(Clone)]
pub(crate) struct DocumentSource {
    resources: ResourceSet,
    images: Arc<Images>,
}

impl DocumentSource {
    pub(crate) fn compose(
        &self,
        spec: &Prepare,
        viewport: Extent,
        patch: &[(String, String)],
        scale: f32,
    ) -> Result<Frame> {
        Frame::build(
            spec,
            self.resources.inner(),
            &self.images,
            viewport,
            patch,
            scale,
        )
    }

    pub(crate) fn raster(
        &self,
        graphics: &mut Graphics,
        frame: &mut Frame,
        region: RasterRegion,
        options: RasterOptions,
    ) -> Result<RasterImage> {
        graphics.raster(frame, self.resources.inner(), &self.images, region, options)
    }
}
