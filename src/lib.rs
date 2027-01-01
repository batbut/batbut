//! batbut: a lightweight browser engine for document-style web pages.
//!
//! bytes → [`html`] → [`dom`] → [`style`] → [`layout`] → [`paint`] → [`window`]

pub mod css;
pub mod dom;
pub mod fonts;
pub mod html;
pub mod layout;
pub mod paint;
pub mod selector;
pub mod style;
pub mod window;
