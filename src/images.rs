//! The images on a page: how large they are shown and what they look like.

use std::collections::HashMap;
use std::sync::Arc;

use html5ever::local_name;

use crate::dom::{Dom, NodeData, NodeId};
use crate::style::MAX_LENGTH;

/// Everything known about the images of a page so far. Those that are not loaded
/// yet are not in here.
#[derive(Debug, Default)]
pub struct Images {
    by_node: HashMap<NodeId, Image>,
}

#[derive(Debug)]
pub enum Image {
    /// Cannot be shown.
    Failed,
    Loaded {
        /// Width and height in the file.
        size: (u32, u32),
        /// Not there if the image is far from what is visible. Shared by all
        /// places that show the same one.
        bitmap: Option<Arc<Bitmap>>,
    },
}

/// Pixels as `0xAARRGGBB`, with the colors multiplied by alpha.
#[derive(Clone, Debug, PartialEq)]
pub struct Bitmap {
    pub width: u32,
    pub height: u32,
    pub pixels: Box<[u32]>,
    /// Whether every pixel has full alpha.
    pub opaque: bool,
}

/// What determines the size of an image on the page, in device pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Sizing {
    pub width: Option<f32>,
    pub height: Option<f32>,
    pub max_width: Option<f32>,
    pub max_height: Option<f32>,
    /// Width divided by height, for as long as the image itself is not there.
    pub ratio: Option<f32>,
    /// Device pixels per pixel in the image.
    pub scale: f32,
}

impl Images {
    pub fn get(&self, node: NodeId) -> Option<&Image> {
        self.by_node.get(&node)
    }

    pub fn insert(&mut self, node: NodeId, image: Image) {
        self.by_node.insert(node, image);
    }

    /// Releases the memory of an image that can be loaded again.
    pub fn forget_bitmap(&mut self, node: NodeId) {
        if let Some(Image::Loaded { bitmap, .. }) = self.by_node.get_mut(&node) {
            *bitmap = None;
        }
    }

    pub fn forget_bitmaps(&mut self) {
        for image in self.by_node.values_mut() {
            if let Image::Loaded { bitmap, .. } = image {
                *bitmap = None;
            }
        }
    }

    /// Width and height of the image itself, once known.
    pub fn size(&self, node: NodeId) -> Option<(u32, u32)> {
        match self.get(node)? {
            Image::Loaded { size, .. } => Some(*size),
            Image::Failed => None,
        }
    }
}

/// The address of an image as written on the page, `None` if it has none.
///
/// Many pages leave it to a script to load images later, and keep the address
/// in `data-src` until then. Some also repeat the image in a `<noscript>` behind
/// it, which makes the first one unnecessary.
pub fn source(dom: &Dom, node: NodeId) -> Option<&str> {
    let NodeData::Element(image) = &dom.node(node).data else {
        return None;
    };
    let attribute = |name: &str| {
        let mut attributes = image.attributes.iter();
        let attribute = attributes.find(|attribute| &*attribute.name.local == name)?;
        Some(attribute.value.trim_ascii()).filter(|value| !value.is_empty())
    };
    let source = attribute("src");
    if source.is_some_and(|source| !source.starts_with("data:")) {
        return source;
    }
    let Some(later) = attribute("data-src") else {
        return source;
    };
    let is_repeated = dom.node(node).next_sibling.is_some_and(|next| {
        matches!(&dom.node(next).data, NodeData::Element(element)
            if element.name.local == local_name!("noscript"))
    });
    (!is_repeated).then_some(later)
}

impl Sizing {
    /// For comparing and hashing.
    pub fn bits(&self) -> [Option<u32>; 6] {
        [
            self.width,
            self.height,
            self.max_width,
            self.max_height,
            self.ratio,
            Some(self.scale),
        ]
        .map(|value| value.map(f32::to_bits))
    }

    /// Whether the size on the page depends on the image itself.
    pub fn needs_image(&self) -> bool {
        let fixed = self.width.is_some() && self.height.is_some();
        let one_side = self.width.is_some() || self.height.is_some();
        !fixed && !(one_side && self.ratio.is_some())
    }

    /// The size of an image that is `size` pixels large by itself. Without that,
    /// a side that is not known is zero.
    pub fn fit(&self, size: Option<(u32, u32)>) -> (f32, f32) {
        let ratio = match size {
            Some((width, height)) => Some(width as f32 / height as f32),
            None => self.ratio,
        }
        .filter(|ratio| ratio.is_finite() && *ratio > 0.0);
        let (mut width, mut height) = match (self.width, self.height) {
            (Some(width), Some(height)) => (width, height),
            (Some(width), None) => (width, ratio.map_or(0.0, |ratio| width / ratio)),
            (None, Some(height)) => (ratio.map_or(0.0, |ratio| height * ratio), height),
            (None, None) => size.map_or((0.0, 0.0), |(width, height)| {
                (width as f32 * self.scale, height as f32 * self.scale)
            }),
        };
        if let Some(max) = self.max_width.filter(|&max| width > max) {
            width = max;
            if let (None, Some(ratio)) = (self.height, ratio) {
                height = width / ratio;
            }
        }
        if let Some(max) = self.max_height.filter(|&max| height > max) {
            height = max;
            if let (None, Some(ratio)) = (self.width, ratio) {
                width = height * ratio;
            }
        }
        // Extreme proportions make one side endless.
        (width.min(MAX_LENGTH), height.min(MAX_LENGTH))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_keeps_the_proportions_unless_both_sides_are_set() {
        let fit = |sizing: Sizing| sizing.fit(Some((200, 100)));
        let none = Sizing {
            scale: 1.0,
            ..Sizing::default()
        };
        assert_eq!(fit(none), (200.0, 100.0));
        assert_eq!(fit(Sizing { scale: 1.5, ..none }), (300.0, 150.0));

        let width = Some(50.0);
        let height = Some(10.0);
        assert_eq!(fit(Sizing { width, ..none }), (50.0, 25.0));
        assert_eq!(fit(Sizing { height, ..none }), (20.0, 10.0));
        let both = Sizing {
            width,
            height,
            ..none
        };
        assert_eq!(fit(both), (50.0, 10.0));

        let max_width = Some(100.0);
        assert_eq!(fit(Sizing { max_width, ..none }), (100.0, 50.0));
        let max_height = Some(10.0);
        assert_eq!(fit(Sizing { max_height, ..none }), (20.0, 10.0));
    }

    #[test]
    fn size_is_known_in_advance_with_enough_attributes() {
        let sizing = Sizing {
            width: Some(300.0),
            max_width: Some(150.0),
            ratio: Some(2.0),
            scale: 1.0,
            ..Sizing::default()
        };
        assert!(!sizing.needs_image());
        assert_eq!(sizing.fit(None), (150.0, 75.0));

        let unknown = Sizing {
            ratio: None,
            ..sizing
        };
        assert!(unknown.needs_image());
        assert_eq!(unknown.fit(None), (150.0, 0.0));
    }
}
