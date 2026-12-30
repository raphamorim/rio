use crate::sugarloaf::{Colorspace, SugarloafWindow, SugarloafWindowSize};
use crate::SugarloafRenderer;

pub struct WgpuContext<'a> {
    pub device: wgpu::Device,
    pub surface: wgpu::Surface<'a>,
    pub queue: wgpu::Queue,
    pub format: wgpu::TextureFormat,
    pub alpha_mode: wgpu::CompositeAlphaMode,
    pub adapter_info: wgpu::AdapterInfo,
    surface_caps: wgpu::SurfaceCapabilities,
    pub size: SugarloafWindowSize,
    #[cfg(target_os = "windows")]
    configured_size: (u32, u32),
    #[cfg(target_os = "windows")]
    resize_retries_left: u8,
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

        // Configure view formats for wide color gamut support
        let view_formats = match renderer_config.colorspace {
            Colorspace::DisplayP3 | Colorspace::Rec2020 => {
                // For wide color gamut, we may want to support additional view formats
                // This allows the surface to be viewed in different formats
                vec![format]
            }
            Colorspace::Srgb => {
                vec![]
            }
        };

        surface.configure(
            &device,
            &wgpu::SurfaceConfiguration {
                usage: Self::get_texture_usage(&surface_caps),
                format,
                width: size.width as u32,
                height: size.height as u32,
                view_formats,
                alpha_mode,
                color_space: wgpu::SurfaceColorSpace::Auto,
                present_mode: wgpu::PresentMode::Fifo,
                desired_maximum_frame_latency: 2,
            },
        );

        let max_texture_dimension_2d = device.limits().max_texture_dimension_2d;

        log::info!("Configured colorspace: {:?}", renderer_config.colorspace);
        log::info!("Surface format: {:?}", format);

        WgpuContext {
            device,
            queue,
            surface,
            format,
            alpha_mode,
            #[cfg(target_os = "windows")]
            configured_size: (size.width as u32, size.height as u32),
            #[cfg(target_os = "windows")]
            resize_retries_left: 0,
            size: SugarloafWindowSize {
                width: size.width,
                height: size.height,
            },
            scale,
            adapter_info,
            surface_caps,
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

    #[inline]
    pub fn resize(&mut self, width: u32, height: u32) {
        self.size.width = width as f32;
        self.size.height = height as f32;

        // On Windows, reconfiguring the swap chain discards the displayed
        // contents. Coalesce DPI and size changes until a frame is ready.
        #[cfg(not(target_os = "windows"))]
        self.configure_surface(width, height);
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn acquire_surface_frame(
        &mut self,
    ) -> (wgpu::CurrentSurfaceTexture, bool) {
        let size = (self.size.width as u32, self.size.height as u32);
        if self.configured_size != size {
            self.configure_surface(size.0, size.1);
            self.configured_size = size;
            // A display transition can outlast one refresh. Bound retries
            // so a persistently occluded window can still go idle.
            self.resize_retries_left = 3;
        }
        let mut frame = self.surface.get_current_texture();
        if matches!(frame, wgpu::CurrentSurfaceTexture::Outdated) {
            self.configure_surface(size.0, size.1);
            frame = self.surface.get_current_texture();
        }
        let retry = self.resize_retries_left > 0
            && matches!(
                frame,
                wgpu::CurrentSurfaceTexture::Timeout
                    | wgpu::CurrentSurfaceTexture::Outdated
                    | wgpu::CurrentSurfaceTexture::Occluded
            );
        if retry {
            self.resize_retries_left -= 1;
        } else {
            self.resize_retries_left = 0;
        }
        (frame, retry)
    }

    fn configure_surface(&self, width: u32, height: u32) {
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
