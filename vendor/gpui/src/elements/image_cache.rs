/// GPUI has no image loaders any more, so nothing makes one of these. `window.rs` still has a stack for them.
#[doc(hidden)]
#[derive(Clone)]
pub enum AnyImageCache {}
