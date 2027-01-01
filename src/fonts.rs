//! Access to the fonts installed on this computer.
//!
//! The text library opens every font it knows about for each new style, and
//! computers have hundreds of fonts. So it only gets to know the ones that are
//! needed: the families that text on the page is in, plus others for characters
//! those lack.

use std::collections::HashSet;

use cosmic_text::skrifa::{FontRef, MetadataProvider};
use cosmic_text::{Fallback, FontSystem, PlatformFallback, fontdb};
use unicode_script::UnicodeScript;

use crate::css::FontFamily;

/// The default fonts of other browsers on each platform, best first: serif,
/// sans-serif and monospace.
const FAMILIES: [&[&str]; 3] = if cfg!(windows) {
    [&["Times New Roman"], &["Arial"], &["Consolas"]]
} else if cfg!(target_os = "macos") {
    [&["Times"], &["Helvetica"], &["Menlo"]]
} else {
    [
        &[
            "DejaVu Serif",
            "Liberation Serif",
            "Noto Serif",
            "FreeSerif",
        ],
        &["DejaVu Sans", "Liberation Sans", "Noto Sans", "FreeSans"],
        &[
            "DejaVu Sans Mono",
            "Liberation Mono",
            "Noto Sans Mono",
            "FreeMono",
        ],
    ]
};

/// How often a page can make us look through all installed fonts for a
/// character. Each time takes tens of milliseconds.
const MAX_SEARCHES: u32 = 32;

pub struct Fonts {
    /// Only knows the fonts in use.
    system: FontSystem,
    installed: fontdb::Database,
    /// Families from `installed` that `system` knows.
    in_use: HashSet<String>,
    /// Characters that were already looked for.
    searched: HashSet<char>,
    searches: u32,
}

impl Fonts {
    /// Indexes the installed fonts. This is slow, so do it once. `None` if there
    /// are none, because then no text can be shown.
    pub fn installed() -> Option<Self> {
        let (locale, mut db) = FontSystem::new().into_locale_and_db();
        let any = db.faces().next()?.families.first()?.0.clone();
        let [serif, sans_serif, monospace] = FAMILIES.map(|families| {
            let is_installed = |name: &&&str| {
                let mut names = db.faces().flat_map(|face| &face.families);
                names.any(|(family, _)| family == **name)
            };
            let family = families.iter().find(is_installed);
            family.map_or_else(|| any.clone(), |&name| name.to_owned())
        });
        db.set_serif_family(serif);
        db.set_sans_serif_family(sans_serif);
        db.set_monospace_family(monospace);
        Some(Self::new(locale, db))
    }

    /// For styles without drawing anything, which needs no fonts at all.
    pub fn none() -> Self {
        Self::new("en-US".into(), fontdb::Database::new())
    }

    pub fn new(locale: String, installed: fontdb::Database) -> Self {
        let mut db = fontdb::Database::new();
        db.set_serif_family(installed.family_name(&fontdb::Family::Serif));
        db.set_sans_serif_family(installed.family_name(&fontdb::Family::SansSerif));
        db.set_monospace_family(installed.family_name(&fontdb::Family::Monospace));
        Self {
            system: FontSystem::new_with_locale_and_db(locale, db),
            installed,
            in_use: HashSet::new(),
            searched: HashSet::new(),
            searches: 0,
        }
    }

    /// For shaping and drawing text, once the fonts for it are in use.
    pub fn system(&mut self) -> &mut FontSystem {
        &mut self.system
    }

    /// Looks up a font family, ignoring case in its name.
    pub fn find(&self, family: &FontFamily) -> Option<FontFamily> {
        let FontFamily::Named(wanted) = family else {
            return Some(family.clone());
        };
        self.installed
            .faces()
            .flat_map(|face| &face.families)
            .find(|(name, _)| name.eq_ignore_ascii_case(wanted))
            .map(|(name, _)| FontFamily::Named(name.as_str().into()))
    }

    /// Makes sure that text in `family` can be shaped.
    pub fn prepare(&mut self, family: &FontFamily) {
        let name = match family {
            FontFamily::Serif => self.installed.family_name(&fontdb::Family::Serif),
            FontFamily::SansSerif => self.installed.family_name(&fontdb::Family::SansSerif),
            FontFamily::Monospace => self.installed.family_name(&fontdb::Family::Monospace),
            FontFamily::Named(name) => name,
        };
        if !self.in_use.contains(name) {
            self.add(name.to_owned());
        }
    }

    /// Finds fonts for characters that the ones in use lack. Returns whether
    /// that helped, so the text has to be shaped again.
    pub fn add_fallbacks(&mut self, missing: impl Iterator<Item = char>) -> bool {
        let mut found = false;
        for c in missing {
            if self.searched.insert(c)
                && let Some(family) = self.family_with(c)
                && !self.in_use.contains(&family)
            {
                self.add(family);
                found = true;
            }
        }
        found
    }

    fn add(&mut self, family: String) {
        let db = self.system.db_mut();
        for face in self.installed.faces() {
            let in_family = face.families.iter().any(|(name, _)| *name == family);
            // A font can have several families, but must not be added twice.
            let known = || {
                let mut names = face.families.iter().map(|(name, _)| name);
                names.any(|name| self.in_use.contains(name))
            };
            if in_family && !known() {
                db.push_face_info(face.clone());
            }
        }
        self.in_use.insert(family);
    }

    /// The best family that has `c`: one that is known to suit its script if
    /// possible, otherwise any.
    fn family_with(&mut self, c: char) -> Option<String> {
        let script = PlatformFallback.script_fallback(c.script(), self.system.locale());
        let preferred = script.iter().chain(PlatformFallback.common_fallback());
        for &family in preferred {
            let family = fontdb::Query {
                families: &[fontdb::Family::Name(family)],
                ..fontdb::Query::default()
            };
            if let Some(id) = self.installed.query(&family)
                && self.covers(id, c)
            {
                return self.family_of(id);
            }
        }

        if self.searches == MAX_SEARCHES {
            return None;
        }
        self.searches += 1;
        let id = self
            .installed
            .faces()
            .map(|face| face.id)
            .find(|&id| self.covers(id, c))?;
        self.family_of(id)
    }

    fn family_of(&self, face: fontdb::ID) -> Option<String> {
        let (name, _) = self.installed.face(face)?.families.first()?;
        Some(name.clone())
    }

    fn covers(&self, face: fontdb::ID, c: char) -> bool {
        self.installed
            .with_face_data(face, |data, index| {
                let font = FontRef::from_index(data, index).ok()?;
                font.charmap().map(c)
            })
            .flatten()
            .is_some_and(|glyph| glyph.to_u32() != 0)
    }
}
