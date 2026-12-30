use crate::sugarloaf::{Colorspace, SugarloafWindow, SugarloafWindowSize};
use crate::SugarloafRenderer;

/// Tracks the size the surface (swap chain) was last configured at
/// versus the size most recently requested via `resize`.
///
/// Configuring a wgpu surface destroys and recreates the swap chain,
/// so doing it eagerly on every resize is wasteful whenever several
/// resizes land before the next frame is presented — most notably at
/// startup on Windows, where the window is created at its configured
/// size, resized to the rows/columns-derived size, then resized again
/// to the size the system settles on, none of which is ever presented.
/// Recording the requested size and only configuring when a frame is
/// about to be acquired coalesces any such burst into a single
/// recreation at the final size.
#[derive(Debug, Default)]
struct SurfaceSizeState {
    /// Size passed to the last `surface.configure`, `None` until the
    /// first frame configures the surface.
    configured: Option<(u32, u32)>,
    /// Latest size requested through `resize`.
    requested: (u32, u32),
}

impl SurfaceSizeState {
    fn new(width: u32, height: u32) -> Self {
        Self {
            configured: None,
            requested: (width, height),
        }
    }

    fn request(&mut self, width: u32, height: u32) {
        self.requested = (width, height);
    }

    /// Returns the size the surface must be (re)configured at before
    /// acquiring a frame, or `None` when the current configuration
    /// already matches the latest requested size. Marks the size as
    /// configured, so consecutive calls without an intervening resize
    /// return `None`.
    fn take_pending_configure(&mut self) -> Option<(u32, u32)> {
        if self.configured == Some(self.requested) {
            return None;
        }
        self.configured = Some(self.requested);
        Some(self.requested)
    }
}

pub struct WgpuContext<'a> {
    pub device: wgpu::Device,
    pub surface: wgpu::Surface<'a>,
    pub queue: wgpu::Queue,
    pub format: wgpu::TextureFormat,
    pub alpha_mode: wgpu::CompositeAlphaMode,
    pub adapter_info: wgpu::AdapterInfo,
    surface_caps: wgpu::SurfaceCapabilities,
    surface_size: SurfaceSizeState,
    pub size: SugarloafWindowSize,
    pub scale: f32,
    pub supports_f16: bool,
    pub colorspace: Colorspace,
    pub max_texture_dimension_2d: u32,
}

impl<'a> WgpuContext<'a> {
    pub fn new(
        sugarloaf_window: SugarloafWindow,
        renderer_config: SugarloafRenderer,
        wgpu_backend: wgpu::Backends,
    ) -> WgpuContext<'a> {
        let size = sugarloaf_window.size;
        let scale = sugarloaf_window.scale;

        // The backend can be configured using the `WGPU_BACKEND`
        // environment variable. If the variable is not set, the primary backend
        // will be used. The following values are allowed:
        // - `vulkan`
        // - `metal`
        // - `dx12`
        // - `dx11`
        // - `gl`
        // - `webgpu`
        // - `primary`
        let backend = wgpu::Backends::from_env().unwrap_or(wgpu_backend);
        let mut instance_desc = wgpu::InstanceDescriptor::new_without_display_handle();
        instance_desc.backends = backend;
        let instance = wgpu::Instance::new(instance_desc);

        log::info!("selected instance: {instance:?}");
        log::info!("initializing the surface");

        let surface: wgpu::Surface<'a> =
            instance.create_surface(sugarloaf_window).unwrap();

        // A translucent window needs an adapter whose surface offers an
        // alpha-carrying composite mode. On Windows that decides whether
        // transparency works at all: DX12 HWND swapchains expose only
        // `Opaque`, while Vulkan drivers expose `PreMultiplied`, and with
        // `Backends::all()` either may win the default adapter request.
        // Prefer an alpha-capable hardware adapter (highest device class,
        // ties broken deterministically by backend then enumeration
        // order; software rasterizers never win over the default request)
        // and fall back to the default request when none exists or the
        // preferred one cannot create a device.
        #[cfg(not(target_arch = "wasm32"))]
        let alpha_capable_adapter = if renderer_config.prefer_alpha_capable_adapter {
            let mut best: Option<(u8, u8, wgpu::Adapter)> = None;
            for candidate in
                futures::executor::block_on(instance.enumerate_adapters(backend))
            {
                let info = candidate.get_info();
                log::info!("available adapter: {info:?}");
                let device_rank = match info.device_type {
                    wgpu::DeviceType::DiscreteGpu => 3,
                    wgpu::DeviceType::IntegratedGpu => 2,
                    wgpu::DeviceType::VirtualGpu => 1,
                    wgpu::DeviceType::Other => 0,
                    // A software rasterizer would technically satisfy the
                    // alpha requirement while being unusably slow; the
                    // fallback request below is the better outcome then.
                    wgpu::DeviceType::Cpu => continue,
                };
                let backend_rank = match info.backend {
                    wgpu::Backend::Vulkan | wgpu::Backend::Metal => 2,
                    wgpu::Backend::Dx12 => 1,
                    _ => 0,
                };
                let alpha_capable = surface
                    .get_capabilities(&candidate)
                    .alpha_modes
                    .iter()
                    .any(|mode| {
                        matches!(
                            mode,
                            wgpu::CompositeAlphaMode::PreMultiplied
                                | wgpu::CompositeAlphaMode::PostMultiplied
                        )
                    });
                if !alpha_capable {
                    continue;
                }
                // Strictly-greater keeps the first of equals, so the
                // choice is stable across runs.
                if best
                    .as_ref()
                    .is_none_or(|(d, b, _)| (device_rank, backend_rank) > (*d, *b))
                {
                    best = Some((device_rank, backend_rank, candidate));
                }
            }
            best.map(|(_, _, adapter)| adapter)
        } else {
            None
        };
        #[cfg(target_arch = "wasm32")]
        let alpha_capable_adapter: Option<wgpu::Adapter> = None;

        let default_adapter = |surface: &wgpu::Surface| {
            futures::executor::block_on(instance.request_adapter(
                &wgpu::RequestAdapterOptions {
                    // Hard-coded — sugarloaf used to expose a
                    // `power_preference` knob, but in practice every Rio
                    // user picks `HighPerformance` (the alternative gives
                    // visibly worse text on hybrid laptops). Removed from
                    // the public API.
                    power_preference: wgpu::PowerPreference::HighPerformance,
                    compatible_surface: Some(surface),
                    force_fallback_adapter: false,
                    apply_limit_buckets: false,
                },
            ))
            .expect("Request adapter")
        };
        let request_device = |adapter: &wgpu::Adapter| {
            if let Ok(result) = futures::executor::block_on(
                adapter.request_device(&wgpu::DeviceDescriptor::default()),
            ) {
                Ok((result.0, result.1))
            } else {
                // These downlevel limits will allow the code to run on all possible hardware
                futures::executor::block_on(adapter.request_device(
                    &wgpu::DeviceDescriptor {
                        memory_hints: wgpu::MemoryHints::Performance,
                        label: None,
                        required_features: wgpu::Features::empty(),
                        required_limits: wgpu::Limits::downlevel_webgl2_defaults(),
                        ..Default::default()
                    },
                ))
                .map(|result| (result.0, result.1))
            }
        };

        let (adapter, device, queue) = match alpha_capable_adapter {
            // A broken ICD can enumerate and answer capability queries yet
            // fail device creation; fall back to the default request the
            // way pre-preference code effectively did instead of aborting.
            Some(preferred) => match request_device(&preferred) {
                Ok((device, queue)) => (preferred, device, queue),
                Err(err) => {
                    log::warn!(
                        "alpha-capable adapter {:?} refused a device ({err}); \
                         falling back to the default adapter",
                        preferred.get_info()
                    );
                    let adapter = default_adapter(&surface);
                    let (device, queue) =
                        request_device(&adapter).expect("Request device");
                    (adapter, device, queue)
                }
            },
            None => {
                let adapter = default_adapter(&surface);
                let (device, queue) = request_device(&adapter).expect("Request device");
                (adapter, device, queue)
            }
        };

        let adapter_info = adapter.get_info();
        log::info!("Selected adapter: {:?}", adapter_info);

        let surface_caps = surface.get_capabilities(&adapter);

        #[cfg(target_os = "macos")]
        let format = get_macos_texture_format(renderer_config.colorspace);
        #[cfg(not(target_os = "macos"))]
        let format = find_best_texture_format(
            surface_caps.formats.as_slice(),
            renderer_config.colorspace,
        );

        // Every sugarloaf pipeline emits premultiplied alpha, so a surface
        // that can composite premultiplied directly is the correct match;
        // PostMultiplied stays as the fallback for surfaces that offer
        // nothing else (wgpu's Metal backend), where only the fully-opaque
        // and fully-transparent pixels compose identically either way.
        let alpha_mode = if surface_caps
            .alpha_modes
            .contains(&wgpu::CompositeAlphaMode::PreMultiplied)
        {
            wgpu::CompositeAlphaMode::PreMultiplied
        } else if surface_caps
            .alpha_modes
            .contains(&wgpu::CompositeAlphaMode::PostMultiplied)
        {
            wgpu::CompositeAlphaMode::PostMultiplied
        } else {
            wgpu::CompositeAlphaMode::Auto
        };

        // The surface is deliberately not configured here. Configuring
        // creates the swap chain, and the size known at construction is
        // routinely superseded before the first frame (configured size
        // -> rows/columns-derived size -> final system size at Windows
        // startup). `apply_pending_resize` performs the first
        // configuration at whatever size is current when the first
        // frame is acquired, so startup builds the swap chain once.
        let max_texture_dimension_2d = device.limits().max_texture_dimension_2d;

        log::info!("Configured colorspace: {:?}", renderer_config.colorspace);
        log::info!("Surface format: {:?}", format);

        WgpuContext {
            device,
            queue,
            surface,
            format,
            alpha_mode,
            size: SugarloafWindowSize {
                width: size.width,
                height: size.height,
            },
            scale,
            adapter_info,
            surface_caps,
            surface_size: SurfaceSizeState::new(size.width as u32, size.height as u32),
            // Always disabled on webgpu
            supports_f16: false,
            colorspace: renderer_config.colorspace,
            max_texture_dimension_2d,
        }
    }

    fn get_texture_usage(caps: &wgpu::SurfaceCapabilities) -> wgpu::TextureUsages {
        let mut usage = wgpu::TextureUsages::RENDER_ATTACHMENT;

        // COPY_DST and COPY_SRC are required for FiltersBrush
        // But some backends like OpenGL might not support COPY_DST and COPY_SRC
        // https://github.com/emilk/egui/pull/3078

        if caps.usages.contains(wgpu::TextureUsages::COPY_DST) {
            usage |= wgpu::TextureUsages::COPY_DST;
        }

        if caps.usages.contains(wgpu::TextureUsages::COPY_SRC) {
            usage |= wgpu::TextureUsages::COPY_SRC;
        }

        usage
    }

    pub fn max_texture_dimension_2d(&self) -> u32 {
        self.max_texture_dimension_2d
    }

    /// Record a new window size. This intentionally does not
    /// reconfigure the surface: recreating the swap chain is deferred
    /// to `apply_pending_resize`, called right before a frame is
    /// acquired, so a burst of resizes (window creation settling, a
    /// drag-resize, a DPI change) rebuilds it once at the final size
    /// instead of once per intermediate size that is never presented.
    #[inline]
    pub fn resize(&mut self, width: u32, height: u32) {
        self.size.width = width as f32;
        self.size.height = height as f32;
        self.surface_size.request(width, height);
    }

    /// (Re)configure the surface if the latest requested size differs
    /// from the size it was last configured at. Must run before
    /// `surface.get_current_texture()`; the first call also performs
    /// the initial configuration deferred from `new`.
    pub fn apply_pending_resize(&mut self) {
        let Some((width, height)) = self.surface_size.take_pending_configure() else {
            return;
        };

        // Configure view formats for wide color gamut support
        let view_formats = match self.colorspace {
            Colorspace::DisplayP3 | Colorspace::Rec2020 => {
                vec![self.format]
            }
            Colorspace::Srgb => {
                vec![]
            }
        };

        self.surface.configure(
            &self.device,
            &wgpu::SurfaceConfiguration {
                usage: Self::get_texture_usage(&self.surface_caps),
                format: self.format,
                width,
                height,
                view_formats,
                alpha_mode: self.alpha_mode,
                color_space: wgpu::SurfaceColorSpace::Auto,
                present_mode: wgpu::PresentMode::Fifo,
                desired_maximum_frame_latency: 2,
            },
        );
    }

    #[inline]
    pub fn surface_caps(&self) -> &wgpu::SurfaceCapabilities {
        &self.surface_caps
    }

    #[inline]
    pub fn supports_f16(&self) -> bool {
        self.supports_f16
    }

    #[inline]
    pub fn set_scale(&mut self, scale: f32) {
        self.scale = scale;
    }

    pub fn get_optimal_texture_format(&self) -> wgpu::TextureFormat {
        // wgpu always uses f32 formats, not f16
        wgpu::TextureFormat::Rgba8Unorm
    }

    pub fn get_optimal_texture_sample_type(&self) -> wgpu::TextureSampleType {
        // wgpu uses Rgba8Unorm (f32) with Float sample type and filtering
        wgpu::TextureSampleType::Float { filterable: true }
    }

    pub fn convert_rgba8_to_optimal_format(&self, rgba8_data: &[u8]) -> Vec<u8> {
        // wgpu always uses f32 (Rgba8Unorm), no f16 conversion needed
        rgba8_data.to_vec()
    }
}

#[inline]
#[cfg(not(target_os = "macos"))]
fn find_best_texture_format(
    formats: &[wgpu::TextureFormat],
    colorspace: Colorspace,
) -> wgpu::TextureFormat {
    let mut format: wgpu::TextureFormat = formats.first().unwrap().to_owned();

    // TODO: Fix formats with signs
    // FIXME: On Nvidia GPUs usage Rgba16Float texture format causes driver to enable HDR.
    // Reason for this is currently output color space is poorly defined in wgpu and
    // anything other than Srgb texture formats can cause undeterministic output color
    // space selection which also causes colors to mismatch. Optionally we can whitelist
    // only the Srgb texture formats for now until output color space selection lands in wgpu. See #205
    // TODO: use output color format for the CanvasConfiguration when it lands on the wgpu
    #[cfg(windows)]
    let unsupported_formats = [
        wgpu::TextureFormat::Rgba8Snorm,
        wgpu::TextureFormat::Rgba16Float,
    ];

    // not reproduce-able on mac
    #[cfg(not(windows))]
    let unsupported_formats = [
        wgpu::TextureFormat::Rgba8Snorm,
        // Features::TEXTURE_FORMAT_16BIT_NORM must be enabled to use these texture format.
        wgpu::TextureFormat::R16Unorm,
        wgpu::TextureFormat::R16Snorm,
    ];

    // Bgra8Unorm is the most widely supported and guaranteed format in wgpu
    // Prefer it explicitly if available
    if formats.contains(&wgpu::TextureFormat::Bgra8Unorm) {
        format = wgpu::TextureFormat::Bgra8Unorm;
        log::info!(
            "Sugarloaf selected format: {format:?} from {:?} for colorspace {:?}",
            formats,
            colorspace
        );
        return format;
    }

    let filtered_formats: Vec<wgpu::TextureFormat> = formats
        .iter()
        .copied()
        .filter(|&x| {
            // On non-macOS platforms, always avoid sRGB formats
            // This maintains compatibility with existing Linux/Windows color handling
            !wgpu::TextureFormat::is_srgb(&x) && !unsupported_formats.contains(&x)
        })
        .collect();

    // If no compatible formats found, fall back to any non-unsupported format
    let final_formats = if filtered_formats.is_empty() {
        formats
            .iter()
            .copied()
            .filter(|&x| !unsupported_formats.contains(&x))
            .collect()
    } else {
        filtered_formats
    };

    if !final_formats.is_empty() {
        final_formats.first().unwrap().clone_into(&mut format);
    }

    log::info!(
        "Sugarloaf selected format: {format:?} from {:?} for colorspace {:?}",
        formats,
        colorspace
    );

    format
}

#[inline]
#[cfg(target_os = "macos")]
fn get_macos_texture_format(colorspace: Colorspace) -> wgpu::TextureFormat {
    match colorspace {
        Colorspace::Srgb => wgpu::TextureFormat::Bgra8UnormSrgb,
        Colorspace::DisplayP3 | Colorspace::Rec2020 => wgpu::TextureFormat::Bgra8Unorm,
    }
}

#[cfg(test)]
mod tests {
    use super::SurfaceSizeState;

    #[test]
    fn first_frame_configures_at_latest_startup_size() {
        // Window creation settling: configured size, then the
        // rows/columns-derived size, then the final system size, all
        // before the first frame. Only the final size is configured.
        let mut state = SurfaceSizeState::new(800, 600);
        state.request(1024, 640);
        state.request(1024, 648);
        assert_eq!(state.take_pending_configure(), Some((1024, 648)));
        assert_eq!(state.take_pending_configure(), None);
    }

    #[test]
    fn resize_burst_between_frames_coalesces_to_one_configure() {
        let mut state = SurfaceSizeState::new(800, 600);
        assert_eq!(state.take_pending_configure(), Some((800, 600)));

        // Drag-resize: many resizes, one frame.
        for width in [820, 860, 900, 940] {
            state.request(width, 600);
        }
        assert_eq!(state.take_pending_configure(), Some((940, 600)));
        assert_eq!(state.take_pending_configure(), None);
    }

    #[test]
    fn resize_back_to_configured_size_needs_no_configure() {
        let mut state = SurfaceSizeState::new(800, 600);
        assert_eq!(state.take_pending_configure(), Some((800, 600)));

        state.request(1024, 768);
        state.request(800, 600);
        assert_eq!(state.take_pending_configure(), None);
    }

    #[test]
    fn unchanged_size_never_reconfigures() {
        let mut state = SurfaceSizeState::new(800, 600);
        assert_eq!(state.take_pending_configure(), Some((800, 600)));
        state.request(800, 600);
        assert_eq!(state.take_pending_configure(), None);
    }
}
