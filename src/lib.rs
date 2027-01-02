//! batbut: a lightweight browser engine for document-style web pages.
//!
//! bytes → [`html`] → [`dom`] → [`style`] → [`layout`] → [`paint`] → [`window`]
//!
//! [`page`] leads through this from an address up to what [`layout`] needs, with
//! files that [`loader`] gets through [`net`] and [`cache`]. Only [`paint`] and
//! [`window`] are about pixels and windows.
//!
//! Without a window, it is [`style`] → [`read`] → [`dump`]. [`tabs`] are for programs
//! that also use pages, with [`forms`] for what is typed and [`shot`] for pictures.

pub mod cache;
pub mod cookies;
pub mod css;
pub mod decode;
pub mod dom;
pub mod dump;
pub mod fonts;
pub mod forms;
pub mod html;
pub mod images;
pub mod layout;
pub mod loader;
pub mod net;
pub mod page;
pub mod paint;
pub mod proxy;
pub mod read;
pub mod selector;
pub mod shot;
pub mod style;
pub mod tabs;
pub mod text;
pub mod window;
