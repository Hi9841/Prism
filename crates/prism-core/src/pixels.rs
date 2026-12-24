//! Image files and pixels, through the Windows Imaging Component: its PNG, JPEG, GIF and BMP codecs are part of
//! every Windows, so Prism carries none. The exception is WebP, a codec from the Microsoft Store that a Windows 10
//! can lack: that decoder is in Prism.

mod png;

use std::path::Path;
use std::sync::OnceLock;

use windows::core::{GUID, PCWSTR};
use windows::Win32::Foundation::GENERIC_READ;
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatJpeg, GUID_ContainerFormatPng, GUID_WICPixelFormat32bppBGRA,
    GUID_WICPixelFormat32bppPBGRA, IWICBitmapDecoder, IWICBitmapSource, IWICImagingFactory, WICBitmapEncoderNoCache,
    WICBitmapInterpolationMode, WICBitmapInterpolationModeFant, WICBitmapInterpolationModeHighQualityCubic,
    WICConvertBitmapSource, WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoIncrementMTAUsage, IStream, CLSCTX_INPROC_SERVER, STATFLAG_NONAME, STATSTG, STREAM_SEEK_SET,
};
use windows::Win32::UI::Shell::SHCreateMemStream;

use crate::win32::wide;

/// An image in memory: BGRA, 8 bits a channel, with straight alpha.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bitmap {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

impl Bitmap {
    /// `None` when `bgra` does not hold `width` x `height` pixels.
    pub fn new(width: u32, height: u32, bgra: Vec<u8>) -> Option<Self> {
        let bytes = u64::from(width) * u64::from(height) * 4;
        (bytes > 0 && bgra.len() as u64 == bytes).then_some(Self { width, height, bgra })
    }

    /// Red and blue change places: BGRA to RGBA, or back.
    pub fn swap_red_and_blue(&mut self) {
        for pixel in self.bgra.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
    }

    /// This image as a PNG file.
    pub fn to_png(&self) -> Option<Vec<u8>> {
        unsafe {
            let factory = factory()?;
            let stream = SHCreateMemStream(None)?;
            let encoder = factory.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null()).ok()?;
            encoder.Initialize(&stream, WICBitmapEncoderNoCache).ok()?;
            let (mut frame, mut options) = (None, None);
            encoder.CreateNewFrame(&mut frame, &mut options).ok()?;
            let frame = frame?;
            frame.Initialize(options.as_ref()).ok()?;
            frame.SetSize(self.width, self.height).ok()?;
            let mut format = GUID_WICPixelFormat32bppBGRA;
            frame.SetPixelFormat(&mut format).ok()?;
            if format != GUID_WICPixelFormat32bppBGRA {
                return None;
            }
            frame.WritePixels(self.height, self.width * 4, &self.bgra).ok()?;
            frame.Commit().ok()?;
            encoder.Commit().ok()?;
            read_all(&stream)
        }
    }

    /// This image scaled to `width` x `height`, with a filter for photos and glyphs.
    pub fn resize(&self, width: u32, height: u32) -> Option<Self> {
        unsafe {
            let source = self.source()?;
            let source = WICConvertBitmapSource(&GUID_WICPixelFormat32bppPBGRA, &source).ok()?;
            read(&scale(&source, width, height, WICBitmapInterpolationModeHighQualityCubic)?)
        }
    }

    unsafe fn source(&self) -> Option<IWICBitmapSource> {
        let bitmap = factory()?
            .CreateBitmapFromMemory(
                self.width,
                self.height,
                &GUID_WICPixelFormat32bppBGRA,
                self.width * 4,
                &self.bgra,
            )
            .ok()?;
        Some(bitmap.into())
    }
}

/// The pixels of an image file in memory.
pub fn decode(file: &[u8]) -> Option<Bitmap> {
    png::decode(file).or_else(|| decode_with_windows(file))
}

fn decode_with_windows(file: &[u8]) -> Option<Bitmap> {
    unsafe {
        let factory = factory()?;
        let stream = factory.CreateStream().ok()?;
        // `stream` reads from `file` until it drops at the end of this function.
        stream.InitializeFromMemory(file).ok()?;
        let decoder =
            factory.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand).ok()?;
        read(&first_frame(&decoder)?)
    }
}

/// The image file at `path`, scaled to fit a square of `edge` pixels. `accept` sees the size of the image before any
/// pixel is decoded: a small file can declare a huge image.
pub fn thumbnail(path: &Path, edge: u32, accept: impl Fn(u32, u32) -> bool) -> Option<Bitmap> {
    unsafe {
        let (source, jpeg) = match decode_webp(path, &accept) {
            Webp::Image(image) => (image.source()?, false),
            Webp::Broken => return None,
            Webp::OtherFormat => {
                let name = wide(&path.to_string_lossy());
                let decoder = factory()?
                    .CreateDecoderFromFilename(
                        PCWSTR(name.as_ptr()),
                        None,
                        GENERIC_READ,
                        WICDecodeMetadataCacheOnDemand,
                    )
                    .ok()?;
                let frame = first_frame(&decoder)?;
                let (width, height) = size(&frame)?;
                if !accept(width, height) {
                    return None;
                }
                (frame, decoder.GetContainerFormat().ok()? == GUID_ContainerFormatJpeg)
            }
        };
        let (width, height) = size(&source)?;
        let ratio = f64::from(edge) / f64::from(width.max(height));
        let scaled = |value: u32| ((f64::from(value) * ratio).round() as u32).max(1);
        let (to_width, to_height) = (scaled(width), scaled(height));
        let source = if jpeg {
            // The JPEG codec decodes to a half, a quarter or an eighth of the size when the scaler asks it for exactly
            // that. Twice the final size is enough for a sharp result.
            match [8, 4, 2].into_iter().find(|&part| width / part >= to_width * 2 && height / part >= to_height * 2) {
                Some(part) => {
                    scale(&source, width.div_ceil(part), height.div_ceil(part), WICBitmapInterpolationModeFant)?
                }
                None => source,
            }
        } else {
            // The other formats can have a palette or alpha, which only average well as premultiplied pixels.
            WICConvertBitmapSource(&GUID_WICPixelFormat32bppPBGRA, &source).ok()?
        };
        read(&scale(&source, to_width, to_height, WICBitmapInterpolationModeFant)?)
    }
}

enum Webp {
    Image(Bitmap),
    Broken,
    OtherFormat,
}

fn decode_webp(path: &Path, accept: &impl Fn(u32, u32) -> bool) -> Webp {
    use std::io::{BufReader, Read, Seek};

    let Ok(file) = std::fs::File::open(path) else {
        return Webp::Broken;
    };
    let mut file = BufReader::new(file);
    let mut magic = [0; 12];
    if file.read_exact(&mut magic).is_err() || &magic[..4] != b"RIFF" || &magic[8..] != b"WEBP" {
        return Webp::OtherFormat;
    }
    let image = (|| {
        file.rewind().ok()?;
        let mut decoder = image_webp::WebPDecoder::new(file).ok()?;
        let (width, height) = decoder.dimensions();
        if !accept(width, height) {
            return None;
        }
        let mut pixels = vec![0; decoder.output_buffer_size()?];
        decoder.read_image(&mut pixels).ok()?;
        let bgra = if decoder.has_alpha() {
            for pixel in pixels.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
            pixels
        } else {
            pixels.as_chunks::<3>().0.iter().flat_map(|&[r, g, b]| [b, g, r, 255]).collect()
        };
        Bitmap::new(width, height, bgra)
    })();
    image.map_or(Webp::Broken, Webp::Image)
}

/// Imaging objects have no apartment (their class has the threading model "Both"), so all threads share one factory.
struct Factory(IWICImagingFactory);
unsafe impl Send for Factory {}
unsafe impl Sync for Factory {}

/// The factory works on every thread, with or without COM set up there.
fn factory() -> Option<&'static IWICImagingFactory> {
    static FACTORY: OnceLock<Option<Factory>> = OnceLock::new();
    FACTORY
        .get_or_init(|| unsafe {
            // Threads that never call CoInitializeEx join the multithreaded apartment that this keeps alive.
            let _ = CoIncrementMTAUsage();
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok().map(Factory)
        })
        .as_ref()
        .map(|factory| &factory.0)
}

unsafe fn first_frame(decoder: &IWICBitmapDecoder) -> Option<IWICBitmapSource> {
    Some(decoder.GetFrame(0).ok()?.into())
}

unsafe fn size(source: &IWICBitmapSource) -> Option<(u32, u32)> {
    let (mut width, mut height) = (0, 0);
    source.GetSize(&mut width, &mut height).ok()?;
    (width > 0 && height > 0).then_some((width, height))
}

unsafe fn scale(
    source: &IWICBitmapSource,
    width: u32,
    height: u32,
    mode: WICBitmapInterpolationMode,
) -> Option<IWICBitmapSource> {
    let scaler = factory()?.CreateBitmapScaler().ok()?;
    scaler.Initialize(source, width, height, mode).ok()?;
    Some(scaler.into())
}

/// Runs the decoder and what follows it, and gives the pixels.
unsafe fn read(source: &IWICBitmapSource) -> Option<Bitmap> {
    const FORMAT: GUID = GUID_WICPixelFormat32bppBGRA;
    let source = WICConvertBitmapSource(&FORMAT, source).ok()?;
    let (width, height) = size(&source)?;
    let stride = width.checked_mul(4)?;
    let mut bgra = vec![0; stride as usize * height as usize];
    source.CopyPixels(std::ptr::null(), stride, &mut bgra).ok()?;
    Bitmap::new(width, height, bgra)
}

unsafe fn read_all(stream: &IStream) -> Option<Vec<u8>> {
    let mut stat = STATSTG::default();
    stream.Stat(&mut stat, STATFLAG_NONAME).ok()?;
    let mut bytes = vec![0u8; usize::try_from(stat.cbSize).ok()?];
    stream.Seek(0, STREAM_SEEK_SET, None).ok()?;
    let mut read = 0;
    stream.Read(bytes.as_mut_ptr().cast(), u32::try_from(bytes.len()).ok()?, Some(&mut read)).ok().ok()?;
    (read as usize == bytes.len()).then_some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 20 x 10 pixels of rgb(200, 40, 60), lossy.
    const LOSSY_WEBP: &[u8] = &[
        82, 73, 70, 70, 64, 0, 0, 0, 87, 69, 66, 80, 86, 80, 56, 32, 52, 0, 0, 0, 208, 2, 0, 157, 1, 42, 20, 0, 10,
        0, 62, 209, 84, 163, 75, 168, 36, 163, 33, 176, 8, 1, 0, 26, 9, 64, 22, 157, 5, 164, 128, 0, 254, 231, 139,
        246, 10, 82, 27, 255, 241, 14, 127, 91, 127, 220, 166, 184, 20, 128, 0, 0,
    ];
    /// 10 x 20 pixels of rgba(10, 200, 60, 128), lossless.
    const LOSSLESS_WEBP: &[u8] = &[
        82, 73, 70, 70, 30, 0, 0, 0, 87, 69, 66, 80, 86, 80, 56, 76, 17, 0, 0, 0, 47, 9, 192, 4, 16, 7, 80, 228, 42,
        148, 167, 128, 129, 136, 232, 127, 0, 0,
    ];

    fn file(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp/pixels");
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    fn near(pixel: &[u8], expected: [u8; 4]) -> bool {
        pixel.iter().zip(expected).all(|(&a, b)| a.abs_diff(b) <= 8)
    }

    #[test]
    fn a_png_keeps_every_pixel() {
        let bgra = (0..40 * 30 * 4u32).map(|i| (i * 7 % 251) as u8).collect();
        let image = Bitmap::new(40, 30, bgra).unwrap();
        let file = image.to_png().unwrap();
        assert_eq!(decode_with_windows(&file).as_ref(), Some(&image));
        assert_eq!(png::decode(&file), Some(image));
    }

    #[test]
    fn a_damaged_png_never_panics() {
        let bgra = (0..64 * 64 * 4u32).map(|i| (i * i % 253 / (1 + i % 5)) as u8).collect();
        let file = Bitmap::new(64, 64, bgra).unwrap().to_png().unwrap();
        for cut in 0..file.len() {
            assert_eq!(png::decode(&file[..cut]), None, "cut at {cut}");
        }
        let mut seed = 1u32;
        for _ in 0..3_000 {
            let mut damaged = file.clone();
            for _ in 0..3 {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let place = seed as usize % damaged.len();
                damaged[place] = (seed >> 24) as u8;
            }
            let _ = png::decode(&damaged);
        }
    }

    #[test]
    fn thumbnails_fit_the_square_and_keep_colors() {
        let image = Bitmap::new(300, 100, [40, 40, 200, 255].repeat(30_000)).unwrap();
        let path = file("wide.png", &image.to_png().unwrap());
        let small = thumbnail(&path, 64, |width, height| (width, height) == (300, 100)).unwrap();
        assert_eq!((small.width, small.height), (64, 21));
        assert!(small.bgra.as_chunks::<4>().0.iter().all(|pixel| near(pixel, [40, 40, 200, 255])));
        assert_eq!(thumbnail(&path, 64, |_, _| false), None);
    }

    #[test]
    fn webp_needs_no_codec_from_the_store() {
        let lossy = thumbnail(&file("lossy.webp", LOSSY_WEBP), 20, |size, _| size == 20).unwrap();
        assert_eq!((lossy.width, lossy.height), (20, 10));
        assert!(near(&lossy.bgra[..4], [60, 40, 200, 255]), "{:?}", &lossy.bgra[..4]);
        let lossless = thumbnail(&file("lossless.webp", LOSSLESS_WEBP), 20, |_, _| true).unwrap();
        assert!(near(&lossless.bgra[..4], [60, 200, 10, 128]), "{:?}", &lossless.bgra[..4]);
        assert_eq!(thumbnail(&file("lossy.webp", LOSSY_WEBP), 20, |_, _| false), None);
        assert_eq!(thumbnail(&file("cut.webp", &LOSSLESS_WEBP[..30]), 20, |_, _| true), None);
    }

    #[test]
    fn broken_files_have_no_image() {
        for (name, bytes) in [("empty.png", &b""[..]), ("text.png", b"not an image, only text"), ("short.png", b"\x89PNG")] {
            assert_eq!(thumbnail(&file(name, bytes), 64, |_, _| true), None, "{name}");
            assert_eq!(decode(bytes), None, "{name}");
        }
        assert_eq!(thumbnail(Path::new("no such file.png"), 64, |_, _| true), None);
        assert_eq!(Bitmap::new(2, 2, vec![0; 15]), None);
        assert_eq!(Bitmap::new(0, 2, vec![]), None);
    }
}
