//! PRISM PATCH 44: glyphs, icons and images as plain memory. The renderer runs
//! on the CPU, so a tile is its own allocation of exactly its pixels, and there
//! is no texture to fill or to lose.

use std::borrow::Cow;

use collections::FxHashMap;
use parking_lot::{Mutex, MutexGuard};

use crate::{
    AtlasKey, AtlasTextureId, AtlasTile, Bounds, DevicePixels, PlatformAtlas, Point, Size, TileId,
};

#[derive(Default)]
pub(crate) struct SoftwareAtlas(Mutex<AtlasTiles>);

#[derive(Default)]
pub(crate) struct AtlasTiles {
    tiles: FxHashMap<AtlasKey, AtlasTile>,
    pixels: FxHashMap<u32, Box<[u8]>>,
    /// Never used twice: the renderer compares frames by the ids of their tiles.
    next_id: u32,
}

impl SoftwareAtlas {
    pub(crate) fn lock(&self) -> MutexGuard<'_, AtlasTiles> {
        self.0.lock()
    }
}

impl AtlasTiles {
    pub(crate) fn pixels(&self, tile: &AtlasTile) -> Option<&[u8]> {
        self.pixels.get(&tile.tile_id.0).map(|pixels| &**pixels)
    }
}

impl PlatformAtlas for SoftwareAtlas {
    fn get_or_insert_with<'a>(
        &self,
        key: &AtlasKey,
        build: &mut dyn FnMut() -> anyhow::Result<Option<(Size<DevicePixels>, Cow<'a, [u8]>)>>,
    ) -> anyhow::Result<Option<AtlasTile>> {
        let mut lock = self.0.lock();
        if let Some(tile) = lock.tiles.get(key) {
            return Ok(Some(tile.clone()));
        }
        let Some((size, pixels)) = build()? else {
            return Ok(None);
        };
        let id = lock.next_id;
        lock.next_id += 1;
        let tile = AtlasTile {
            texture_id: AtlasTextureId { index: 0, kind: key.texture_kind() },
            tile_id: TileId(id),
            padding: 0,
            bounds: Bounds { origin: Point::default(), size },
        };
        lock.pixels.insert(id, pixels.into_owned().into_boxed_slice());
        lock.tiles.insert(key.clone(), tile.clone());
        Ok(Some(tile))
    }

    fn remove(&self, key: &AtlasKey) {
        let mut lock = self.0.lock();
        if let Some(tile) = lock.tiles.remove(key) {
            lock.pixels.remove(&tile.tile_id.0);
        }
    }
}
