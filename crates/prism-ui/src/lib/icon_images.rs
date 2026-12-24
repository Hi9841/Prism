//! The pixels of app and tool icons, read from their files when a row shows
//! them (`prism_core::icons`).

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use gpui::{App, RenderImage, Window};
use prism_core::icons::{Icon, IconFile};

use crate::gfx::{data_url_image, png_image};

/// Decoded icons that stay: 4 to 16 KB each, and as much of a texture. More
/// than one frame draws (the rows in view, and those within half a view of it).
const LIMIT: usize = 96;

struct Entry {
    /// `None`: the file is gone or no image. The row shows its monogram.
    image: Option<Arc<RenderImage>>,
    /// When a frame last asked for it.
    used: u64,
}

#[derive(Default)]
struct IconImages {
    entries: HashMap<IconFile, Entry>,
    clock: u64,
}

thread_local! {
    // Only the UI thread draws.
    static IMAGES: RefCell<IconImages> = RefCell::default();
}

/// The pixels of an icon, ready to paint in this frame.
pub fn icon_image(icon: &Icon, window: &mut Window, cx: &App) -> Option<Arc<RenderImage>> {
    let file = match icon {
        Icon::File(file) => *file,
        Icon::Data(url) => return data_url_image(url, window, cx),
    };
    IMAGES.with_borrow_mut(|images| {
        images.clock += 1;
        let used = images.clock;
        if let Some(entry) = images.entries.get_mut(&file) {
            entry.used = used;
            return entry.image.clone();
        }
        let image = file.read().and_then(|png| png_image(png).to_image_data(cx.svg_renderer()).ok());
        if images.entries.len() >= LIMIT
            && let Some(oldest) = images.entries.iter().min_by_key(|(_, entry)| entry.used).map(|(file, _)| *file)
            && let Some(Entry { image: Some(image), .. }) = images.entries.remove(&oldest)
        {
            let _ = window.drop_image(image);
        }
        images.entries.insert(file, Entry { image: image.clone(), used });
        image
    })
}
