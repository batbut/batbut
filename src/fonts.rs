//! Access to the fonts installed on this computer.

use cosmic_text::FontSystem;

/// The default fonts of other browsers on each platform: serif, sans-serif and
/// monospace.
const FAMILIES: [&str; 3] = if cfg!(windows) {
    ["Times New Roman", "Arial", "Consolas"]
} else if cfg!(target_os = "macos") {
    ["Times", "Helvetica", "Menlo"]
} else {
    ["DejaVu Serif", "DejaVu Sans", "DejaVu Sans Mono"]
};

/// Indexes the installed fonts. This is slow, so do it once.
pub fn system() -> FontSystem {
    let mut fonts = FontSystem::new();
    let [serif, sans_serif, monospace] = FAMILIES;
    let db = fonts.db_mut();
    db.set_serif_family(serif);
    db.set_sans_serif_family(sans_serif);
    db.set_monospace_family(monospace);
    fonts
}
