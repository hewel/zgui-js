use zgui_render_wgpu::Pixels;

use crate::preview::Error;

pub(crate) use crate::offscreen_capture::{
    CaptureState, PresentedPixels, round_ratio_to_byte, straight_channel,
};

/// Preview wrapper around [`crate::offscreen_capture::CaptureHandle`] mapping errors to `E_CAPTURE`.
#[derive(Clone, Default)]
pub struct CaptureHandle(pub(crate) crate::offscreen_capture::CaptureHandle);

impl CaptureHandle {
    pub fn retire(&self) {
        self.0.retire();
    }

    pub fn request(&self) {
        self.0.request();
    }

    pub fn take(&self) -> Option<PresentedPixels> {
        self.0.take()
    }

    pub fn last_outcome(&self) -> Option<zgui::render::FrameOutcome> {
        self.0.last_outcome()
    }

    pub fn metadata(&self) -> serde_json::Value {
        self.0.metadata()
    }

    pub fn state(&self) -> CaptureState {
        self.0.state()
    }

    pub fn read_current(
        &self,
        renderer: &dyn zgui::render::Renderer,
    ) -> Result<PresentedPixels, Error> {
        self.0.read_current(renderer).map_err(capture_error)
    }
}

pub fn renderer_factory(
    mut handle: impl FnMut(zgui::platform::SurfaceId) -> CaptureHandle + 'static,
) -> zgui::runtime::RendererFactory {
    crate::offscreen_capture::renderer_factory(move |surface| handle(surface).0)
}

pub fn png(pixels: &Pixels, opaque: bool) -> Result<Vec<u8>, Error> {
    crate::offscreen_capture::png(pixels, opaque).map_err(capture_error)
}

fn capture_error(message: impl Into<String>) -> Error {
    Error::new("E_CAPTURE", 7, message)
}

#[cfg(test)]
mod tests {
    use crate::offscreen_capture::{capture_alpha_mode, convert_full_rgba};
    use zgui_render_wgpu::wgpu::CompositeAlphaMode;

    #[test]
    fn an_empty_backend_selection_really_has_no_adapter() {
        let target = zgui::render::RenderTarget::new(
            zgui::geom::Size::new(257, 193),
            zgui::geom::Scale::new(1.0),
        );
        assert!(
            zgui_render_wgpu::Builder::with_backends(zgui_render_wgpu::wgpu::Backends::empty())
                .offscreen(target, zgui_render_wgpu::wgpu::TextureFormat::Bgra8Unorm, false)
                .is_err()
        );
    }

    #[test]
    fn packed_odd_width_rows_keep_channels_and_orientation() {
        for width in [1_u32, 3, 65, 257] {
            let mut bytes = vec![0; width as usize * 2 * 4];
            for (index, pixel) in bytes.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                pixel.copy_from_slice(&[
                    (index % 251) as u8,
                    (index / width as usize) as u8,
                    93,
                    255,
                ]);
            }
            let rgba = convert_full_rgba(&bytes, width, 2, true, true).unwrap();
            for (index, pixel) in rgba.as_chunks::<4>().0.iter().enumerate() {
                assert_eq!(
                    *pixel,
                    [93, (index / width as usize) as u8, (index % 251) as u8, 255]
                );
            }
        }
        assert!(convert_full_rgba(&[0; 32], 3, 2, true, false).is_err());
    }

    #[test]
    fn straight_alpha_handles_zero_low_and_opaque_alpha_without_transfer_conversion() {
        let bytes = [
            99, 2, 1, 0, 1, 0, 1, 1, 64, 32, 128, 128, 128, 128, 128, 255,
        ];
        assert_eq!(
            convert_full_rgba(&bytes, 4, 1, false, false).unwrap(),
            [
                0, 0, 0, 0, 255, 0, 255, 1, 128, 64, 255, 128, 128, 128, 128, 255
            ]
        );
        assert!(convert_full_rgba(&bytes, 4, 1, false, true).is_err());
        assert!(convert_full_rgba(&[], 0, 1, false, false).is_err());
    }

    #[test]
    fn readback_alpha_mode_tracks_the_target_not_the_offscreen_swapchain() {
        let opaque = zgui::render::RenderTarget::new(
            zgui::geom::Size::new(257, 193),
            zgui::geom::Scale::new(1.0),
        );
        assert_eq!(
            capture_alpha_mode(opaque, CompositeAlphaMode::Opaque),
            CompositeAlphaMode::Opaque
        );
        assert_eq!(
            capture_alpha_mode(opaque.translucent(), CompositeAlphaMode::Opaque),
            CompositeAlphaMode::PreMultiplied
        );
    }
}
