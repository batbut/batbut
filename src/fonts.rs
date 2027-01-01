//! Access to the fonts installed on this computer.

use cosmic_text::FontSystem;

/// The default font of other browsers on each platform.
const SERIF: &str = if cfg!(windows) {
    "Times New Roman"
} else if cfg!(target_os = "macos") {
    "Times"
} else {
    "DejaVu Serif"
};

/// Indexes the installed fonts. This is slow, so do it once.
pub fn system() -> FontSystem {
    let mut fonts = FontSystem::new();
    fonts.db_mut().set_serif_family(SERIF);
    fonts
}
