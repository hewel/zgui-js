//! Long-lived `zgui-js` GPU extensions (Linux DMA-BUF import and external video frame streams).

use std::ffi::CStr;

#[cfg(all(target_os = "linux", vulkan_hal))]
pub(crate) mod dmabuf;
pub(crate) mod frame_texture;

/// Per-device DMA-BUF and NV12 conversion state attached to [`crate::Gpu`].
#[derive(Debug, Default)]
pub(crate) struct GpuExt {
    #[cfg(all(target_os = "linux", vulkan_hal))]
    pub(crate) drm_modifiers: std::sync::OnceLock<[Vec<dmabuf::Modifier>; 3]>,
    #[cfg(all(target_os = "linux", vulkan_hal))]
    pub(crate) nv12_pipelines: std::sync::OnceLock<frame_texture::Nv12Pipelines>,
    #[cfg(all(target_os = "linux", vulkan_hal))]
    pub(crate) frame_retirement: dmabuf::Retirement,
}

#[inline]
pub(crate) fn optional_features(features: wgpu::Features) -> wgpu::Features {
    #[cfg(all(target_os = "linux", vulkan_hal))]
    {
        features | wgpu::Features::TEXTURE_FORMAT_NV12
    }
    #[cfg(not(all(target_os = "linux", vulkan_hal)))]
    {
        features
    }
}

#[cfg(vulkan_hal)]
pub(crate) fn push_device_extensions(adapter: &wgpu::Adapter, extensions: &mut Vec<&'static CStr>) {
    #[cfg(target_os = "linux")]
    if adapter
        .features()
        .contains(wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF)
        && adapter.get_info().device_type != wgpu::DeviceType::Cpu
        && !extensions.contains(&dmabuf::FOREIGN)
        && crate::gpu::extensions::granted_by(adapter, &[dmabuf::FOREIGN])
    {
        extensions.push(dmabuf::FOREIGN);
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (adapter, extensions);
    }
}
