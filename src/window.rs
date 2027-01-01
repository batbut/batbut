//! Shows a document in a window.
//!
//! Nothing runs between events: the page is laid out when the width changes and
//! painted when the system asks for it, so an idle window uses no CPU.

use std::error::Error;
use std::num::NonZeroU32;
use std::rc::Rc;

use cosmic_text::{FontSystem, SwashCache};
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, EventLoop, OwnedDisplayHandle};
use winit::window::{Window, WindowId};

use crate::dom::Dom;
use crate::layout::{Layout, layout};
use crate::style::Styles;
use crate::{fonts, paint};

type Surface = softbuffer::Surface<OwnedDisplayHandle, Rc<Window>>;
type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// Opens a window for `dom` and returns once it is closed.
pub fn open(dom: Dom) -> Result<()> {
    let event_loop = EventLoop::new()?;
    let fonts = fonts::system();
    let mut app = App {
        styles: Styles::new(&dom, &fonts),
        dom,
        fonts,
        view: None,
        error: None,
    };
    event_loop.run_app(&mut app)?;
    app.error.map_or(Ok(()), Err)
}

struct App {
    dom: Dom,
    styles: Styles,
    fonts: FontSystem,
    view: Option<View>,
    /// Why the event loop was stopped, if something went wrong.
    error: Option<Box<dyn Error>>,
}

struct View {
    window: Rc<Window>,
    surface: Surface,
    /// With the width and scale it was made for.
    layout: Option<(u32, f64, Layout)>,
    glyph_images: SwashCache,
}

impl View {
    fn new(event_loop: &ActiveEventLoop, dom: &Dom) -> Result<Self> {
        let title = dom.title().unwrap_or_else(|| "batbut".into());
        let attributes = Window::default_attributes().with_title(title);
        let window = Rc::new(event_loop.create_window(attributes)?);
        let context = softbuffer::Context::new(event_loop.owned_display_handle())?;
        let surface = Surface::new(&context, window.clone())?;
        Ok(Self {
            window,
            surface,
            layout: None,
            glyph_images: SwashCache::new(),
        })
    }

    fn draw(&mut self, dom: &Dom, styles: &Styles, fonts: &mut FontSystem) -> Result<()> {
        let size = self.window.inner_size();
        let (Some(width), Some(height)) =
            (NonZeroU32::new(size.width), NonZeroU32::new(size.height))
        else {
            return Ok(()); // Minimized.
        };

        let scale = self.window.scale_factor();
        let layout = match self.layout.take() {
            Some(current) if (current.0, current.1) == (size.width, scale) => current.2,
            old => {
                if old.is_some_and(|(_, old_scale, _)| old_scale != scale) {
                    // Every glyph has a new size, so the old images are useless.
                    self.glyph_images = SwashCache::new();
                }
                layout(dom, styles, fonts, size.width, scale as f32)
            }
        };
        let (_, _, layout) = self.layout.insert((size.width, scale, layout));

        self.surface.resize(width, height)?;
        let mut pixels = self.surface.buffer_mut()?;
        paint::paint(
            layout,
            fonts,
            &mut self.glyph_images,
            &mut pixels,
            size.width,
        );
        self.window.pre_present_notify();
        pixels.present()?;
        Ok(())
    }
}

impl App {
    fn fail(&mut self, event_loop: &ActiveEventLoop, error: Box<dyn Error>) {
        self.error = Some(error);
        event_loop.exit();
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.view.is_none() {
            match View::new(event_loop, &self.dom) {
                Ok(view) => self.view = Some(view),
                Err(error) => self.fail(event_loop, error),
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        let Some(view) = &mut self.view else { return };
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(_) => view.window.request_redraw(),
            WindowEvent::RedrawRequested => {
                if let Err(error) = view.draw(&self.dom, &self.styles, &mut self.fonts) {
                    self.fail(event_loop, error);
                }
            }
            _ => {}
        }
    }
}
