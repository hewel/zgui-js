use zgui_static_render::{
    Extent, Fault, PrepareOptions, PreparedLayout, RasterImage, RasterOptions, Rasterizer, Rect,
    ResourceConfig, ResourceSet, StaticNode,
};

use super::markdown;

const STRIP_HEIGHT: u32 = 1024;
const MAX_STRIP_WIDTH: u32 = 8192;
// Leave half of the host's 128-image, 256 MiB raw socket pool for layout replacement.
const MAX_STRIPS: u32 = 64;
const MAX_PAGE_BYTES: u64 = 128 * 1024 * 1024;

pub(super) struct Viewer {
    document: StaticNode,
    resources: ResourceSet,
    rasterizer: Rasterizer,
    empty: bool,
}

pub(super) struct Page {
    pub(super) layout: PreparedLayout,
    grid: StripGrid,
}

struct StripGrid {
    logical: Extent,
    pixel_width: u32,
    pixel_height: u32,
}

impl Viewer {
    pub(super) fn new(source: &str) -> Result<Self, Fault> {
        Ok(Self {
            document: markdown::document(source),
            resources: ResourceSet::load(ResourceConfig::default())?,
            rasterizer: Rasterizer::new(),
            empty: source.trim().is_empty(),
        })
    }

    pub(super) fn prepare(&self, width: f64, scale: f64) -> Result<Page, String> {
        if f64::from(width as f32 * scale as f32) > f64::from(MAX_STRIP_WIDTH) {
            return Err("page exceeds the 8192-pixel raster width limit".into());
        }
        // The document has natural height, with no viewport-height-dependent styles.
        let mut options = PrepareOptions::new(Extent {
            width,
            height: 720.0,
        });
        options.scale = scale;
        options.stylesheets.push(markdown::CSS.into());
        let layout = PreparedLayout::prepare(self.document.clone(), options, &self.resources)
            .map_err(|error| error.message)?;
        let rect = layout
            .metrics("page")
            .ok_or("page has no layout box")?
            .border_box;
        if rect.x != 0.0 || rect.y != 0.0 {
            return Err("page does not start at the document origin".into());
        }
        let grid = StripGrid::new(
            Extent {
                width: rect.width,
                height: if self.empty { 0.0 } else { rect.height },
            },
            layout.scale(),
        )?;
        Ok(Page { layout, grid })
    }

    pub(super) fn raster_strip(
        &mut self,
        page: &mut Page,
        top: u32,
    ) -> Result<RasterImage, String> {
        let (crop, rows) = page.grid.crop(top, page.layout.scale());
        let image = self
            .rasterizer
            .rasterize(
                &mut page.layout,
                "page",
                RasterOptions {
                    crop: Some(crop),
                    ..Default::default()
                },
            )
            .map_err(|error| error.message)?;
        if image.pixel_x != 0
            || image.pixel_y != top as i32
            || image.pixel_width != page.grid.pixel_width
            || image.pixel_height != rows
        {
            return Err("raster strip did not match the page pixel grid".into());
        }
        Ok(image)
    }
}

impl Page {
    pub(super) fn size(&self) -> Extent {
        self.grid.logical
    }

    pub(super) fn strip_origins(&self) -> impl Iterator<Item = u32> + use<> {
        self.grid.origins()
    }
}

impl StripGrid {
    fn new(logical: Extent, scale: f64) -> Result<Self, String> {
        // Recover the exact f32 device edges before rounding outwards, as a full raster would.
        let width = ((logical.width * scale) as f32).ceil();
        let height = ((logical.height * scale) as f32).ceil();
        if !(1.0..=MAX_STRIP_WIDTH as f32).contains(&width) {
            return Err("page width is outside the 8192-pixel raster limit".into());
        }
        if !(0.0..=(MAX_STRIPS * STRIP_HEIGHT) as f32).contains(&height)
            || width as u64 * height as u64 * 4 > MAX_PAGE_BYTES
        {
            return Err("page exceeds the preview's 64-strip or 128 MiB raster limit".into());
        }
        Ok(Self {
            logical,
            pixel_width: width as u32,
            pixel_height: height as u32,
        })
    }

    fn origins(&self) -> impl Iterator<Item = u32> + use<> {
        (0..self.pixel_height).step_by(STRIP_HEIGHT as usize)
    }

    fn crop(&self, top: u32, scale: f64) -> (Rect, u32) {
        let bottom = (top + STRIP_HEIGHT).min(self.pixel_height);
        // Raster crops round outward. Put logical edges inside their intended edge
        // pixels so conversion at fractional scale never duplicates a boundary row.
        let start = f64::from(top) / scale;
        let y = if top == 0 {
            0.0
        } else {
            // The last strip can begin on a row with only partial page coverage.
            start + (0.25 / scale).min((self.logical.height - start) * 0.5)
        };
        let end = ((f64::from(bottom) - 0.25) / scale).min(self.logical.height);
        (
            Rect {
                x: 0.0,
                y,
                width: ((f64::from(self.pixel_width) - 0.25) / scale).min(self.logical.width),
                height: end - y,
            },
            bottom - top,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tall_fractional_page_strips_cover_every_device_row_once() {
        let scale = f64::from(1.3_f32);
        let device_width = 647.125;
        let device_height = 9216.0625;
        let logical = Extent {
            width: device_width / scale,
            height: device_height / scale,
        };
        let grid =
            StripGrid::new(logical, scale).expect("ordinary-width tall page fits the budget");

        let mut next_row = 0;
        for top in grid.origins() {
            let (crop, rows) = grid.crop(top, scale);
            assert!(crop.height > 0.0 && crop.y + crop.height <= logical.height);
            assert_eq!((crop.width * scale).ceil(), device_width.ceil());
            assert_eq!((crop.y * scale).floor() as u32, next_row);
            next_row = ((crop.y + crop.height) * scale).ceil() as u32;
            assert_eq!(next_row, top + rows);
        }
        assert_eq!(next_row, device_height.ceil() as u32);
    }
}
