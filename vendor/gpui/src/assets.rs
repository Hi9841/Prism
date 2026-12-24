use crate::{DevicePixels, Result, SharedString, Size, size};
use std::{
    borrow::Cow,
    fmt,
    hash::Hash,
    sync::atomic::{AtomicUsize, Ordering::SeqCst},
};

/// A source of assets for this app to use.
pub trait AssetSource: 'static + Send + Sync {
    /// Load the given asset from the source path.
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>>;

    /// List the assets at the given path.
    fn list(&self, path: &str) -> Result<Vec<SharedString>>;
}

impl AssetSource for () {
    fn load(&self, _path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        Ok(None)
    }

    fn list(&self, _path: &str) -> Result<Vec<SharedString>> {
        Ok(vec![])
    }
}

/// A unique identifier for the image cache
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct ImageId(pub usize);

#[derive(PartialEq, Eq, Hash, Clone)]
pub(crate) struct RenderImageParams {
    pub(crate) image_id: ImageId,
    pub(crate) frame_index: usize,
}

/// The pixels of an image that is ready to paint: BGRA, 8 bits a channel, with straight alpha.
pub struct RenderImage {
    /// The ID associated with this image
    pub id: ImageId,
    size: Size<DevicePixels>,
    bgra: Vec<u8>,
}

impl PartialEq for RenderImage {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for RenderImage {}

impl RenderImage {
    /// Create a new image from its pixels; `None` when `bgra` does not hold `width` x `height` of them.
    pub fn new(width: u32, height: u32, bgra: Vec<u8>) -> Option<Self> {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

        (width > 0 && height > 0 && bgra.len() as u64 == u64::from(width) * u64::from(height) * 4)
            .then(|| Self {
                id: ImageId(NEXT_ID.fetch_add(1, SeqCst)),
                size: size(width.into(), height.into()),
                bgra,
            })
    }

    /// Convert this image into a byte slice. An image has one frame.
    pub fn as_bytes(&self, frame_index: usize) -> Option<&[u8]> {
        (frame_index == 0).then_some(&self.bgra)
    }

    /// Get the size of this image, in pixels.
    pub fn size(&self, _frame_index: usize) -> Size<DevicePixels> {
        self.size
    }

    /// Get the number of frames for this image.
    pub fn frame_count(&self) -> usize {
        1
    }
}

impl fmt::Debug for RenderImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImageData")
            .field("id", &self.id)
            .field("size", &self.size(0))
            .finish()
    }
}
