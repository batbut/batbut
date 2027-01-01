//! Shows a document in a window.
//!
//! Nothing runs between events: the page is laid out as far as it is scrolled,
//! and painted when the system asks for it, so an idle window uses no CPU.

use std::error::Error;
use std::num::NonZeroU32;
use std::rc::Rc;

use cosmic_text::SwashCache;
use winit::application::ApplicationHandler;
use winit::event::{ElementState, KeyEvent, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop, OwnedDisplayHandle};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::{Window, WindowId};

use crate::dom::Dom;
use crate::fonts::Fonts;
use crate::layout::Layout;
use crate::paint;
use crate::style::Styles;

type Surface = softbuffer::Surface<OwnedDisplayHandle, Rc<Window>>;
type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// Distances in CSS pixels, like in other browsers.
const WHEEL_STEP: f64 = 100.0;
const ARROW_STEP: f64 = 40.0;
/// Part of the window that Page Down moves by. The rest stays in view.
const PAGE_STEP: f64 = 0.9;
/// How far to lay out below the top of the window, in windows. More than what
/// is visible, so that the scrollbar knows early that there is more.
const LAYOUT_DISTANCE: f32 = 2.0;

/// Opens a window for `dom` and returns once it is closed.
pub fn open(dom: Dom) -> Result<()> {
    let event_loop = EventLoop::new()?;
    let fonts = Fonts::installed().ok_or("no fonts are installed")?;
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
    fonts: Fonts,
    view: Option<View>,
    /// Why the event loop was stopped, if something went wrong.
    error: Option<Box<dyn Error>>,
}

struct View {
    window: Rc<Window>,
    context: softbuffer::Context<OwnedDisplayHandle>,
    /// Not there while the window is minimized, because it is large.
    surface: Option<Surface>,
    /// With the width and scale it was made for.
    layout: Option<(u32, f64, Layout)>,
    glyph_images: SwashCache,
    /// Distance from the top of the page in device pixels.
    scroll: f64,
    modifiers: ModifiersState,
}

impl View {
    fn new(event_loop: &ActiveEventLoop, dom: &Dom) -> Result<Self> {
        let title = dom.title().unwrap_or_else(|| "batbut".into());
        let attributes = Window::default_attributes().with_title(title);
        Ok(Self {
            window: Rc::new(event_loop.create_window(attributes)?),
            context: softbuffer::Context::new(event_loop.owned_display_handle())?,
            surface: None,
            layout: None,
            glyph_images: SwashCache::new(),
            scroll: 0.0,
            modifiers: ModifiersState::empty(),
        })
    }

    fn draw(&mut self, dom: &Dom, styles: &Styles, fonts: &mut Fonts) -> Result<()> {
        let size = self.window.inner_size();
        let (Some(width), Some(height)) =
            (NonZeroU32::new(size.width), NonZeroU32::new(size.height))
        else {
            return Ok(()); // Minimized.
        };

        let scale = self.window.scale_factor();
        let mut layout = match self.layout.take() {
            Some(current) if (current.0, current.1) == (size.width, scale) => current.2,
            old => {
                let mut layout = Layout::new(dom, styles, size.width, scale as f32);
                if let Some((_, old_scale, old)) = old {
                    if old_scale != scale {
                        // Every glyph has a new size, so the old images are useless.
                        self.glyph_images = SwashCache::new();
                    }
                    let anchor = old.anchor(self.scroll as f32);
                    drop(old);
                    self.scroll = layout.find(dom, styles, fonts, anchor).into();
                }
                layout
            }
        };
        let window_height = f64::from(size.height);
        let bottom = self.scroll as f32 + LAYOUT_DISTANCE * size.height as f32;
        layout.extend_to(dom, styles, fonts, bottom);
        // At least this much is laid out now, unless the page ends earlier.
        let max_scroll = (f64::from(layout.height) - window_height).max(0.0);
        self.scroll = self.scroll.clamp(0.0, max_scroll);
        let scroll = self.scroll.round() as u32;

        let surface = match &mut self.surface {
            Some(surface) => surface,
            none => none.insert(Surface::new(&self.context, self.window.clone())?),
        };
        surface.resize(width, height)?;
        let mut pixels = surface.buffer_mut()?;
        paint::paint(
            &layout,
            fonts,
            &mut self.glyph_images,
            &mut pixels,
            size.width,
            scroll,
        );
        let page_height = layout.estimated_height(dom);
        paint::paint_scrollbar(&mut pixels, size.width, scroll, page_height, scale as f32);
        self.window.pre_present_notify();
        pixels.present()?;
        self.layout = Some((size.width, scale, layout));
        Ok(())
    }

    fn resized(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            self.surface = None;
            self.glyph_images = SwashCache::new();
        } else {
            self.window.request_redraw();
        }
    }

    /// Moves down by `distance` device pixels. Drawing keeps it within the page.
    fn scroll_by(&mut self, distance: f64) {
        self.scroll = (self.scroll + distance).max(0.0);
        self.window.request_redraw();
    }

    fn wheel(&mut self, delta: MouseScrollDelta) {
        self.scroll_by(match delta {
            MouseScrollDelta::LineDelta(_, lines) => {
                f64::from(-lines) * WHEEL_STEP * self.window.scale_factor()
            }
            MouseScrollDelta::PixelDelta(distance) => -distance.y,
        });
    }

    fn key(&mut self, event: &KeyEvent) {
        let arrow = ARROW_STEP * self.window.scale_factor();
        let page = PAGE_STEP * f64::from(self.window.inner_size().height);
        let (modifiers, shift) = (self.modifiers, self.modifiers.shift_key());
        if event.state != ElementState::Pressed || modifiers.control_key() || modifiers.alt_key() {
            return;
        }
        self.scroll_by(match event.logical_key {
            Key::Named(NamedKey::ArrowDown) => arrow,
            Key::Named(NamedKey::ArrowUp) => -arrow,
            Key::Named(NamedKey::PageUp) => -page,
            Key::Named(NamedKey::PageDown) => page,
            Key::Named(NamedKey::Space) if shift => -page,
            Key::Named(NamedKey::Space) => page,
            Key::Named(NamedKey::Home) => f64::NEG_INFINITY,
            Key::Named(NamedKey::End) => f64::INFINITY,
            _ => return,
        });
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
            WindowEvent::Resized(size) => view.resized(size.width, size.height),
            WindowEvent::ModifiersChanged(modifiers) => view.modifiers = modifiers.state(),
            WindowEvent::MouseWheel { delta, .. } => view.wheel(delta),
            WindowEvent::KeyboardInput { event, .. } => view.key(&event),
            WindowEvent::RedrawRequested => {
                if let Err(error) = view.draw(&self.dom, &self.styles, &mut self.fonts) {
                    self.fail(event_loop, error);
                }
            }
            _ => {}
        }
    }
}
