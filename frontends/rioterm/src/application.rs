use crate::event::{ClickState, EventPayload, EventProxy, RioEvent, RioEventType};
use crate::ime::{Preedit, PreeditCursor};
use crate::renderer::island::PROGRESS_BAR_TIMEOUT;
use crate::renderer::utils::update_colors_based_on_theme;
use crate::router::{routes::RoutePath, Router};
use crate::scheduler::{Scheduler, TimerId, Topic};
use crate::screen::touch::on_touch;
use crate::watcher::configuration_file_updates;
#[cfg(all(
    feature = "audio",
    not(target_os = "macos"),
    not(target_os = "windows")
))]
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use raw_window_handle::HasDisplayHandle;
use rio_backend::clipboard::{Clipboard, ClipboardType};
use rio_backend::config::colors::{ColorRgb, NamedColor};
use rio_window::application::ApplicationHandler;
use rio_window::event::{
    ElementState, Ime, MouseButton, MouseScrollDelta, StartCause, TouchPhase, WindowEvent,
};
use rio_window::event_loop::ActiveEventLoop;
use rio_window::event_loop::ControlFlow;
use rio_window::event_loop::{DeviceEvents, EventLoop};
use rio_window::notification::Notification;
#[cfg(target_os = "macos")]
use rio_window::platform::macos::ActiveEventLoopExtMacOS;
#[cfg(target_os = "macos")]
use rio_window::platform::macos::WindowExtMacOS;
use rio_window::window::WindowId;
use rio_window::window::{CursorIcon, Fullscreen};
use std::error::Error;
use std::time::{Duration, Instant};

pub struct Application<'a> {
    config: rio_backend::config::Config,
    overrides: crate::cli::Overrides,
    /// The title template shows `{{columns}}`/`{{lines}}`, so a resize
    /// must re-render titles (the only title data with no PTY event;
    /// everything else arrives via OSC 0/2 and OSC 7).
    title_tracks_size: bool,
    event_proxy: EventProxy,
    router: Router<'a>,
    scheduler: Scheduler,
    app_id: Option<String>,
    global_hotkey: Option<crate::global_hotkey::GlobalHotkeys>,
    /// Frontmost app when the quake window was shown, re-activated
    /// when it hides so focus returns where the user was.
    #[cfg(target_os = "macos")]
    quake_previous_app: Option<i32>,
    /// macOS non-default launches can be Service requests that arrive
    /// just after `Init`. If no request creates a window before this
    /// deadline, `about_to_wait` creates the default window.
    #[cfg(target_os = "macos")]
    deferred_initial_window_deadline: Option<Instant>,
}

/// A command's running time for a notification: rounded to the
/// millisecond, then every non-zero unit from the largest down, as in
/// `1h 2m 3s`, `6s 200ms` or `1h 3s`.
fn format_duration(duration: std::time::Duration) -> String {
    use std::fmt::Write as _;

    const MS_PER_DAY: u128 = 24 * 60 * 60 * 1000;
    const UNITS: [(&str, u128); 7] = [
        ("y", 365 * MS_PER_DAY),
        ("w", 7 * MS_PER_DAY),
        ("d", MS_PER_DAY),
        ("h", 60 * 60 * 1000),
        ("m", 60 * 1000),
        ("s", 1000),
        ("ms", 1),
    ];

    let mut left = (duration.as_nanos() + 500_000) / 1_000_000;
    let mut out = String::new();
    for (name, factor) in UNITS {
        if left >= factor {
            if !out.is_empty() {
                out.push(' ');
            }
            let _ = write!(out, "{}{name}", left / factor);
            left %= factor;
        }
    }
    if out.is_empty() {
        out.push_str("0ms");
    }
    out
}

impl Application<'_> {
    pub fn new<'app>(
        config: rio_backend::config::Config,
        config_error: Option<rio_backend::config::ConfigError>,
        event_loop: &EventLoop<EventPayload>,
        app_id: Option<String>,
        overrides: crate::cli::Overrides,
    ) -> Application<'app> {
        // SAFETY: Since this takes a pointer to the winit event loop, it MUST be dropped first,
        // which is done in `exiting`.
        let clipboard =
            unsafe { Clipboard::new(event_loop.display_handle().unwrap().as_raw()) };

        let mut router = Router::new(config.fonts.to_owned(), clipboard);
        if let Some(error) = config_error {
            router.propagate_error_to_next_route(error.into());
        }

        let proxy = event_loop.create_proxy();
        let event_proxy = EventProxy::new(proxy.clone());
        let _ = configuration_file_updates(
            rio_backend::config::config_dir_path(),
            event_proxy.clone(),
        );
        let scheduler = Scheduler::new(proxy);
        event_loop.listen_device_events(DeviceEvents::Never);

        #[cfg(any(target_os = "macos", target_os = "windows"))]
        event_loop.set_confirm_before_quit(config.confirm_before_quit);

        rio_window::notification::request_permission();

        Application {
            title_tracks_size: title_tracks_size(&config),
            config,
            overrides,
            event_proxy,
            router,
            scheduler,
            app_id,
            global_hotkey: None,
            #[cfg(target_os = "macos")]
            quake_previous_app: None,
            #[cfg(target_os = "macos")]
            deferred_initial_window_deadline: None,
        }
    }

    fn skip_window_event(event: &WindowEvent) -> bool {
        matches!(
            event,
            WindowEvent::KeyboardInput {
                is_synthetic: true,
                ..
            } | WindowEvent::ActivationTokenDone { .. }
                | WindowEvent::DoubleTapGesture { .. }
                | WindowEvent::TouchpadPressure { .. }
                | WindowEvent::RotationGesture { .. }
                | WindowEvent::CursorEntered { .. }
                | WindowEvent::PinchGesture { .. }
                | WindowEvent::AxisMotion { .. }
                | WindowEvent::PanGesture { .. }
                | WindowEvent::HoveredFileCancelled
                | WindowEvent::Destroyed
                | WindowEvent::HoveredFile(_)
                | WindowEvent::Moved(_)
        )
    }

    fn handle_audio_bell(&mut self) {
        #[cfg(target_os = "macos")]
        {
            // Use system bell sound on macOS
            unsafe {
                #[link(name = "AppKit", kind = "framework")]
                extern "C" {
                    fn NSBeep();
                }
                NSBeep();
            }
        }

        #[cfg(target_os = "windows")]
        {
            // Use MessageBeep on Windows with MB_OK (0x00000000) for default beep
            unsafe {
                windows_sys::Win32::System::Diagnostics::Debug::MessageBeep(0x00000000);
            }
        }

        #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
        {
            #[cfg(feature = "audio")]
            {
                std::thread::spawn(|| {
                    if let Err(e) = play_bell_sound() {
                        log::warn!("Failed to play bell sound: {}", e);
                    }
                });
            }
            #[cfg(not(feature = "audio"))]
            {
                log::debug!("Audio bell requested but audio feature is not enabled");
            }
        }
    }

    fn handle_desktop_notification(&self, title: &str, body: &str) {
        let title = if title.is_empty() { "Rio" } else { title };
        Notification::new(title)
            .with_body(body)
            .with_app_name("Rio")
            .with_icon("rio")
            .show();
    }

    /// BEL from `route_id`: the audio bell, and the tab indicator when
    /// the tab is not the one being looked at.
    fn ring_bell(&mut self, window_id: rio_backend::event::WindowId, route_id: usize) {
        if self.config.bell.audio {
            self.handle_audio_bell();
        }

        if self.config.bell.tab_indicator {
            if let Some(route) = self.router.routes.get_mut(&window_id) {
                if route.window.screen.context_manager.ring_bell(route_id) {
                    route.request_overlay_redraw();
                }
            }
        }
    }

    /// A shell command finished on `route_id` (OSC 133). Announced per
    /// `[notify-on-command-finish]`: only past the configured duration,
    /// and, for `unfocused`, only when the command's pane is not the
    /// focused one (another window, tab or split is).
    fn handle_command_finished(
        &mut self,
        window_id: rio_backend::event::WindowId,
        route_id: usize,
        exit_status: Option<i32>,
        duration: std::time::Duration,
    ) {
        use rio_backend::config::command_finished::NotifyWhen;

        let config = self.config.notify_on_command_finish;
        if config.when == NotifyWhen::Never
            || duration <= std::time::Duration::from_millis(config.after)
        {
            return;
        }
        // The window or the pane may be gone by the time the event is
        // handled; a closed one has nothing to announce.
        let Some(route) = self.router.routes.get_mut(&window_id) else {
            return;
        };
        let manager = &mut route.window.screen.context_manager;
        if manager.tab_index_for_route(route_id).is_none() {
            return;
        }
        let focused = route.window.is_focused && manager.current_route() == route_id;
        if config.when == NotifyWhen::Unfocused && focused {
            return;
        }

        if config.bell {
            self.ring_bell(window_id, route_id);
        }
        if config.notify {
            let took = format_duration(duration);
            let (title, body) = match exit_status {
                None => ("Command Finished", format!("Command took {took}.")),
                Some(code) => (
                    if code == 0 {
                        "Command Succeeded"
                    } else {
                        "Command Failed"
                    },
                    format!("Command took {took} and exited with code {code}."),
                ),
            };
            self.handle_desktop_notification(title, &body);
        }
    }

    fn open_service_tab(&mut self, event_loop: &ActiveEventLoop, directory: String) {
        #[cfg(target_os = "macos")]
        if self.config.navigation.is_native() {
            let mut tab_id = None;
            for route in self.router.routes.values() {
                if tab_id.is_none() {
                    tab_id = Some(route.window.winit_window.tabbing_identifier());
                }
                if route.window.is_focused {
                    tab_id = Some(route.window.winit_window.tabbing_identifier());
                    break;
                }
            }

            let config = rio_backend::config::Config {
                working_dir: Some(directory),
                ..self.config.clone()
            };
            self.router.create_native_tab(
                event_loop,
                self.event_proxy.clone(),
                &config,
                tab_id.as_deref(),
                None,
            );
            return;
        }

        #[cfg(not(target_os = "macos"))]
        let _ = event_loop;

        let route_id = self
            .router
            .get_focused_route()
            .or_else(|| self.router.routes.keys().next().copied());
        if let Some(route_id) = route_id {
            if let Some(route) = self.router.routes.get_mut(&route_id) {
                route.window.screen.create_tab_with_working_dir(directory);
                route.window.winit_window.focus_window();
            }
        }
    }

    pub fn run(
        &mut self,
        event_loop: EventLoop<EventPayload>,
    ) -> Result<(), Box<dyn Error>> {
        let result = event_loop.run_app(self);
        result.map_err(Into::into)
    }
}

impl Application<'_> {
    /// One pane's title data changed (OSC 0/2 title carried in
    /// `raw_title`, OSC 7 directory as `None`): re-render, repaint the
    /// strip when the displayed text changed, and poke the titlebar.
    fn handle_title_change(
        &mut self,
        window_id: rio_backend::event::WindowId,
        route_id: usize,
        raw_title: Option<&str>,
    ) {
        if let Some(route) = self.router.routes.get_mut(&window_id) {
            if route
                .window
                .screen
                .context_manager
                .on_title_change(route_id, raw_title)
            {
                route.request_overlay_redraw();
            }
            route.sync_window_title();
        }
    }
}

/// Whether the title template renders the pane size, the one title
/// input with no PTY event attached (resizes are locally known).
fn title_tracks_size(config: &rio_backend::config::Config) -> bool {
    let template = config.title.content.to_lowercase();
    crate::context::title::is_template(&template)
        && (template.contains("columns") || template.contains("lines"))
}

impl Application<'_> {
    /// Register a system-wide hotkey for every `ToggleQuake` binding
    /// in the config, so the quake window opens while Rio is
    /// unfocused. No-op when quake is not bound; pure Wayland has no
    /// global hotkey API, the compositor keybinding + a regular
    /// binding cover it there.
    fn setup_quake_hotkey(&mut self) {
        // Drop any previous manager first: registering a chord the old
        // manager still holds fails on Windows and X11.
        self.global_hotkey = None;
        self.global_hotkey = crate::global_hotkey::setup(
            self.event_proxy.clone(),
            &self.config.bindings.keys,
        );
    }

    /// The monitor the quake window should drop down on: the one
    /// under the mouse cursor where the platform can tell us, the
    /// primary monitor otherwise.
    fn quake_monitor(
        &self,
        event_loop: &ActiveEventLoop,
    ) -> Option<rio_window::monitor::MonitorHandle> {
        event_loop
            .cursor_monitor()
            .or_else(|| event_loop.primary_monitor())
    }

    /// Anchor the quake window to the top of `monitor`, horizontally
    /// centered, sized by the configured percentages, then show it.
    fn show_quake_window(
        &mut self,
        id: rio_backend::event::WindowId,
        event_loop: &ActiveEventLoop,
    ) {
        #[cfg(target_os = "macos")]
        {
            self.quake_previous_app =
                rio_window::platform::macos::frontmost_application_pid();
        }

        let Some(route) = self.router.routes.get(&id) else {
            return;
        };
        let window = &route.window.winit_window;
        if let Some(monitor) = self.quake_monitor(event_loop) {
            let msize = monitor.size();
            let mpos = monitor.position();
            let width = (msize.width as f32
                * self.config.window.quake_width_percentage.clamp(0.1, 1.0))
                as u32;
            let height = (msize.height as f32
                * self.config.window.quake_height_percentage.clamp(0.1, 1.0))
                as u32;
            let x = mpos.x + (msize.width.saturating_sub(width) / 2) as i32;
            #[cfg(target_os = "macos")]
            {
                let scale = monitor.scale_factor();
                let size: rio_window::dpi::LogicalSize<f64> =
                    rio_window::dpi::PhysicalSize::new(width, height).to_logical(scale);
                let pos: rio_window::dpi::LogicalPosition<f64> =
                    rio_window::dpi::PhysicalPosition::new(x, mpos.y).to_logical(scale);
                let _ = window.request_inner_size(size);
                window.set_outer_position(pos);
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = window.request_inner_size(rio_window::dpi::PhysicalSize::new(
                    width, height,
                ));
                window.set_outer_position(rio_window::dpi::PhysicalPosition::new(
                    x, mpos.y,
                ));
            }
        }
        window.set_visible(true);
        window.focus_window();
    }

    /// Show, focus or hide the quake window; create it on first use.
    fn toggle_quake_window(&mut self, event_loop: &ActiveEventLoop) {
        let quake_id = self
            .router
            .quake_window_id
            .filter(|id| self.router.routes.contains_key(id));

        let Some(id) = quake_id else {
            self.router.quake_window_id = None;
            self.router.create_quake_window(
                event_loop,
                self.event_proxy.clone(),
                &self.config,
            );
            if let Some(id) = self.router.quake_window_id {
                self.show_quake_window(id, event_loop);
            }
            return;
        };

        if let Some(route) = self.router.routes.get_mut(&id) {
            let window = &route.window.winit_window;
            let visible = window.is_visible().unwrap_or(true);
            if !visible {
                self.show_quake_window(id, event_loop);
            } else if window.has_focus() {
                window.set_visible(false);
                #[cfg(target_os = "macos")]
                if let Some(pid) = self.quake_previous_app.take() {
                    rio_window::platform::macos::activate_application(pid);
                }
            } else {
                self.show_quake_window(id, event_loop);
            }
        }
    }
}

impl ApplicationHandler<EventPayload> for Application<'_> {
    fn resumed(&mut self, _active_event_loop: &ActiveEventLoop) {}

    fn new_events(&mut self, event_loop: &ActiveEventLoop, cause: StartCause) {
        if cause != StartCause::Init
            && cause != StartCause::CreateWindow
            && cause != StartCause::MacOSReopen
        {
            return;
        }

        if cause == StartCause::MacOSReopen && !self.router.routes.is_empty() {
            // Reopen (dock click) with every window minimized should
            // restore one; otherwise clicking the dock icon does
            // nothing at all.
            let all_minimized = self
                .router
                .routes
                .values()
                .all(|route| route.window.winit_window.is_minimized() == Some(true));
            if all_minimized {
                if let Some(route) = self.router.routes.values().next() {
                    route.window.winit_window.set_minimized(false);
                    route.window.winit_window.focus_window();
                }
            }
            return;
        }

        #[cfg(all(
            any(feature = "x11", feature = "wayland"),
            unix,
            not(any(target_os = "redox", target_family = "wasm", target_os = "macos"))
        ))]
        if cause == StartCause::Init
            && self.config.adaptive_colors.is_some()
            && self.config.force_theme.is_none()
        {
            use rio_window::platform::linux::ActiveEventLoopExtLinux;
            event_loop.start_system_theme_monitor();
        }

        let theme = self
            .config
            .force_theme
            .map(|t| t.to_window_theme())
            .or_else(|| event_loop.system_theme());
        update_colors_based_on_theme(&mut self.config, theme);

        // A service or file-open launch handles window creation itself; do
        // not leave an extra window in the home directory behind it.
        // On macOS, `is_default_launch()` is also false when saved state is
        // restored or AppKit classifies the launch as non-default for some
        // other reason. In that case no service request will arrive, so
        // defer the window and create it if no request is handled soon.
        #[cfg(target_os = "macos")]
        let non_default_launch =
            cause == StartCause::Init && !event_loop.is_default_launch();
        #[cfg(target_os = "macos")]
        if non_default_launch {
            self.deferred_initial_window_deadline =
                Some(Instant::now() + Duration::from_millis(200));
        }
        #[cfg(target_os = "macos")]
        let create_initial_window = !non_default_launch;
        #[cfg(not(target_os = "macos"))]
        let create_initial_window = true;

        if create_initial_window {
            self.router.create_window(
                event_loop,
                self.event_proxy.clone(),
                &self.config,
                None,
                self.app_id.as_deref(),
            );
            #[cfg(target_os = "macos")]
            {
                self.deferred_initial_window_deadline = None;
            }
        }

        if cause == StartCause::Init {
            self.setup_quake_hotkey();
        }

        log::info!("Initialisation complete");
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: EventPayload) {
        let window_id = event.window_id;
        match event.payload {
            RioEventType::Rio(RioEvent::Render) => {
                if let Some(route) = self.router.routes.get_mut(&window_id) {
                    // Skip rendering for unfocused windows if configured
                    if self.config.renderer.disable_unfocused_render
                        && !route.window.is_focused
                        && route.window.focus_seen
                    {
                        return;
                    }

                    // Skip rendering for occluded windows if configured, unless we need to render after occlusion
                    if self.config.renderer.disable_occluded_render
                        && route.window.is_occluded
                        && !route.window.needs_render_after_occlusion
                    {
                        return;
                    }

                    // Clear the one-time render flag if it was set
                    if route.window.needs_render_after_occlusion {
                        route.window.needs_render_after_occlusion = false;
                    }

                    route.request_redraw();
                }
            }
            RioEventType::Rio(RioEvent::RenderRoute(route_id)) => {
                if self.config.renderer.strategy.is_event_based() {
                    if let Some(route) = self.router.routes.get_mut(&window_id) {
                        // Skip rendering for unfocused windows if configured
                        if self.config.renderer.disable_unfocused_render
                            && !route.window.is_focused
                            && route.window.focus_seen
                        {
                            if route.window.screen.renderer.scrollbar.needs_redraw() {
                                route.request_redraw();
                            }
                            return;
                        }

                        // Skip rendering for occluded windows if configured, unless we need to render after occlusion
                        if self.config.renderer.disable_occluded_render
                            && route.window.is_occluded
                            && !route.window.needs_render_after_occlusion
                        {
                            return;
                        }

                        // Clear the one-time render flag if it was set
                        if route.window.needs_render_after_occlusion {
                            route.window.needs_render_after_occlusion = false;
                        }

                        // Mark the renderable content as needing to render
                        if let Some(ctx_item) =
                            route.window.screen.ctx_mut().get_by_route_id(route_id)
                        {
                            ctx_item.val.renderable_content.pending_update.set_dirty();
                        }

                        // Check if we need to throttle based on timing
                        if let Some(wait_duration) = route.window.wait_until() {
                            // We need to wait before rendering again
                            let timer_id = TimerId::new(Topic::RenderRoute, route_id);
                            let event = EventPayload::new(
                                RioEventType::Rio(RioEvent::Render),
                                window_id,
                            );

                            // Only schedule if not already scheduled
                            if !self.scheduler.scheduled(timer_id) {
                                self.scheduler.schedule(
                                    event,
                                    wait_duration,
                                    false,
                                    timer_id,
                                );
                            }
                        } else {
                            // We can render immediately
                            route.request_redraw();
                        }
                    }
                }
            }

            RioEventType::Rio(RioEvent::TerminalDamaged(route_id)) => {
                if self.config.renderer.strategy.is_event_based() {
                    if let Some(route) = self.router.routes.get_mut(&window_id) {
                        if self.config.renderer.disable_unfocused_render
                            && !route.window.is_focused
                            && route.window.focus_seen
                        {
                            return;
                        }
                        if self.config.renderer.disable_occluded_render
                            && route.window.is_occluded
                            && !route.window.needs_render_after_occlusion
                        {
                            return;
                        }

                        if let Some(ctx_item) =
                            route.window.screen.ctx_mut().get_by_route_id(route_id)
                        {
                            // Just mark dirty — damage will be extracted from
                            // the terminal when the renderer locks it.
                            ctx_item.val.renderable_content.pending_update.set_dirty();
                            route.request_redraw();
                        }
                    }
                }
            }
            RioEventType::Rio(RioEvent::UpdateGraphics { route_id, queues }) => {
                use rio_backend::sugarloaf::route_image_key;
                if let Some(route) = self.router.routes.get_mut(&window_id) {
                    // A batch the VT thread queued before the user
                    // closed its tab or split would otherwise land
                    // under a route nothing will ever release.
                    if route
                        .window
                        .screen
                        .context_manager
                        .get_by_route_id(route_id)
                        .is_none()
                    {
                        return;
                    }

                    // Process graphics directly in sugarloaf
                    let sugarloaf = &mut route.window.screen.sugarloaf;

                    // Atlas graphics (sixel/iTerm2) share the per-image
                    // texture store with kitty images, in a disjoint key
                    // namespace.
                    for graphic_data in queues.pending {
                        let key = route_image_key(
                            route_id,
                            crate::renderer::atlas_image_key(graphic_data.id.get()),
                        );
                        sugarloaf.image_data.insert(
                            key,
                            rio_backend::sugarloaf::GraphicDataEntry::from_graphic_data(
                                graphic_data,
                            ),
                        );
                    }

                    // Removals arrive as final image keys (atlas refs
                    // dropped off scrollback, kitty evictions) and free
                    // both the pixel store and the cached GPU texture.
                    // They run before the kitty uploads so a batch that
                    // frees a key and resends it keeps the new pixels.
                    for key in queues.remove_queue {
                        sugarloaf.remove_image(route_image_key(route_id, key));
                    }

                    // Image textures (kitty) → separate store, no clone
                    for (image_id, graphic_data) in queues.pending_images {
                        sugarloaf.image_data.insert(
                            route_image_key(
                                route_id,
                                crate::renderer::kitty_image_key(image_id),
                            ),
                            rio_backend::sugarloaf::GraphicDataEntry::from_graphic_data(
                                graphic_data,
                            ),
                        );
                    }

                    // Mark the panel dirty: the renderer skips non-dirty
                    // panels, so a bare redraw after the pixels arrive
                    // would no-op and leave the image blank until the
                    // next unrelated damage.
                    if let Some(ctx_item) =
                        route.window.screen.ctx_mut().get_by_route_id(route_id)
                    {
                        ctx_item.val.renderable_content.pending_update.set_dirty();
                    }

                    // Request a redraw to display the updated graphics
                    route.request_redraw();
                }
            }
            RioEventType::Rio(RioEvent::PrepareUpdateConfig) => {
                let timer_id = TimerId::new(Topic::UpdateConfig, 0);
                let event = EventPayload::new(
                    RioEventType::Rio(RioEvent::UpdateConfig),
                    window_id,
                );

                if !self.scheduler.scheduled(timer_id) {
                    self.scheduler.schedule(
                        event,
                        Duration::from_millis(250),
                        false,
                        timer_id,
                    );
                }
            }
            RioEventType::Rio(RioEvent::ReportToAssistant(error)) => {
                if let Some(route) = self.router.routes.get_mut(&window_id) {
                    route.report_error(&error);
                }
            }
            RioEventType::Rio(RioEvent::UpdateConfig) => {
                let (mut config, config_error) =
                    match rio_backend::config::Config::try_load() {
                        Ok(config) => (config, None),
                        Err(error) => {
                            (rio_backend::config::Config::default(), Some(error))
                        }
                    };
                self.overrides.apply(&mut config);

                let has_font_updates = self.config.fonts != config.fonts;
                let has_binding_updates = self.config.bindings != config.bindings;

                let font_library_errors = if has_font_updates {
                    let new_font_library = rio_backend::sugarloaf::font::FontLibrary::new(
                        config.fonts.to_owned(),
                    );
                    *self.router.font_library = new_font_library.0;
                    new_font_library.1
                } else {
                    None
                };

                self.config = config;
                self.title_tracks_size = title_tracks_size(&self.config);

                // Dropping the old manager unregisters its hotkeys, so
                // ToggleQuake binding edits apply without restarting.
                if has_binding_updates {
                    self.setup_quake_hotkey();
                }

                let mut has_checked_adaptive_colors = false;
                for route in self.router.routes.values_mut() {
                    // Apply system theme to ensure colors are consistent
                    if !has_checked_adaptive_colors {
                        let system_theme = event_loop.system_theme();
                        let theme = self
                            .config
                            .force_theme
                            .map(|t| t.to_window_theme())
                            .or(system_theme);
                        update_colors_based_on_theme(&mut self.config, theme);
                        has_checked_adaptive_colors = true;
                    }

                    if has_font_updates {
                        if let Some(ref err) = font_library_errors {
                            route
                                .window
                                .screen
                                .context_manager
                                .report_error_fonts_not_found(
                                    err.fonts_not_found.clone(),
                                );
                        }
                    }

                    route.update_config(
                        &self.config,
                        &self.router.font_library,
                        has_font_updates,
                    );
                    if !self.config.bell.tab_indicator {
                        route.window.screen.context_manager.clear_all_bells();
                    }
                    route.window.configure_window(&self.config);

                    if let Some(error) = &config_error {
                        route.report_error(&error.to_owned().into());
                    } else {
                        route.clear_errors();
                    }

                    route.request_redraw();
                }

                self.router.update_titles();
            }
            RioEventType::Rio(RioEvent::Exit | RioEvent::Quit) => {
                if let Some(route) = self.router.routes.get_mut(&window_id) {
                    if self.config.confirm_before_quit {
                        route.confirm_quit();
                    } else {
                        event_loop.exit();
                    }
                }
            }
            RioEventType::Rio(RioEvent::GlyphProtocolInstalled {
                route_id,
                registry,
            }) => {
                if let Some(route) = self.router.routes.get(&window_id) {
                    route
                        .window
                        .screen
                        .sugarloaf
                        .font_library()
                        .install_glyph_registry(route_id, registry);
                }
            }
            RioEventType::Rio(RioEvent::GlyphProtocolQuery { route_id, cp }) => {
                if let Some(route) = self.router.routes.get_mut(&window_id) {
                    use rio_backend::ansi::glyph_protocol::{
                        format_query_response, QueryStatus,
                    };
                    let library = route.window.screen.sugarloaf.font_library();
                    let in_glossary = library
                        .glyph_registry_for(route_id)
                        .is_some_and(|r| r.contains(cp));
                    let in_system = library.covers_codepoint(cp);
                    let status = QueryStatus::new(in_glossary, in_system);
                    let resp = format_query_response(cp, status);
                    // Any tab, like PtyWrite: a query from a pane in a
                    // background tab still needs its reply (§5.5).
                    if let Some(item) = route
                        .window
                        .screen
                        .context_manager
                        .get_by_route_id(route_id)
                    {
                        item.context_mut().messenger.send_reply(resp.into_bytes());
                    }
                }
            }
            RioEventType::Rio(RioEvent::GlyphProtocolGraphemeQuery {
                route_id,
                cps,
                one_cell,
            }) => {
                if let Some(route) = self.router.routes.get_mut(&window_id) {
                    use rio_backend::ansi::glyph_protocol::{
                        format_grapheme_query_response, QueryStatus,
                    };
                    // A cluster split across cells never draws as one
                    // unit, whatever the font does with it.
                    let status = if one_cell {
                        let screen = &mut route.window.screen;
                        let library = screen.sugarloaf.font_library().clone();
                        screen
                            .grid_rasterizer
                            .grapheme_query_status(&cps, &library, route_id)
                    } else {
                        QueryStatus::Free
                    };
                    let resp = format_grapheme_query_response(&cps, status);
                    // Any tab, like PtyWrite: a query from a pane in a
                    // background tab still needs its reply (§5.5).
                    if let Some(item) = route
                        .window
                        .screen
                        .context_manager
                        .get_by_route_id(route_id)
                    {
                        item.context_mut().messenger.send_reply(resp.into_bytes());
                    }
                }
            }
            RioEventType::Rio(RioEvent::CloseTerminal(route_id)) => {
                if let Some(route) = self.router.routes.get_mut(&window_id) {
                    if self.config.hold
                        && route.window.screen.context_manager.hold_exited(route_id)
                    {
                        route.request_redraw();
                        return;
                    }

                    route
                        .window
                        .screen
                        .sugarloaf
                        .font_library()
                        .remove_glyph_registry(route_id);

                    if route
                        .window
                        .screen
                        .context_manager
                        .should_close_context_manager(
                            route_id,
                            &mut route.window.screen.sugarloaf,
                        )
                    {
                        self.router.routes.remove(&window_id);

                        // Unschedule pending events.
                        self.scheduler.unschedule_window(route_id);

                        if self.router.routes.is_empty() {
                            event_loop.exit();
                        }
                    } else {
                        route.window.screen.refresh_titles();
                        let size = route.window.screen.context_manager.len();
                        route.window.screen.resize_top_or_bottom_line(size);
                    }
                }
            }
            RioEventType::Rio(RioEvent::CursorBlinkingChange) => {
                if let Some(route) = self.router.routes.get_mut(&window_id) {
                    route.request_redraw();
                }
            }
            RioEventType::Rio(RioEvent::CursorBlinkingChangeOnRoute(route_id)) => {
                if let Some(route) = self.router.routes.get_mut(&window_id) {
                    if route_id == route.window.screen.ctx().current_route() {
                        // Cursor blink toggles the cursor sprite (a
                        // separate quad), not cell content — so we
                        // signal `CursorOnly` and the GPU emit skips
                        // per-row rebuild while the cursor uniform
                        // updates downstream.
                        route
                            .window
                            .screen
                            .ctx_mut()
                            .current_mut()
                            .renderable_content
                            .pending_update
                            .set_terminal_damage(
                                rio_backend::event::TerminalDamage::CursorOnly,
                            );

                        route.request_redraw();
                    }
                }
            }
            RioEventType::Rio(RioEvent::ProgressReport(report)) => {
                if let Some(route) = self.router.routes.get_mut(&window_id) {
                    if let Some(island) = &mut route.window.screen.renderer.island {
                        let state = report.state;
                        island.set_progress_report(report);
                        route.request_overlay_redraw();

                        let timer_id = TimerId::new(
                            Topic::ProgressTimeout,
                            u64::from(window_id) as usize,
                        );
                        self.scheduler.unschedule(timer_id);
                        if state != rio_backend::event::ProgressState::Remove {
                            self.scheduler.schedule(
                                EventPayload::new(
                                    RioEventType::Rio(RioEvent::Render),
                                    window_id,
                                ),
                                PROGRESS_BAR_TIMEOUT,
                                false,
                                timer_id,
                            );
                        }
                    }
                }
            }
            RioEventType::Rio(RioEvent::SelectionScrollTick) => {
                if let Some(route) = self.router.routes.get_mut(&window_id) {
                    route.window.screen.selection_scroll_tick();
                    route.request_redraw();
                }
            }
            RioEventType::Rio(RioEvent::Bell(route_id)) => {
                self.ring_bell(window_id, route_id);
            }
            RioEventType::Rio(RioEvent::CommandFinished {
                route_id,
                exit_status,
                duration,
            }) => {
                self.handle_command_finished(window_id, route_id, exit_status, duration);
            }
            RioEventType::Rio(RioEvent::DesktopNotification { title, body }) => {
                self.handle_desktop_notification(&title, &body);
            }
            RioEventType::Rio(RioEvent::PrepareRender(millis)) => {
                if let Some(route) = self.router.routes.get(&window_id) {
                    let timer_id = TimerId::new(
                        Topic::Render,
                        route.window.screen.ctx().current_route(),
                    );
                    let event =
                        EventPayload::new(RioEventType::Rio(RioEvent::Render), window_id);

                    if !self.scheduler.scheduled(timer_id) {
                        self.scheduler.schedule(
                            event,
                            Duration::from_millis(millis),
                            false,
                            timer_id,
                        );
                    }
                }
            }
            RioEventType::Rio(RioEvent::PrepareRenderOnRoute(millis, route_id)) => {
                let timer_id = TimerId::new(Topic::ScheduledRenderRoute, route_id);
                let event = EventPayload::new(
                    RioEventType::Rio(RioEvent::RenderRoute(route_id)),
                    window_id,
                );

                if !self.scheduler.scheduled(timer_id) {
                    self.scheduler.schedule(
                        event,
                        Duration::from_millis(millis),
                        false,
                        timer_id,
                    );
                }
            }
            RioEventType::Rio(RioEvent::BlinkCursor(millis, route_id)) => {
                let timer_id = TimerId::new(Topic::CursorBlinking, route_id);
                let event = EventPayload::new(
                    RioEventType::Rio(RioEvent::CursorBlinkingChangeOnRoute(route_id)),
                    window_id,
                );

                if !self.scheduler.scheduled(timer_id) {
                    self.scheduler.schedule(
                        event,
                        Duration::from_millis(millis),
                        false,
                        timer_id,
                    );
                }
            }
            RioEventType::Rio(RioEvent::Title(route_id, title)) => {
                self.handle_title_change(window_id, route_id, Some(&title));
            }
            RioEventType::Rio(RioEvent::CurrentDirectoryChanged(route_id)) => {
                self.handle_title_change(window_id, route_id, None);
            }
            RioEventType::Rio(RioEvent::SyncWindowTitle) => {
                if let Some(route) = self.router.routes.get_mut(&window_id) {
                    route.sync_window_title();
                }
            }
            RioEventType::Rio(RioEvent::TitleWithSubtitle(title, subtitle)) => {
                if let Some(route) = self.router.routes.get_mut(&window_id) {
                    route.set_window_title(&title);
                    route.set_window_subtitle(&subtitle);
                }
            }
            RioEventType::Rio(RioEvent::MouseCursorDirty) => {
                if let Some(route) = self.router.routes.get_mut(&window_id) {
                    route.window.screen.reset_mouse();
                }
            }
            RioEventType::Rio(RioEvent::Scroll(scroll)) => {
                if let Some(route) = self.router.routes.get_mut(&window_id) {
                    let mut terminal = route
                        .window
                        .screen
                        .context_manager
                        .current_mut()
                        .terminal
                        .lock();
                    terminal.scroll_display(scroll);
                    drop(terminal);
                }
            }
            RioEventType::Rio(RioEvent::ClipboardLoad(
                route_id,
                clipboard_type,
                format,
            )) => {
                let Router {
                    routes, clipboard, ..
                } = &mut self.router;
                if let Some(route) = routes.get_mut(&window_id) {
                    // `!focus_seen` mirrors the render gates: a window
                    // that never received a focus event yet (created in
                    // the background) must not have OSC 52 silently
                    // dropped by an is_focused that never initialized.
                    // A declined query is still settled, with no bytes:
                    // the terminal raised its fence when it parsed the
                    // query, and only the reply lowers it. Sending
                    // nothing would route every later reply through
                    // this thread for good.
                    let text = if route.window.is_focused || !route.window.focus_seen {
                        format(clipboard.get(clipboard_type).as_str()).into_bytes()
                    } else {
                        Vec::new()
                    };
                    // Route the paste back to the panel that asked for it
                    // (OSC 52 reply), not whichever panel happens to be
                    // focused now.
                    if let Some(item) = route
                        .window
                        .screen
                        .context_manager
                        .get_by_route_id(route_id)
                    {
                        item.val.messenger.send_reply(text);
                    }
                }
            }
            RioEventType::Rio(RioEvent::ClipboardStore(clipboard_type, content)) => {
                let Router {
                    routes, clipboard, ..
                } = &mut self.router;
                if let Some(route) = routes.get_mut(&window_id) {
                    if route.window.is_focused || !route.window.focus_seen {
                        clipboard.set(clipboard_type, content);
                    }
                }
            }
            RioEventType::Rio(RioEvent::FocusReport(route_id, _)) => {
                if let Some(route) = self.router.routes.get_mut(&window_id) {
                    if let Some(item) = route
                        .window
                        .screen
                        .context_manager
                        .get_by_route_id(route_id)
                    {
                        // Read and written under the lock, like the
                        // context manager's own reports, so a tab switch
                        // between the program's request and this reply
                        // cannot leave it with a stale state.
                        let terminal = item.val.terminal.lock();
                        item.val
                            .messenger
                            .send_write(terminal.focus_report().as_bytes());
                    }
                }
            }
            RioEventType::Rio(RioEvent::PtyWrite(route_id, text)) => {
                if let Some(route) = self.router.routes.get_mut(&window_id) {
                    // Route reply bytes (CSI / OSC responses) back to the
                    // PTY of the panel that emitted them, not whichever
                    // panel happens to be focused. A panel with a PTY
                    // thread writes its replies there; this is reached
                    // for terminals driven without one, and for the
                    // replies behind a query only this thread answers,
                    // which keep their order by taking the same path
                    // and are passed back as answers, so the terminal
                    // knows when it has every one of them.
                    if let Some(item) = route
                        .window
                        .screen
                        .context_manager
                        .get_by_route_id(route_id)
                    {
                        item.val.messenger.send_reply(text.into_bytes());
                    }
                }
            }
            RioEventType::Rio(RioEvent::TextAreaSizeRequest(route_id, format)) => {
                if let Some(route) = self.router.routes.get_mut(&window_id) {
                    if let Some(item) = route
                        .window
                        .screen
                        .context_manager
                        .get_by_route_id(route_id)
                    {
                        let dimension = item.val.dimension;
                        let text = format(crate::renderer::utils::terminal_dimensions(
                            &dimension,
                        ));
                        item.val.messenger.send_reply(text.into_bytes());
                    }
                }
            }
            RioEventType::Rio(RioEvent::ColorRequest(route_id, index, format)) => {
                if let Some(route) = self.router.routes.get_mut(&window_id) {
                    // A terminal given the palette answers color queries
                    // itself with this same precedence; this is reached
                    // for one without it. Read the originating panel's
                    // terminal colors and route the reply back to that
                    // same panel: overrides via OSC 4 / OSC 10-19 are
                    // per-context, so reading from `current()` would
                    // mis-report when the user has focused a different
                    // split mid-flight.
                    let renderer_color = route.window.screen.renderer.colors[index];
                    let Some(item) = route
                        .window
                        .screen
                        .context_manager
                        .get_by_route_id(route_id)
                    else {
                        return;
                    };
                    let terminal = item.val.terminal.lock();
                    let color: Option<ColorRgb> = match terminal.colors()[index] {
                        Some(color) => Some(ColorRgb::from_color_arr(color)),
                        // Ignore cursor color requests unless it was changed.
                        None if index
                            == crate::crosswords::NamedColor::Cursor as usize =>
                        {
                            None
                        }
                        None => Some(ColorRgb::from_color_arr(renderer_color)),
                    };
                    drop(terminal);

                    // An ignored query is still settled, with no bytes.
                    let text = color.map(|c| format(c).into_bytes()).unwrap_or_default();
                    item.val.messenger.send_reply(text);
                }
            }
            RioEventType::Rio(RioEvent::CreateWindow) => {
                self.router.create_window(
                    event_loop,
                    self.event_proxy.clone(),
                    &self.config,
                    None,
                    self.app_id.as_deref(),
                );
            }
            RioEventType::Rio(RioEvent::ToggleQuake) => {
                self.toggle_quake_window(event_loop);
            }
            #[cfg(target_os = "macos")]
            RioEventType::Rio(RioEvent::CreateNativeTab(working_dir_overwrite)) => {
                if let Some(route) = self.router.routes.get(&window_id) {
                    // This case happens only for native tabs
                    // every time that a new tab is created through context
                    // it also reaches for the foreground process path if
                    // config.use_current_path is true
                    // For these case we need to make a workaround
                    let config = if working_dir_overwrite.is_some() {
                        rio_backend::config::Config {
                            working_dir: working_dir_overwrite,
                            ..self.config.clone()
                        }
                    } else {
                        self.config.clone()
                    };

                    self.router.create_native_tab(
                        event_loop,
                        self.event_proxy.clone(),
                        &config,
                        Some(&route.window.winit_window.tabbing_identifier()),
                        None,
                    );
                }
            }
            RioEventType::Rio(RioEvent::CreateConfigEditor) => {
                if self.config.navigation.open_config_with_split {
                    self.router.open_config_split(&self.config);
                } else {
                    self.router.open_config_window(
                        event_loop,
                        self.event_proxy.clone(),
                        &self.config,
                    );
                }
            }
            #[cfg(target_os = "macos")]
            RioEventType::Rio(RioEvent::CloseWindow) => {
                self.router.routes.remove(&window_id);
                if self.router.routes.is_empty() && !self.config.confirm_before_quit {
                    event_loop.exit();
                }
            }
            #[cfg(target_os = "macos")]
            RioEventType::Rio(RioEvent::SelectNativeTabByIndex(tab_index)) => {
                if let Some(route) = self.router.routes.get_mut(&window_id) {
                    route.window.winit_window.select_tab_at_index(tab_index);
                }
            }
            #[cfg(target_os = "macos")]
            RioEventType::Rio(RioEvent::SelectNativeTabLast) => {
                if let Some(route) = self.router.routes.get_mut(&window_id) {
                    route
                        .window
                        .winit_window
                        .select_tab_at_index(route.window.winit_window.num_tabs() - 1);
                }
            }
            #[cfg(target_os = "macos")]
            RioEventType::Rio(RioEvent::SelectNativeTabNext) => {
                if let Some(route) = self.router.routes.get_mut(&window_id) {
                    route.window.winit_window.select_next_tab();
                }
            }
            #[cfg(target_os = "macos")]
            RioEventType::Rio(RioEvent::SelectNativeTabPrev) => {
                if let Some(route) = self.router.routes.get_mut(&window_id) {
                    route.window.winit_window.select_previous_tab();
                }
            }
            #[cfg(target_os = "macos")]
            RioEventType::Rio(RioEvent::Hide) => {
                event_loop.hide_application();
            }
            #[cfg(target_os = "macos")]
            RioEventType::Rio(RioEvent::HideOtherApplications) => {
                event_loop.hide_other_applications();
            }
            RioEventType::Rio(RioEvent::Minimize(set_minimize)) => {
                if let Some(route) = self.router.routes.get_mut(&window_id) {
                    route.window.winit_window.set_minimized(set_minimize);
                }
            }
            RioEventType::Rio(RioEvent::ToggleFullScreen) => {
                if let Some(route) = self.router.routes.get_mut(&window_id) {
                    match route.window.winit_window.fullscreen() {
                        None => route
                            .window
                            .winit_window
                            .set_fullscreen(Some(Fullscreen::Borderless(None))),
                        _ => route.window.winit_window.set_fullscreen(None),
                    }
                }
            }
            RioEventType::Rio(RioEvent::ToggleAppearanceTheme) => {
                if let Some(route) = self.router.routes.get_mut(&window_id) {
                    use rio_backend::config::theme::AppearanceTheme;
                    let current = self
                        .config
                        .force_theme
                        .or_else(|| {
                            route
                                .window
                                .winit_window
                                .theme()
                                .map(AppearanceTheme::from_window_theme)
                        })
                        .unwrap_or(AppearanceTheme::Dark);
                    let toggled = current.toggled();
                    self.config.force_theme = Some(toggled);
                    update_colors_based_on_theme(
                        &mut self.config,
                        Some(toggled.to_window_theme()),
                    );
                    route.window.screen.update_config(
                        &self.config,
                        &self.router.font_library,
                        false,
                    );
                    route.window.configure_window(&self.config);
                }
            }
            RioEventType::Rio(RioEvent::ColorChange(route_id, index, color)) => {
                if let Some(route) = self.router.routes.get_mut(&window_id) {
                    let screen = &mut route.window.screen;
                    // Background color is index 1 relative to NamedColor::Foreground
                    if index == NamedColor::Foreground as usize + 1 {
                        let grid = screen.context_manager.current_grid_mut();
                        // The event carries a `route_id: usize` (global
                        // counter). `ContextGrid::get_mut` is keyed on
                        // taffy `NodeId` — a different identifier space,
                        // so `get_mut(route_id.into())` effectively
                        // never matches. Look the panel up by its
                        // actual route id.
                        if let Some(context_item) = grid.get_by_route_id(route_id) {
                            use crate::context::renderable::BackgroundState;
                            context_item.context_mut().renderable_content.background =
                                Some(match color {
                                    Some(c) => BackgroundState::Set(c.to_wgpu()),
                                    None => BackgroundState::Reset,
                                });
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn open_service(
        &mut self,
        event_loop: &ActiveEventLoop,
        new_window: bool,
        directories: Vec<String>,
    ) {
        for directory in directories {
            if new_window || self.router.routes.is_empty() {
                let config = rio_backend::config::Config {
                    working_dir: Some(directory),
                    ..self.config.clone()
                };
                self.router.create_window(
                    event_loop,
                    self.event_proxy.clone(),
                    &config,
                    None,
                    self.app_id.as_deref(),
                );
            } else {
                self.open_service_tab(event_loop, directory);
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn open_urls(&mut self, active_event_loop: &ActiveEventLoop, urls: Vec<String>) {
        if !self.config.navigation.is_native() {
            let config = &self.config;
            for url in urls {
                self.router.create_window(
                    active_event_loop,
                    self.event_proxy.clone(),
                    config,
                    Some(url),
                    self.app_id.as_deref(),
                );
            }
            return;
        }

        let mut tab_id = None;

        // In case only have one window
        for route in self.router.routes.values() {
            if tab_id.is_none() {
                tab_id = Some(route.window.winit_window.tabbing_identifier());
            }

            if route.window.is_focused {
                tab_id = Some(route.window.winit_window.tabbing_identifier());
                break;
            }
        }

        if tab_id.is_some() {
            let config = &self.config;
            for url in urls {
                self.router.create_native_tab(
                    active_event_loop,
                    self.event_proxy.clone(),
                    config,
                    tab_id.as_deref(),
                    Some(url),
                );
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        // Ignore all events we do not care about.
        if Self::skip_window_event(&event) {
            return;
        }

        // The event loop keys on rio-window's id; the router keys on the
        // core's `WindowId`. Convert once at this boundary.
        let window_id: rio_backend::event::WindowId = window_id.into();

        let route = match self.router.routes.get_mut(&window_id) {
            Some(window) => window,
            None => return,
        };

        match event {
            WindowEvent::CloseRequested => {
                // macOS: Cmd+Q quit confirmation is handled by
                // `applicationShouldTerminate` in rio-window.
                // Windows: per-window close confirmation is handled
                // by `MessageBoxW` in rio-window's WM_CLOSE handler
                // (see `set_confirm_before_quit` plumbing).
                // Either way, by the time we see `CloseRequested`
                // the user has already confirmed — just close.
                if cfg!(any(target_os = "macos", target_os = "windows")) {
                    self.router.routes.remove(&window_id);
                    if self.router.routes.is_empty() {
                        event_loop.exit();
                    }
                    return;
                }

                if self.config.confirm_before_quit {
                    route.confirm_quit();
                    return;
                } else {
                    self.router.routes.remove(&window_id);
                }

                if self.router.routes.is_empty() {
                    event_loop.exit();
                }
            }

            WindowEvent::ModifiersChanged(modifiers) => {
                route.window.screen.set_modifiers(modifiers);

                // Hint mods (cmd on macOS) are pressed with the pointer
                // already parked over the link, and `CursorMoved` only
                // recomputes hints when the pointer crosses a cell
                // boundary. Without refreshing here the link is never
                // highlighted, so the click that follows has nothing to
                // activate. The set half only runs with the pointer inside
                // the text area (a clamped chrome position must not light
                // up a link it is not over), but the clear half always
                // runs: a highlight left behind would outlive its modifier
                // and hijack the next plain click.
                if route.path == RoutePath::Terminal
                    && (if route.window.screen.mouse.inside_text_area {
                        route.window.screen.update_highlighted_hints()
                    } else {
                        route.window.screen.clear_highlighted_hint()
                    })
                {
                    route
                        .window
                        .winit_window
                        .set_cursor(route.window.screen.mouse_cursor_icon());
                    route.window.screen.context_manager.request_render();
                }
            }

            WindowEvent::MouseInput { state, button, .. } => {
                if route.path != RoutePath::Terminal
                    || route.window.screen.renderer.confirm_quit.is_active()
                    || route.window.screen.renderer.confirm_paste.is_active()
                {
                    #[cfg(target_os = "macos")]
                    if state == ElementState::Pressed
                        && button == MouseButton::Left
                        && route.window.screen.allow_manual_dragging
                    {
                        use crate::renderer::island::ISLAND_HEIGHT;
                        let scale = route.window.screen.sugarloaf.scale_factor();
                        if route.window.screen.mouse.y <= (ISLAND_HEIGHT * scale) as f64 {
                            let _ = route.window.winit_window.drag_window();
                        }
                    }
                    if state == ElementState::Pressed {
                        let _ = route.window.screen.take_chrome_press();
                    } else {
                        // The release goes where the terminal cannot act on
                        // it: the press it ends is over.
                        route.window.screen.mouse.release_lost(button);
                        if button == MouseButton::Left {
                            // A release swallowed here must also drop the
                            // hint latch, or a later chrome-consumed press
                            // would release against a hint it never landed
                            // on.
                            route.window.screen.mouse.hint_click_latched = None;
                            if let Some(ref mut island) =
                                route.window.screen.renderer.island
                            {
                                island.cancel_drag();
                            }
                            route.window.screen.renderer.scrollbar.end_drag();
                            if route.window.screen.context_manager.end_border_drag() {
                                route.window.winit_window.set_cursor(CursorIcon::Default);
                            }
                        }
                    }
                    return;
                }

                if self.config.hide_cursor_when_typing {
                    route.window.winit_window.set_cursor_visible(true);
                }

                route.window.screen.mouse.set_button_state(button, state);

                match state {
                    ElementState::Pressed => {
                        // Calculate time since the last click to handle double/triple clicks.
                        // Do this early so island clicks can use the click state
                        let now = Instant::now();
                        let elapsed =
                            now - route.window.screen.mouse.last_click_timestamp;
                        route.window.screen.mouse.last_click_timestamp = now;

                        let threshold = crate::constants::MULTI_CLICK_THRESHOLD;
                        let mouse = &route.window.screen.mouse;
                        route.window.screen.mouse.click_state = match mouse.click_state {
                            // Reset click state if button has changed.
                            _ if button != mouse.last_click_button => {
                                route.window.screen.mouse.last_click_button = button;
                                ClickState::Click
                            }
                            ClickState::Click if elapsed < threshold => {
                                ClickState::DoubleClick
                            }
                            ClickState::DoubleClick if elapsed < threshold => {
                                ClickState::TripleClick
                            }
                            _ => ClickState::Click,
                        };

                        // Nothing an earlier press of this button left behind
                        // carries into this one; a press that lands on the
                        // grid or with the application says so below.
                        route.window.screen.mouse.begin_press(button);

                        let chrome_press = route.window.screen.take_chrome_press();

                        if let MouseButton::Left = button {
                            // A press on a panel border starts a divider drag.
                            {
                                let mx = route.window.screen.mouse.x as f32;
                                let my = route.window.screen.mouse.y as f32;
                                if route
                                    .window
                                    .screen
                                    .context_manager
                                    .begin_border_drag(mx, my)
                                    .is_some()
                                {
                                    return;
                                }
                            }

                            if route.window.screen.handle_assistant_click() {
                                route.request_redraw();
                                return;
                            }

                            if route
                                .window
                                .screen
                                .handle_palette_click(&mut self.router.clipboard)
                            {
                                route.request_redraw();
                                return;
                            }

                            if route
                                .window
                                .screen
                                .handle_search_click(&mut self.router.clipboard)
                            {
                                route.request_redraw();
                                return;
                            }

                            let handled_by_island =
                                route.window.screen.handle_island_click(
                                    &route.window.winit_window,
                                    &mut self.router.clipboard,
                                    false,
                                    chrome_press,
                                );

                            if handled_by_island {
                                route.request_redraw();
                                return;
                            }

                            #[cfg(target_os = "macos")]
                            if route.window.screen.allow_manual_dragging {
                                use crate::renderer::island::ISLAND_HEIGHT;
                                let scale = route.window.screen.sugarloaf.scale_factor();
                                if route.window.screen.mouse.y
                                    <= (ISLAND_HEIGHT * scale) as f64
                                {
                                    route
                                        .window
                                        .screen
                                        .start_window_drag(&route.window.winit_window);
                                }
                            }

                            if route.window.screen.handle_scrollbar_click() {
                                route.request_redraw();
                                return;
                            }
                        } else if let MouseButton::Right = button {
                            let handled_by_island =
                                route.window.screen.handle_island_click(
                                    &route.window.winit_window,
                                    &mut self.router.clipboard,
                                    true,
                                    chrome_press,
                                );

                            if handled_by_island {
                                route.request_redraw();
                                return;
                            }
                        }

                        // Always try panel switching first: if the click
                        // targets a different panel, switch to it regardless
                        // of mouse mode (e.g. neovim capturing clicks).
                        //
                        // A left click on a highlighted hint bypasses mouse
                        // reporting the same way shift does: the hint's mods
                        // are held, so the user is following the link, not
                        // clicking inside the application. The hint itself is
                        // latched for the release handler: re-evaluating
                        // there would split a press from its release when
                        // the modifier changes mid-click, and the release
                        // must know which hint the press landed on.
                        let latched = if button == MouseButton::Left {
                            route.window.screen.highlighted_hint().cloned()
                        } else {
                            None
                        };
                        let hint_click = latched.is_some();
                        if button == MouseButton::Left {
                            route.window.screen.mouse.hint_click_latched = latched;
                        }

                        if route.window.screen.select_current_based_on_mouse() {
                            route.request_redraw();
                        } else if !route.window.screen.modifiers.state().shift_key()
                            && !hint_click
                            && route.window.screen.mouse_mode()
                        {
                            // Process mouse press before bindings to update the `click_state`.
                            route.window.screen.mouse.click_state = ClickState::None;

                            // The protocols carry three buttons.
                            let Some(code) = crate::mouse::report_code(button) else {
                                return;
                            };

                            // The press goes with the application only when it
                            // was sent: one in the scrollback is dropped, and
                            // its drag and release must not follow it.
                            if route
                                .window
                                .screen
                                .mouse_report(code, ElementState::Pressed)
                            {
                                route.window.screen.mouse.press_lands(
                                    button,
                                    crate::mouse::PressTarget::Application,
                                );
                            }

                            route.window.screen.process_mouse_bindings(
                                button,
                                &mut self.router.clipboard,
                            );
                        } else {
                            // Load mouse point, treating message bar and padding as the closest square.
                            let display_offset = route.window.screen.display_offset();

                            // The press landed on the grid: held and moved,
                            // it selects (the right button extends), and its
                            // release copies. A click on a hint is a click and
                            // nothing more, so a pointer that drifts a cell
                            // before the release doesn't turn the link into a
                            // selection.
                            if matches!(button, MouseButton::Left | MouseButton::Right)
                                && !hint_click
                            {
                                route
                                    .window
                                    .screen
                                    .mouse
                                    .press_lands(button, crate::mouse::PressTarget::Grid);
                            }

                            if let MouseButton::Left = button {
                                let pos =
                                    route.window.screen.mouse_position(display_offset);
                                route
                                    .window
                                    .screen
                                    .on_left_click(pos, &mut self.router.clipboard);
                            }

                            route.request_redraw();
                        }
                        route
                            .window
                            .screen
                            .process_mouse_bindings(button, &mut self.router.clipboard);
                    }
                    ElementState::Released => {
                        // Where the press of this button went; the release
                        // follows it. Taken on every release, so one that
                        // returns early below leaves nothing for the next.
                        let press = route.window.screen.mouse.take_press(button);

                        // Stop selection auto-scroll on button release.
                        if let MouseButton::Left | MouseButton::Right = button {
                            let scroll_timer_id =
                                route.window.screen.ctx().current_route();
                            let timer_id =
                                TimerId::new(Topic::SelectionScrolling, scroll_timer_id);
                            self.scheduler.unschedule(timer_id);
                        }

                        // First, before any early return below: a release
                        // always ends its press.
                        if button == MouseButton::Left {
                            route.window.screen.copy_selection_of_press(
                                press,
                                &mut self.router.clipboard,
                            );
                        }

                        if button == MouseButton::Left
                            && route
                                .window
                                .screen
                                .renderer
                                .island
                                .as_ref()
                                .is_some_and(|i| i.is_dragging())
                        {
                            let started = route.window.screen.handle_tab_drag_release();
                            if started {
                                route.request_redraw();
                                return;
                            }
                        }

                        if route.window.screen.renderer.scrollbar.is_dragging() {
                            route.window.screen.handle_scrollbar_release();
                            route.request_redraw();
                            return;
                        }

                        if route.window.screen.context_manager.end_border_drag() {
                            route.window.winit_window.set_cursor(CursorIcon::Default);
                            return;
                        }

                        // Consume the press handler's latched hint so press
                        // and release always take the same path, even when
                        // the hint modifier changed mid-click. The
                        // application never sees one without the other.
                        let latched_hint = if button == MouseButton::Left {
                            route.window.screen.mouse.hint_click_latched.take()
                        } else {
                            None
                        };

                        // The release goes where the press went: to the
                        // application when the press was sent, whatever the
                        // modifiers say now. A selection made with Shift held
                        // is copied even when Shift went up before the
                        // button, and the application never sees a release
                        // without its press. A press sent to a program that
                        // has left mouse mode since gets no release.
                        if press == crate::mouse::PressTarget::Application
                            && route.window.screen.mouse_mode()
                        {
                            if let Some(code) = crate::mouse::report_code(button) {
                                route
                                    .window
                                    .screen
                                    .mouse_report(code, ElementState::Released);
                            }
                            return;
                        }

                        // Releasing a drag selection copies it (with
                        // copy-on-select) and must not activate a hint
                        // sitting under the release point; hints fire on
                        // plain clicks only, when no selection exists.
                        if route.window.screen.selection_is_empty() {
                            if button == MouseButton::Left {
                                // Only a latched press opens a link, and only
                                // when the release lands on the same span the
                                // press did. Mouse mode never turns the drag
                                // into a selection, so without the span check
                                // a press on one link released over another
                                // would open the wrong one; and a press the
                                // chrome consumed (which never latches) must
                                // not open a highlight it never touched. The
                                // latched match is what executes: a modifier
                                // change mid-click can swap which hint config
                                // the same span resolves to.
                                if let Some(latched) = latched_hint {
                                    let same_span = route
                                        .window
                                        .screen
                                        .highlighted_hint()
                                        .is_some_and(|h| {
                                            h.text == latched.text
                                                && h.start == latched.start
                                                && h.end == latched.end
                                        });
                                    if same_span {
                                        route.window.screen.open_latched_hint(
                                            latched,
                                            &mut self.router.clipboard,
                                        );
                                        // Paint the cleared highlight now: an
                                        // action that steals no focus (Copy)
                                        // schedules no frame of its own.
                                        route
                                            .window
                                            .screen
                                            .context_manager
                                            .request_render();
                                    }
                                }
                            }
                        } else if press == crate::mouse::PressTarget::Grid
                            && self.config.copy_on_select.clipboard()
                        {
                            route.window.screen.copy_selection(
                                ClipboardType::Clipboard,
                                &mut self.router.clipboard,
                            );
                        }
                    }
                }
            }

            WindowEvent::CursorLeft { .. } => {
                if route.window.screen.clear_close_button_hover() {
                    route.request_redraw();
                }
            }

            WindowEvent::CursorMoved { position, .. } => {
                if self.config.hide_cursor_when_typing {
                    route.window.winit_window.set_cursor_visible(true);
                }

                let layout = route.window.screen.sugarloaf.window_size();

                // Keep f64 precision all the way to the cell-grid
                // divide. The old `as usize` cast here dropped
                // subpixel info from HiDPI events.
                let x = position.x.clamp(0.0, (layout.width as i32 - 1) as f64);
                let y = position.y.clamp(0.0, (layout.height as i32 - 1) as f64);

                route.window.screen.mouse.x = x;
                route.window.screen.mouse.y = y;
                route.window.screen.mouse.raw_y = position.y;

                if route.path != RoutePath::Terminal
                    || route.window.screen.renderer.confirm_quit.is_active()
                    || route.window.screen.renderer.confirm_paste.is_active()
                {
                    route.window.winit_window.set_cursor(CursorIcon::Default);
                    return;
                }

                // Handle assistant overlay hover
                if route.window.screen.renderer.assistant.is_active() {
                    let scale = route.window.screen.sugarloaf.scale_factor();
                    let win_w = route.window.screen.sugarloaf.window_size().width;
                    let mx = x as f32 / scale;
                    let my = y as f32 / scale;
                    if route
                        .window
                        .screen
                        .renderer
                        .assistant
                        .hover(mx, my, win_w, scale)
                    {
                        route.request_overlay_redraw();
                    }

                    if route
                        .window
                        .screen
                        .renderer
                        .assistant
                        .hovered_button()
                        .is_some()
                    {
                        route.window.winit_window.set_cursor(CursorIcon::Pointer);
                    } else {
                        route.window.winit_window.set_cursor(CursorIcon::Default);
                    }
                    return;
                }

                // Handle command palette hover
                if route.window.screen.renderer.command_palette.is_enabled() {
                    let scale = route.window.screen.sugarloaf.scale_factor();
                    let win_w = route.window.screen.sugarloaf.window_size().width;
                    let mx = x as f32 / scale;
                    let my = y as f32 / scale;
                    if route
                        .window
                        .screen
                        .renderer
                        .command_palette
                        .hover(mx, my, win_w, scale)
                    {
                        route.request_overlay_redraw();
                    }
                    route.window.winit_window.set_cursor(CursorIcon::Default);
                    return;
                }

                // Handle search overlay hover
                if route.window.screen.renderer.search.is_active() {
                    let scale = route.window.screen.sugarloaf.scale_factor();
                    let win_w = route.window.screen.sugarloaf.window_size().width;
                    let mx = x as f32 / scale;
                    let my = y as f32 / scale;
                    if route
                        .window
                        .screen
                        .renderer
                        .search
                        .hover(mx, my, win_w, scale)
                    {
                        // UI-only change (hover highlight). `set_dirty`
                        // passes `Renderer::run`'s per-context gate;
                        // the inner damage match hits
                        // `(None, None) => TerminalDamage::Noop` so
                        // no rows rebuild. The search overlay itself
                        // is drawn unconditionally after the per-context
                        // loop in `Renderer::run`.
                        route
                            .window
                            .screen
                            .ctx_mut()
                            .current_mut()
                            .renderable_content
                            .pending_update
                            .set_dirty();
                        route.request_redraw();
                    }
                }

                if route.window.screen.mouse.left_button_state == ElementState::Pressed
                    && route
                        .window
                        .screen
                        .renderer
                        .island
                        .as_ref()
                        .is_some_and(|i| i.is_dragging())
                {
                    let scale = route.window.screen.sugarloaf.scale_factor();
                    route.window.screen.handle_tab_drag_move(x as f32 / scale);
                    route.window.winit_window.set_cursor(CursorIcon::Default);
                    route.request_redraw();
                    return;
                }

                if route.window.screen.update_close_button_hover(x, y) {
                    route.request_redraw();
                }

                // The macOS full-size content view keeps this band as custom
                // window chrome even when hide-if-single hides the island.
                // Other platforms only reserve it while the island is drawn.
                use crate::renderer::island::ISLAND_HEIGHT;
                let scale_factor = route.window.screen.sugarloaf.scale_factor();
                let island_height_px = (ISLAND_HEIGHT * scale_factor) as f64;
                let num_tabs = route.window.screen.ctx().len();
                let nav = &route.window.screen.renderer.navigation;
                if nav.chrome_band_reserved(num_tabs) && y <= island_height_px {
                    route.window.winit_window.set_cursor(CursorIcon::Default);
                    return;
                }

                // Handle scrollbar drag
                if route.window.screen.renderer.scrollbar.is_dragging() {
                    let scale = route.window.screen.sugarloaf.scale_factor();
                    let mouse_y = y as f32 / scale;
                    route.window.screen.handle_scrollbar_drag(mouse_y);
                    route.window.winit_window.set_cursor(CursorIcon::Default);
                    route.request_redraw();
                    return;
                }

                // A divider drag in progress follows the pointer and
                // swallows the motion until it ends, whether or not the
                // grid it moves is the one on screen.
                if let Some(step) = route
                    .window
                    .screen
                    .context_manager
                    .drag_border_to(x as f32, y as f32)
                {
                    if step.visible {
                        // Dragging a split divider displaces panel origins;
                        // that is layout, not cursor travel.
                        route.window.screen.renderer.trail_cursor.snap();
                        let cursor = match step.direction {
                            crate::layout::BorderDirection::Vertical => {
                                CursorIcon::ColResize
                            }
                            crate::layout::BorderDirection::Horizontal => {
                                CursorIcon::RowResize
                            }
                        };
                        route.window.winit_window.set_cursor(cursor);
                        route.window.screen.context_manager.request_render();
                    } else {
                        route.window.winit_window.set_cursor(CursorIcon::Default);
                    }
                    route.request_redraw();
                    return;
                }

                // Check if hovering over a panel border
                {
                    let grid = route.window.screen.context_manager.current_grid();
                    if let Some(border) = grid.find_border_at_position(x as f32, y as f32)
                    {
                        let cursor = match border.direction {
                            crate::layout::BorderDirection::Vertical => {
                                CursorIcon::ColResize
                            }
                            crate::layout::BorderDirection::Horizontal => {
                                CursorIcon::RowResize
                            }
                        };
                        route.window.winit_window.set_cursor(cursor);
                        route.window.screen.mouse.on_border = true;
                        return;
                    }
                }

                // Check if hovering over scrollbar
                if route.window.screen.is_hovering_scrollbar() {
                    route.window.winit_window.set_cursor(CursorIcon::Default);
                    return;
                }

                // Track leaving a border to force cursor reset below
                let was_on_border = route.window.screen.mouse.on_border;
                route.window.screen.mouse.on_border = false;

                // A selection drag near the top or bottom edge scrolls.
                let has_selection = !route.window.screen.selection_is_empty();
                if has_selection && route.window.screen.mouse.is_selecting() {
                    // Only start the timer when the mouse enters the scroll
                    // zone. Once running, the tick reads mouse.raw_y each
                    // iteration so it keeps scrolling after CursorMoved
                    // stops (mouse left window). Cancelled on button release.
                    let delta = route.window.screen.selection_scroll_delta(position.y);
                    if delta != 0 {
                        let scroll_timer_id = route.window.screen.ctx().current_route();
                        let timer_id =
                            TimerId::new(Topic::SelectionScrolling, scroll_timer_id);
                        if !self.scheduler.scheduled(timer_id) {
                            let event = EventPayload::new(
                                RioEventType::Rio(RioEvent::SelectionScrollTick),
                                window_id,
                            );
                            self.scheduler.schedule(
                                event,
                                Duration::from_millis(15),
                                true,
                                timer_id,
                            );
                        }
                    }
                }

                let display_offset = route.window.screen.display_offset();
                let point = route.window.screen.mouse_position(display_offset);

                // Compare *cell* coordinates, not pixel coordinates, so
                // subpixel HiDPI jitter inside the same cell doesn't
                // re-fire hint / OSC-8 / hyperlink work every event.
                let prev_cell = route.window.screen.mouse.last_cell;
                let cell_changed = prev_cell != Some(point);
                route.window.screen.mouse.last_cell = Some(point);

                let inside_text_area = route.window.screen.contains_point(x, y);
                let square_side = route.window.screen.side_by_pos(x);

                // If the cursor hasn't changed cells, do nothing.
                // Force update when transitioning off a border so the cursor resets.
                if !cell_changed
                    && !was_on_border
                    && route.window.screen.mouse.square_side == square_side
                    && route.window.screen.mouse.inside_text_area == inside_text_area
                {
                    return;
                }

                // A held press on the grid is selecting, whatever the
                // modifiers and the mode say now: the drag goes where the
                // press went. A press the chrome took or the application was
                // sent does not select on its way across the grid. Hint and
                // hyperlink highlighting waits while a selection moves, which
                // saves terminal locks and regex matching.
                let is_selecting = route.window.screen.mouse.is_selecting();

                if !is_selecting {
                    let hint_changed = route.window.screen.update_highlighted_hints();
                    route
                        .window
                        .winit_window
                        .set_cursor(route.window.screen.mouse_cursor_icon());

                    if hint_changed {
                        route.window.screen.context_manager.request_render();
                    }
                }

                route.window.screen.mouse.inside_text_area = inside_text_area;
                route.window.screen.mouse.square_side = square_side;

                if is_selecting {
                    let threshold = crate::constants::SELECTION_DRAG_THRESHOLD
                        * route.window.screen.sugarloaf.scale_factor() as f64;
                    if route.window.screen.mouse.drag_has_started(threshold) {
                        route.window.screen.update_selection(point, square_side);
                        route.window.screen.context_manager.request_render();
                    }
                } else if cell_changed && route.window.screen.has_mouse_motion_and_drag()
                {
                    // A drag is reported for a held button whose press was
                    // sent, and for no other: the application never sees a
                    // drag with no press around it, not from a hint click
                    // (never sent), nor from a press the chrome took, nor
                    // after a focus loss released the button while its press
                    // waits for the release. Motion with no button held is
                    // reported as plain motion.
                    let mouse = &route.window.screen.mouse;
                    let dragging =
                        [MouseButton::Left, MouseButton::Middle, MouseButton::Right]
                            .into_iter()
                            .find(|&button| mouse.is_dragging_for_application(button))
                            .and_then(crate::mouse::report_code);
                    let any_held = mouse.any_button_held();
                    if let Some(code) = dragging {
                        route
                            .window
                            .screen
                            .mouse_report(32 + code, ElementState::Pressed);
                    } else if !any_held && route.window.screen.has_mouse_motion() {
                        route.window.screen.mouse_report(35, ElementState::Pressed);
                    }
                }
            }

            WindowEvent::MouseWheel { delta, phase, .. } => {
                if route.path != RoutePath::Terminal
                    || route.window.screen.renderer.confirm_quit.is_active()
                    || route.window.screen.renderer.confirm_paste.is_active()
                {
                    return;
                }

                if self.config.hide_cursor_when_typing {
                    route.window.winit_window.set_cursor_visible(true);
                }

                match delta {
                    MouseScrollDelta::LineDelta(columns, lines) => {
                        // One wheel notch is one line/column. Convert
                        // with the cell size: scroll() divides the
                        // accumulated pixels by it, and converting
                        // with font_size (smaller than a cell) made
                        // single notches floor to zero lines (#1350).
                        let cell =
                            route.window.screen.ctx().current().dimension.dimension;
                        if cell.width > 0.0 && cell.height > 0.0 {
                            let new_scroll_px_x = columns * cell.width;
                            let new_scroll_px_y = lines * cell.height;
                            route
                                .window
                                .screen
                                .scroll(new_scroll_px_x as f64, new_scroll_px_y as f64);
                        }
                    }
                    MouseScrollDelta::PixelDelta(mut lpos) => {
                        match phase {
                            TouchPhase::Started => {
                                // Reset offset to zero.
                                route.window.screen.mouse.accumulated_scroll =
                                    Default::default();
                            }
                            TouchPhase::Moved => {
                                // When the angle between (x, 0) and (x, y) is lower than ~25 degrees
                                // (cosine is larger that 0.9) we consider this scrolling as horizontal.
                                if lpos.x.abs() / lpos.x.hypot(lpos.y) > 0.9 {
                                    lpos.y = 0.;
                                } else {
                                    lpos.x = 0.;
                                }

                                route.window.screen.scroll(lpos.x, lpos.y);
                            }
                            _ => (),
                        }
                    }
                }

                route.request_redraw();
            }

            WindowEvent::KeyboardInput {
                is_synthetic: false,
                event: key_event,
                ..
            } => {
                if route.has_key_wait(&key_event, &mut self.router.clipboard) {
                    if route.path != RoutePath::Terminal
                        && key_event.state == ElementState::Released
                    {
                        // Scheduler must be cleaned after leave the terminal route
                        self.scheduler.unschedule(TimerId::new(
                            Topic::Render,
                            route.window.screen.ctx().current_route(),
                        ));
                    }
                    return;
                }

                route.window.screen.context_manager.set_last_typing();
                route
                    .window
                    .screen
                    .process_key_event(&key_event, &mut self.router.clipboard);
                // `process_key_event` used to call `self.render()` for
                // local-only keystrokes (VI mode, search input, hint
                // mode). Now it just marks `pending_update.set_dirty()`
                // through `mark_dirty`. Request a redraw so the next
                // vsync fires `RedrawRequested` — PTY-bound keystrokes
                // also flow through here but their render is idempotent
                // with the PTY-damage-driven redraw.
                route.request_redraw();

                if key_event.state == ElementState::Released
                    && self.config.hide_cursor_when_typing
                {
                    route.window.winit_window.set_cursor_visible(false);
                }
            }

            WindowEvent::Ime(ime) => {
                // Modal overlays own keyboard input (`modal_owns_input`
                // walks the `has_key_wait` roster): while one is up,
                // composition input must not reach the terminal, but
                // any stored preedit must still CLEAR: a live
                // composition would keep painting into the grid behind
                // the overlay and its key gate would swallow every
                // plain keystroke after the overlay closes. Search
                // stays open to IME (commits route into the search
                // input via `paste`).
                match ime {
                    Ime::Commit(text) => {
                        // Text-input overlays (island rename, palette)
                        // consume commits first, in `has_key_wait`'s
                        // order; other modals swallow them; only a bare
                        // terminal receives the text.
                        if route.overlay_commit_text(&text) {
                            return;
                        }
                        if route.modal_owns_input() {
                            return;
                        }
                        // Don't use bracketed paste for single char input.
                        let bracketed = text.chars().count() > 1;
                        route.window.screen.paste(text, bracketed);
                    }
                    Ime::Preedit(text, cursor_offset) => {
                        let preedit = if text.is_empty() || route.modal_owns_input() {
                            None
                        } else {
                            // The platform's `None` means the IME asked
                            // for a hidden caret (candidate paging),
                            // NOT end-of-text, which arrives as an
                            // explicit offset.
                            let cursor = match cursor_offset {
                                Some((start, _)) => PreeditCursor::Byte(start),
                                None => PreeditCursor::Hidden,
                            };
                            Some(Preedit::new(text, cursor))
                        };

                        // `set_ime_preedit` owns the composing side
                        // effects (scroll snap, selection, dirty mark)
                        // and their search-mode exceptions.
                        if route.window.screen.set_ime_preedit(preedit) {
                            route.request_redraw();
                        }
                    }
                    Ime::Enabled => {
                        route.window.screen.ime.set_enabled(true);
                    }
                    Ime::Disabled => {
                        // Disabling wipes any live preedit (input
                        // source switched mid-composition): mark dirty
                        // and repaint like the Preedit arm, or the
                        // block ghosts on screen until unrelated
                        // damage.
                        let had_preedit = route.window.screen.ime.preedit().is_some();
                        route.window.screen.ime.set_enabled(false);
                        if had_preedit {
                            route.window.screen.mark_dirty();
                            route.request_redraw();
                        }
                    }
                }
            }
            WindowEvent::Touch(touch) => {
                on_touch(
                    route,
                    touch,
                    &mut self.router.clipboard,
                    self.config.copy_on_select,
                );
            }

            WindowEvent::Focused(focused) => {
                if self.config.hide_cursor_when_typing {
                    route.window.winit_window.set_cursor_visible(true);
                }

                let focus_changed = route.window.is_focused != focused;
                route.window.is_focused = focused;
                route.window.focus_seen = true;

                // The release of a divider drag never arrives once the
                // window lost focus, so the drag ends here; the button state
                // follows in `on_focus_change` below.
                if !focused && route.window.screen.context_manager.end_border_drag() {
                    route.window.screen.mouse.hint_click_latched = None;
                    route.window.winit_window.set_cursor(CursorIcon::Default);
                }

                // Focus is a cheap checkpoint to catch backing-scale changes
                // whose ScaleFactorChanged never arrived (sleep/wake display
                // reconfiguration).
                if focused
                    && route
                        .window
                        .screen
                        .reconcile_scale(&route.window.winit_window)
                {
                    route.window.update_vblank_interval();
                    route.request_redraw();
                } else if focus_changed {
                    route.request_redraw();
                }

                route.window.screen.on_focus_change(focused);
            }

            WindowEvent::Occluded(occluded) => {
                let was_occluded = route.window.is_occluded;
                route.window.is_occluded = occluded;

                // If window was occluded and is now visible, mark for one-time render
                if was_occluded && !occluded {
                    route.window.needs_render_after_occlusion = true;
                    // Same checkpoint as focus: the un-occlusion after wake
                    // is often the first event the window receives.
                    if route
                        .window
                        .screen
                        .reconcile_scale(&route.window.winit_window)
                    {
                        route.window.update_vblank_interval();
                    }
                    // An idle terminal produces no PTY traffic to trigger the
                    // deferred post-occlusion render; request it directly.
                    route.request_redraw();
                }
            }

            WindowEvent::ThemeChanged(new_theme) => {
                if self.config.force_theme.is_some() {
                    return;
                }
                update_colors_based_on_theme(&mut self.config, Some(new_theme));
                route.window.screen.update_config(
                    &self.config,
                    &self.router.font_library,
                    false,
                );
                route.window.configure_window(&self.config);
                route.request_redraw();
            }

            WindowEvent::DroppedFile(path) => {
                if route.window.screen.renderer.assistant.is_active() {
                    return;
                }

                let path = crate::platform::shell_escape(&path.to_string_lossy());
                route.window.screen.paste(path + " ", true);
            }

            WindowEvent::Resized(new_size) => {
                if new_size.width == 0 || new_size.height == 0 {
                    return;
                }

                route.window.screen.resize(new_size);
                if self.title_tracks_size {
                    route.window.screen.refresh_titles();
                }
                route.request_redraw();
            }

            WindowEvent::ScaleFactorChanged {
                inner_size_writer: _,
                scale_factor,
            } => {
                let scale = scale_factor as f32;
                route
                    .window
                    .screen
                    .set_scale(scale, route.window.winit_window.inner_size());
                route.window.update_vblank_interval();
                route.request_redraw();
            }

            WindowEvent::RedrawRequested => {
                route.begin_render();

                match route.path {
                    RoutePath::Welcome => {
                        route.window.screen.render_welcome();
                    }
                    RoutePath::Terminal => {
                        if let Some(window_update) = route.window.screen.render() {
                            use crate::context::renderable::{
                                BackgroundState, WindowUpdate,
                            };
                            match window_update {
                                WindowUpdate::Background(bg_state) => {
                                    // for now setting this as allowed because it fails on linux builds
                                    #[allow(unused_variables)]
                                    let bg_color = match bg_state {
                                        BackgroundState::Set(color) => color,
                                        BackgroundState::Reset => {
                                            self.config.colors.background.1
                                        }
                                    };

                                    #[cfg(target_os = "macos")]
                                    {
                                        route.window.winit_window.set_background_color(
                                            bg_color.r, bg_color.g, bg_color.b,
                                            bg_color.a,
                                        );
                                    }

                                    #[cfg(target_os = "windows")]
                                    {
                                        use rio_window::platform::windows::WindowExtWindows;
                                        route
                                            .window
                                            .winit_window
                                            .set_title_bar_background_color(
                                                bg_color.r, bg_color.g, bg_color.b,
                                                bg_color.a,
                                            );
                                    }
                                }
                            }
                        }

                        // Update IME cursor position after rendering to ensure it's current
                        route.window.screen.update_ime_cursor_position_if_needed(
                            &route.window.winit_window,
                        );
                    }
                }

                #[cfg(target_os = "windows")]
                if !route.window.initial_frame_rendered {
                    // Keep the native window cloaked until the first complete
                    // render has been submitted. Uncloaking earlier can expose
                    // the blank native surface during GPU/PTY startup.
                    use rio_window::platform::windows::WindowExtWindows;
                    route.window.winit_window.set_cloaked(false);
                    route.window.initial_frame_rendered = true;
                }

                // let duration = start.elapsed();
                // println!("Time elapsed in render() is: {:?}", duration);
                // }

                // Game mode = unlocked framerate, so keep the event loop
                // spinning. Every other case is vsync-paced: a
                // `request_redraw` tells winit to deliver
                // `RedrawRequested` at the next platform vsync, and the
                // OS parks the thread until that event arrives. Busy-
                // polling between vsyncs here would burn CPU without
                // delivering more frames.
                if self.config.renderer.strategy.is_game() {
                    route.request_redraw();
                    event_loop.set_control_flow(ControlFlow::Poll);
                } else {
                    if route
                        .window
                        .screen
                        .ctx()
                        .current()
                        .renderable_content
                        .pending_update
                        .is_dirty()
                    {
                        route.request_redraw();
                    }
                    event_loop.set_control_flow(ControlFlow::Wait);
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // A confirmed quit can be set from any input path (keys today,
        // a future mouse or menu handler tomorrow); honoring it here,
        // once per event batch, keeps the exit independent of which
        // handler set it. exiting() then drops every route.
        if self
            .router
            .routes
            .values()
            .any(|route| route.quit_requested)
        {
            event_loop.exit();
            return;
        }
        let mut next_wake = self.scheduler.update();

        // Fallback for a non-default launch that received no service
        // request: create the initial window after the short startup wait.
        #[cfg(target_os = "macos")]
        if let Some(deadline) = self.deferred_initial_window_deadline.take() {
            if self.router.routes.is_empty() {
                if Instant::now() >= deadline {
                    self.router.create_window(
                        event_loop,
                        self.event_proxy.clone(),
                        &self.config,
                        None,
                        self.app_id.as_deref(),
                    );
                } else {
                    self.deferred_initial_window_deadline = Some(deadline);
                    next_wake =
                        Some(next_wake.map_or(deadline, |wake| wake.min(deadline)));
                }
            }
        }

        let control_flow = match next_wake {
            Some(instant) => ControlFlow::WaitUntil(instant),
            None => ControlFlow::Wait,
        };
        event_loop.set_control_flow(control_flow);
    }

    fn open_config(&mut self, event_loop: &ActiveEventLoop) {
        if self.config.navigation.open_config_with_split {
            self.router.open_config_split(&self.config);
        } else {
            self.router.open_config_window(
                event_loop,
                self.event_proxy.clone(),
                &self.config,
            );
        }
    }

    fn hook_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        key: &rio_window::event::KeyEvent,
        modifiers: &rio_window::event::Modifiers,
    ) {
        let window_id = match self.router.get_focused_route() {
            Some(window_id) => window_id,
            None => return,
        };

        let route = match self.router.routes.get_mut(&window_id) {
            Some(window) => window,
            None => return,
        };

        // For menu-triggered events, we need to temporarily set the correct modifiers
        // since menu events don't trigger ModifiersChanged events.
        let original_modifiers = route.window.screen.modifiers;

        // Use the modifiers passed from the menu action
        route.window.screen.set_modifiers(*modifiers);

        // Process the key event
        route
            .window
            .screen
            .process_key_event(key, &mut self.router.clipboard);

        // Restore the original modifiers
        route.window.screen.set_modifiers(original_modifiers);

        // As for a key from the keyboard: `process_key_event` only marks
        // what changed. A menu paste held for confirmation writes nothing
        // to the shell, so no output would redraw the dialog.
        route.request_redraw();
    }

    // Emitted when the event loop is being shut down.
    // This is irreversible - if this event is emitted, it is guaranteed to be the last event that gets emitted.
    // You generally want to treat this as an “do on quit” event.
    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        // Ensure that all the windows are dropped, so the destructors for
        // Renderer and contexts ran.
        self.router.routes.clear();

        // SAFETY: The clipboard must be dropped before the event loop, so
        // replace it with a safe no-op placeholder.
        self.router.clipboard = Clipboard::new_nop();

        std::process::exit(0);
    }
}

#[cfg(all(
    feature = "audio",
    not(target_os = "macos"),
    not(target_os = "windows")
))]
fn play_bell_sound() -> Result<(), Box<dyn Error>> {
    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .ok_or("No output device available")?;

    let config = device.default_output_config()?;

    match config.sample_format() {
        cpal::SampleFormat::F32 => run_bell::<f32>(&device, &config.into()),
        cpal::SampleFormat::I16 => run_bell::<i16>(&device, &config.into()),
        cpal::SampleFormat::U16 => run_bell::<u16>(&device, &config.into()),
        _ => Err("Unsupported sample format".into()),
    }
}

#[cfg(all(
    feature = "audio",
    not(target_os = "macos"),
    not(target_os = "windows")
))]
fn run_bell<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
) -> Result<(), Box<dyn Error>>
where
    T: cpal::Sample + cpal::SizedSample + cpal::FromSample<f32>,
{
    let sample_rate = config.sample_rate.0 as f32;
    let channels = config.channels as usize;
    let duration_secs = crate::constants::BELL_DURATION.as_secs_f32();
    let total_samples = (sample_rate * duration_secs) as usize;

    let mut sample_clock = 0f32;
    let mut samples_played = 0usize;

    let stream = device.build_output_stream(
        config,
        move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
            for frame in data.chunks_mut(channels) {
                if samples_played >= total_samples {
                    for sample in frame.iter_mut() {
                        *sample = T::from_sample(0.0);
                    }
                } else {
                    let value = (sample_clock * 440.0 * 2.0 * std::f32::consts::PI
                        / sample_rate)
                        .sin()
                        * 0.2;
                    for sample in frame.iter_mut() {
                        *sample = T::from_sample(value);
                    }
                    sample_clock += 1.0;
                    samples_played += 1;
                }
            }
        },
        |err| log::error!("Audio stream error: {}", err),
        None,
    )?;

    stream.play()?;
    std::thread::sleep(crate::constants::BELL_DURATION);

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::format_duration;
    use std::time::Duration;

    #[test]
    fn durations_list_their_non_zero_units() {
        assert_eq!(format_duration(Duration::from_millis(3_240)), "3s 240ms");
        assert_eq!(format_duration(Duration::from_secs(59)), "59s");
        assert_eq!(format_duration(Duration::from_millis(59_970)), "59s 970ms");
        assert_eq!(format_duration(Duration::from_secs(123)), "2m 3s");
        assert_eq!(format_duration(Duration::from_secs(7_323)), "2h 2m 3s");
        // Milliseconds stay, whatever the magnitude.
        assert_eq!(
            format_duration(Duration::from_millis(7_323_417)),
            "2h 2m 3s 417ms"
        );
        // A zero unit in the middle is left out.
        assert_eq!(format_duration(Duration::from_secs(3_603)), "1h 3s");
        assert_eq!(format_duration(Duration::from_secs(2 * 86_400)), "2d");
        // Rounded to the millisecond; never empty.
        assert_eq!(format_duration(Duration::from_micros(1_000_500)), "1s 1ms");
        assert_eq!(format_duration(Duration::from_micros(400)), "0ms");
    }
}
