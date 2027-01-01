//! Shows a document in a window.
//!
//! Nothing runs between events: the page is laid out as far as it is scrolled,
//! and painted when the system asks for it, so an idle window uses no CPU.

use std::collections::HashSet;
use std::error::Error;
use std::num::NonZeroU32;
use std::rc::Rc;

use cosmic_text::SwashCache;
use winit::application::ApplicationHandler;
use winit::event::{ElementState, KeyEvent, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop, OwnedDisplayHandle};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::{Window, WindowId};

use url::Url;

use crate::dom::NodeId;
use crate::fonts::Fonts;
use crate::layout::{Anchor, Layout};
use crate::loader::{Event, Loader};
use crate::net::Client;
use crate::page::{Change, Page};
use crate::paint;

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

/// Opens a window with the page at `url` and returns once it is closed.
pub fn open(url: Url, client: Client) -> Result<()> {
    #[cfg(target_os = "linux")]
    check_libraries()?;
    let event_loop = EventLoop::with_user_event().build()?;
    let proxy = event_loop.create_proxy();
    let loader = Loader::new(client, move |event| {
        // Fails once the window is closed, when nobody wants to know anymore.
        let _ = proxy.send_event(event);
    });
    // The server can already get to work while the fonts are looked up.
    let page = Page::open(url, loader);
    let fonts = Fonts::installed().ok_or("no fonts are installed")?;
    let mut app = App {
        page,
        fonts,
        view: None,
        error: None,
    };
    event_loop.run_app(&mut app)?;
    app.error.map_or(Ok(()), Err)
}

/// Without this library winit would panic instead of giving an error.
#[cfg(target_os = "linux")]
fn check_libraries() -> Result<()> {
    let is_set = |name| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    let is_x11 = is_set("DISPLAY") && !is_set("WAYLAND_DISPLAY") && !is_set("WAYLAND_SOCKET");
    if is_x11 && xkbcommon_dl::x11::xkbcommon_x11_option().is_none() {
        return Err("libxkbcommon-x11 is missing; on Ubuntu and Debian: \
            sudo apt install libxkbcommon-x11-0"
            .into());
    }
    Ok(())
}

struct App {
    page: Page,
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
    /// What was at the top of the window, and the value of `scroll` then, if the
    /// layout has changed since.
    anchor: Option<(Anchor, f64)>,
    modifiers: ModifiersState,
}

impl View {
    fn new(event_loop: &ActiveEventLoop, title: String) -> Result<Self> {
        let attributes = Window::default_attributes().with_title(title);
        Ok(Self {
            window: Rc::new(event_loop.create_window(attributes)?),
            context: softbuffer::Context::new(event_loop.owned_display_handle())?,
            surface: None,
            layout: None,
            glyph_images: SwashCache::new(),
            scroll: 0.0,
            anchor: None,
            modifiers: ModifiersState::empty(),
        })
    }

    fn draw(&mut self, page: &mut Page, fonts: &mut Fonts) -> Result<()> {
        let size = self.window.inner_size();
        let (Some(width), Some(height)) =
            (NonZeroU32::new(size.width), NonZeroU32::new(size.height))
        else {
            return Ok(()); // Minimized.
        };

        let surface = match &mut self.surface {
            Some(surface) => surface,
            none => none.insert(Surface::new(&self.context, self.window.clone())?),
        };
        surface.resize(width, height)?;
        let mut pixels = surface.buffer_mut()?;
        let Some(content) = page.content() else {
            pixels.fill(paint::WHITE);
            pixels.present()?;
            return Ok(());
        };

        let scale = self.window.scale_factor();
        let mut layout = match self.layout.take() {
            Some(current) if (current.0, current.1) == (size.width, scale) => current.2,
            old => {
                if let Some((_, old_scale, old)) = old {
                    if old_scale != scale {
                        // Every glyph has a new size, so the old images are useless.
                        self.glyph_images = SwashCache::new();
                    }
                    self.anchor
                        .get_or_insert_with(|| (old.anchor(self.scroll as f32), self.scroll));
                }
                Layout::new(content, size.width, scale as f32)
            }
        };
        if let Some((anchor, scroll)) = self.anchor.take() {
            let found = f64::from(layout.find(content, fonts, anchor));
            self.scroll = follow(self.scroll, scroll, found);
        }
        let window_height = f64::from(size.height);
        let bottom = self.scroll as f32 + LAYOUT_DISTANCE * size.height as f32;
        layout.extend_to(content, fonts, bottom);
        // At least this much is laid out now, unless the page ends earlier.
        let max_scroll = (f64::from(layout.height) - window_height).max(0.0);
        self.scroll = self.scroll.clamp(0.0, max_scroll);
        let scroll = self.scroll.round() as u32;

        paint::paint(
            &layout,
            content.images,
            fonts,
            &mut self.glyph_images,
            &mut pixels,
            size.width,
            scroll,
        );
        let page_height = layout.estimated_height(content.dom);
        paint::paint_scrollbar(&mut pixels, size.width, scroll, page_height, scale as f32);
        self.window.pre_present_notify();
        pixels.present()?;
        page.update_images(&layout, scroll as f32, size.height as f32);
        self.layout = Some((size.width, scale, layout));
        Ok(())
    }

    fn show(&mut self, title: &str) {
        self.window.set_title(title);
        self.layout = None;
        self.anchor = None;
        self.scroll = 0.0;
        self.window.request_redraw();
    }

    /// Makes room for images that were loaded, without moving what is visible.
    fn update_images(&mut self, nodes: &[NodeId]) {
        let Some((_, _, layout)) = &mut self.layout else {
            return;
        };
        let nodes: HashSet<NodeId> = nodes.iter().copied().collect();
        let (top, height) = (self.scroll as f32, self.window.inner_size().height as f32);
        let is_visible = layout.images.iter().any(|image| {
            image.top < top + height
                && image.top + image.height > top
                && nodes.contains(&image.node)
        });
        let anchor = (layout.anchor(top), self.scroll);
        let has_moved = layout.rewind(&nodes);
        if has_moved {
            self.anchor.get_or_insert(anchor);
        }
        if has_moved || is_visible {
            self.window.request_redraw();
        }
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

/// Where to scroll to, now that what was at `old` has moved to `new`.
fn follow(scroll: f64, old: f64, new: f64) -> f64 {
    if scroll.is_infinite() {
        return scroll; // On the way to the end, wherever that is.
    }
    (new + scroll - old).max(0.0)
}

impl App {
    fn fail(&mut self, event_loop: &ActiveEventLoop, error: Box<dyn Error>) {
        self.error = Some(error);
        event_loop.exit();
    }
}

impl ApplicationHandler<Event> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.view.is_none() {
            match View::new(event_loop, self.page.title()) {
                Ok(view) => self.view = Some(view),
                Err(error) => self.fail(event_loop, error),
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        let Some(view) = &mut self.view else { return };
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => {
                view.resized(size.width, size.height);
                if view.surface.is_none() {
                    self.page.forget_images();
                }
            }
            WindowEvent::ModifiersChanged(modifiers) => view.modifiers = modifiers.state(),
            WindowEvent::MouseWheel { delta, .. } => view.wheel(delta),
            WindowEvent::KeyboardInput { event, .. } => view.key(&event),
            WindowEvent::RedrawRequested => {
                if let Err(error) = view.draw(&mut self.page, &mut self.fonts) {
                    self.fail(event_loop, error);
                }
            }
            _ => {}
        }
    }

    fn user_event(&mut self, _: &ActiveEventLoop, event: Event) {
        let change = self.page.handle(event, &self.fonts);
        let Some(view) = &mut self.view else { return };
        match change {
            Change::Nothing => {}
            Change::Content => view.show(&self.page.title()),
            Change::Images(nodes) => view.update_images(&nodes),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrolling_goes_on_while_the_page_changes() {
        assert_eq!(follow(200.0, 200.0, 800.0), 800.0);
        assert_eq!(follow(300.0, 200.0, 800.0), 900.0);
        // Home and End.
        assert_eq!(follow(0.0, 800.0, 200.0), 0.0);
        assert_eq!(follow(f64::INFINITY, 200.0, 800.0), f64::INFINITY);
        // Something changed after the key was pressed, but before drawing.
        assert_eq!(follow(f64::INFINITY, f64::INFINITY, 800.0), f64::INFINITY);
        assert_eq!(follow(0.0, f64::INFINITY, 800.0), 0.0);
    }
}
