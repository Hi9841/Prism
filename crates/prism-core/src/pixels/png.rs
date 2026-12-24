//! Reads the PNG files that Prism writes itself (icons, thumbnails, Start icon previews): 8 bits a channel, RGB or
//! RGBA, not interlaced. The palette shows these all the time, and with this file it does not load the Windows Imaging
//! Component for them (about 1 MiB of private memory). `None` for all other files: they go to Windows.

use super::Bitmap;

const MAX_EDGE: u32 = 4_096;

/// The pixels of a plain PNG file. It does not check the checksums: a damaged file gives `None` or wrong pixels.
pub fn decode(file: &[u8]) -> Option<Bitmap> {
    let mut rest = file.strip_prefix(b"\x89PNG\r\n\x1a\n")?;
    let mut header = None;
    let mut data = Vec::new();
    loop {
        let (length, after) = rest.split_first_chunk::<4>()?;
        let (kind, after) = after.split_first_chunk::<4>()?;
        let (body, after) = after.split_at_checked(u32::from_be_bytes(*length) as usize)?;
        rest = after.get(4..)?;
        match kind {
            b"IHDR" => header = Some(read_header(body)?),
            b"IDAT" => data.extend_from_slice(body),
            b"IEND" => break,
            // A palette or a transparent color: Windows knows what to do.
            b"PLTE" | b"tRNS" => return None,
            _ => {}
        }
    }
    let (width, height, channels) = header?;
    let stride = width as usize * channels;
    let rows = (stride + 1) * height as usize;
    // The two bytes before the compressed data are the zlib header.
    let mut lines = inflate(data.get(2..)?, rows)?;
    let mut bgra = Vec::with_capacity(width as usize * height as usize * 4);
    let mut above: &[u8] = &vec![0; stride];
    for line in lines.chunks_exact_mut(stride + 1) {
        let (filter, line) = line.split_first_mut()?;
        unfilter(*filter, line, above, channels)?;
        for pixel in line.chunks_exact(channels) {
            bgra.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel.get(3).copied().unwrap_or(255)]);
        }
        above = line;
    }
    Bitmap::new(width, height, bgra)
}

/// Width, height and channels; `None` for a format that `decode` does not read.
fn read_header(body: &[u8]) -> Option<(u32, u32, usize)> {
    let (width, body) = body.split_first_chunk()?;
    let (height, format) = body.split_first_chunk()?;
    let (width, height) = (u32::from_be_bytes(*width), u32::from_be_bytes(*height));
    let channels = match format {
        [8, 2, 0, 0, 0] => 3,
        [8, 6, 0, 0, 0] => 4,
        _ => return None,
    };
    ((1..=MAX_EDGE).contains(&width) && (1..=MAX_EDGE).contains(&height)).then_some((width, height, channels))
}

/// Undoes the filter of one line. `step` is the distance to the same channel of the pixel on the left.
fn unfilter(filter: u8, line: &mut [u8], above: &[u8], step: usize) -> Option<()> {
    /// `predict` gets the bytes on the left, above, and above on the left.
    fn add(line: &mut [u8], above: &[u8], step: usize, predict: impl Fn(u8, u8, u8) -> u8) {
        for i in 0..line.len().min(above.len()) {
            let (left, corner) = if i >= step { (line[i - step], above[i - step]) } else { (0, 0) };
            line[i] = line[i].wrapping_add(predict(left, above[i], corner));
        }
    }
    match filter {
        0 => {}
        1 => add(line, above, step, |left, _, _| left),
        2 => add(line, above, step, |_, up, _| up),
        3 => add(line, above, step, |left, up, _| ((u16::from(left) + u16::from(up)) / 2) as u8),
        4 => add(line, above, step, |left, up, corner| {
            let (a, b, c) = (i16::from(left), i16::from(up), i16::from(corner));
            let (to_left, to_up, to_corner) = ((b - c).abs(), (a - c).abs(), (a + b - 2 * c).abs());
            if to_left <= to_up && to_left <= to_corner {
                left
            } else if to_up <= to_corner {
                up
            } else {
                corner
            }
        }),
        _ => return None,
    }
    Some(())
}

/// The bits of a deflate stream, the first bit in the lowest place. After the end it gives zeros and counts them.
struct Bits<'a> {
    bytes: &'a [u8],
    buffer: u64,
    available: u32,
    missing: u32,
}

impl Bits<'_> {
    /// At least 48 bits in `buffer`.
    fn fill(&mut self) {
        while self.available < 48 {
            let byte = match self.bytes.split_first() {
                Some((&byte, rest)) => {
                    self.bytes = rest;
                    byte
                }
                None => {
                    self.missing += 8;
                    0
                }
            };
            self.buffer |= u64::from(byte) << self.available;
            self.available += 8;
        }
    }

    fn skip(&mut self, count: u32) {
        self.buffer >>= count;
        self.available -= count;
    }

    /// The next `count` bits (16 or fewer).
    fn take(&mut self, count: u32) -> usize {
        self.fill();
        let value = (self.buffer & ((1 << count) - 1)) as usize;
        self.skip(count);
        value
    }

    /// Whether the stream was read past its end.
    fn overrun(&self) -> bool {
        self.missing > self.available
    }
}

const MAX_CODE_LENGTH: usize = 15;
/// Codes up to this length are in the table; longer ones are rare and take the slow way.
const TABLE_BITS: usize = 10;

struct Huffman {
    /// For the next `TABLE_BITS` bits: the symbol and, in the low 4 bits, the length of its code; 0: a longer code.
    table: Vec<u16>,
    /// How many codes each length has, and the symbols in the order of their codes.
    counts: [u16; MAX_CODE_LENGTH + 1],
    symbols: Vec<u16>,
}

impl Huffman {
    fn new(lengths: &[u8]) -> Option<Self> {
        let mut counts = [0u16; MAX_CODE_LENGTH + 1];
        for &length in lengths {
            counts[usize::from(length)] += 1;
        }
        counts[0] = 0;
        let mut starts = [0u16; MAX_CODE_LENGTH + 2];
        let mut code = 0u32;
        let mut codes = [0u32; MAX_CODE_LENGTH + 1];
        for length in 1..=MAX_CODE_LENGTH {
            code = (code + u32::from(counts[length - 1])) << 1;
            codes[length] = code;
            if code + u32::from(counts[length]) > 1 << length {
                return None;
            }
            starts[length + 1] = starts[length] + counts[length];
        }
        let mut table = vec![0u16; 1 << TABLE_BITS];
        let mut symbols = vec![0u16; lengths.len()];
        for (symbol, &length) in lengths.iter().enumerate().filter(|(_, length)| **length > 0) {
            let length = usize::from(length);
            symbols[usize::from(starts[length])] = symbol as u16;
            starts[length] += 1;
            let code = codes[length];
            codes[length] += 1;
            if length <= TABLE_BITS {
                // The stream has the first bit of a code in the lowest place.
                let first = (code.reverse_bits() >> (32 - length)) as usize;
                for entry in table[first..].iter_mut().step_by(1 << length) {
                    *entry = (symbol as u16) << 4 | length as u16;
                }
            }
        }
        Some(Self { table, counts, symbols })
    }

    fn read(&self, bits: &mut Bits) -> Option<usize> {
        bits.fill();
        let entry = self.table[bits.buffer as usize & ((1 << TABLE_BITS) - 1)];
        if entry != 0 {
            bits.skip(u32::from(entry & 15));
            return Some(usize::from(entry >> 4));
        }
        let (mut code, mut first, mut index) = (0i32, 0i32, 0i32);
        for length in 1..=MAX_CODE_LENGTH {
            code |= (bits.buffer >> (length - 1) & 1) as i32;
            let count = i32::from(self.counts[length]);
            if code - count < first {
                bits.skip(length as u32);
                return self.symbols.get((index + code - first) as usize).map(|&symbol| usize::from(symbol));
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
        None
    }
}

/// Decompresses a raw deflate stream (RFC 1951) of exactly `size` bytes.
fn inflate(bytes: &[u8], size: usize) -> Option<Vec<u8>> {
    const LENGTH_BASE: [u16; 29] =
        [3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258];
    const LENGTH_BITS: [u8; 29] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0];
    const DISTANCE_BASE: [u16; 30] = [
        1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097, 6145,
        8193, 12289, 16385, 24577,
    ];
    const LENGTH_ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];

    let mut out = Vec::with_capacity(size);
    let mut bits = Bits { bytes, buffer: 0, available: 0, missing: 0 };
    loop {
        let last = bits.take(1) == 1;
        let (literals, distances) = match bits.take(2) {
            0 => {
                // Stored bytes start at the next whole byte.
                bits.skip(bits.available % 8);
                let length = bits.take(16);
                if bits.take(16) != length ^ 0xffff || length > size - out.len() {
                    return None;
                }
                for _ in 0..length {
                    out.push(bits.take(8) as u8);
                }
                if last {
                    break;
                }
                continue;
            }
            1 => {
                let mut lengths = [8; 288];
                lengths[144..256].fill(9);
                lengths[256..280].fill(7);
                (Huffman::new(&lengths)?, Huffman::new(&[5; 30])?)
            }
            2 => {
                let (literals, distances, codes) = (bits.take(5) + 257, bits.take(5) + 1, bits.take(4) + 4);
                let mut lengths = [0; 19];
                for &place in &LENGTH_ORDER[..codes] {
                    lengths[place] = bits.take(3) as u8;
                }
                let code = Huffman::new(&lengths)?;
                let mut lengths = Vec::with_capacity(literals + distances);
                while lengths.len() < literals + distances {
                    let (value, count) = match code.read(&mut bits)? {
                        16 => (*lengths.last()?, bits.take(2) + 3),
                        17 => (0, bits.take(3) + 3),
                        18 => (0, bits.take(7) + 11),
                        length => (length as u8, 1),
                    };
                    lengths.resize(lengths.len() + count, value);
                }
                let (literal, distance) = lengths.split_at(literals);
                (Huffman::new(literal)?, Huffman::new(distance.get(..distances)?)?)
            }
            _ => return None,
        };
        loop {
            match literals.read(&mut bits)? {
                256 => break,
                symbol if symbol < 256 => {
                    if out.len() == size {
                        return None;
                    }
                    out.push(symbol as u8);
                }
                symbol => {
                    let length = usize::from(*LENGTH_BASE.get(symbol - 257)?) + bits.take(u32::from(LENGTH_BITS[symbol - 257]));
                    let symbol = distances.read(&mut bits)?;
                    let distance = usize::from(*DISTANCE_BASE.get(symbol)?) + bits.take((symbol as u32 / 2).saturating_sub(1));
                    if distance > out.len() || length > size - out.len() {
                        return None;
                    }
                    // The copy can overlap its own output.
                    for from in out.len() - distance..out.len() - distance + length {
                        out.push(out[from]);
                    }
                }
            }
            if bits.overrun() {
                return None;
            }
        }
        if last {
            break;
        }
    }
    (out.len() == size && !bits.overrun()).then_some(out)
}
