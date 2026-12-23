/// Close Window Example
///
/// Opens two windows, closes the second and keeps rendering the first,
/// then exits on its own. Exercises the teardown of one GPU context
/// while another one is alive in the same process: on NVIDIA + Wayland
/// this used to segfault inside `vkAcquireNextImageKHR`.
use raw_window_handle::{HasDisplayHandle, HasWindowHandle};
use rio_window::application::ApplicationHandler;
use rio_window::dpi::LogicalSize;
use rio_window::event::WindowEvent;
use rio_window::event_loop::{ActiveEventLoop, EventLoop};
use rio_window::window::{Window, WindowAttributes, WindowId};
use sugarloaf::{
    layout::RootStyle, Color, Sugarloaf, SugarloafWindow, SugarloafWindowSize,
};

const CLOSE_SECOND_AT: usize = 30;
const EXIT_AT: usize = 90;

fn main() {
    let event_loop = EventLoop::new().unwrap();
    event_loop.run_app(&mut Application::default()).unwrap();
}

struct Pane {
    // Declared before `window`: the surface must go before the window.
    sugarloaf: Sugarloaf<'static>,
    window: Window,
}

impl Pane {
    fn new(event_loop: &ActiveEventLoop, title: &str) -> Self {
        let attributes = WindowAttributes::default()
            .with_title(title)
            .with_inner_size(LogicalSize::new(400., 300.));
        let window = event_loop.create_window(attributes).unwrap();
        let scale = window.scale_factor() as f32;
        let size = window.inner_size();
        let mut sugarloaf = Sugarloaf::new(
            SugarloafWindow {
                handle: window.window_handle().unwrap().into(),
                display: window.display_handle().unwrap().into(),
                scale,
                size: SugarloafWindowSize {
                    width: size.width as f32,
                    height: size.height as f32,
                },
            },
            sugarloaf::SugarloafRenderer::default(),
            &sugarloaf::font::FontLibrary::default(),
            RootStyle::new(scale, 24., 1.0),
        )
        .expect("Sugarloaf instance should be created");
        sugarloaf.set_background_color(Some(Color {
            r: 0.1,
            g: 0.1,
            b: 0.1,
            a: 1.0,
        }));
        window.request_redraw();
        Pane { sugarloaf, window }
    }
}

#[derive(Default)]
struct Application {
    first: Option<Pane>,
    second: Option<Pane>,
    frames: usize,
}

impl ApplicationHandler for Application {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        self.first = Some(Pane::new(event_loop, "first"));
        self.second = Some(Pane::new(event_loop, "second"));
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        let Some(pane) = [&mut self.first, &mut self.second]
            .into_iter()
            .flatten()
            .find(|pane| pane.window.id() == window_id)
        else {
            return;
        };

        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => {
                pane.sugarloaf.resize(size.width, size.height);
                pane.window.request_redraw();
            }
            WindowEvent::RedrawRequested => {
                let green = [0.0, 1.0, 0.0, 1.0];
                pane.sugarloaf
                    .rect(None, 50., 50., 200., 150., green, 0.0, 0);
                pane.sugarloaf.render();
                pane.window.request_redraw();

                self.frames += 1;
                if self.frames == CLOSE_SECOND_AT {
                    println!("closing the second window");
                    self.second = None;
                } else if self.frames == EXIT_AT {
                    println!("first window kept rendering");
                    event_loop.exit();
                }
            }
            _ => (),
        }
    }
}
