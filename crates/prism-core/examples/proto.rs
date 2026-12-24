use std::time::Instant;

fn class(byte: u8) -> usize {
    match byte {
        b'a'..=b'z' => (byte - b'a') as usize,
        b'0'..=b'9' => 26,
        b'.' => 27,
        b'_' | b'-' | b' ' => 28,
        0x80..=0xff => 29,
        _ => 30,
    }
}
#[allow(dead_code)]
fn class40(byte: u8) -> usize {
    match byte {
        b'a'..=b'z' => (byte - b'a') as usize,
        b'0'..=b'9' => 26 + (byte - b'0') as usize,
        b'.' => 36,
        b'_' | b'-' | b' ' => 37,
        0x80..=0xff => 38,
        _ => 39,
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let raw = std::fs::read(&args[1]).unwrap();
    let mut secs = vec![];
    let mut o = 16;
    while o + 8 <= raw.len() {
        let n = u64::from_le_bytes(raw[o..o + 8].try_into().unwrap()) as usize;
        secs.push((o + 8, n));
        o += 8 + n + 4;
        o += (8 - o % 8) % 8;
    }
    let u32s = |i: usize| -> Vec<u32> {
        raw[secs[i].0..secs[i].0 + secs[i].1].chunks(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect()
    };
    let len_offsets = u32s(2);
    let text = &raw[secs[3].0..secs[3].0 + secs[3].1];
    let ends = u32s(4);
    let n = ends.len();
    println!("names {n}");
    let mut cum = 0;
    for l in 0..256 {
        let c = len_offsets[l + 1] - len_offsets[l];
        cum += c;
        if l % 8 == 0 || l < 12 {
            print!("{l}:{c}({:.0}%) ", cum as f64 * 100.0 / n as f64);
        }
    }
    println!();
    let nonempty = (0..256).filter(|&l| len_offsets[l + 1] > len_offsets[l]).count();
    println!("nonempty buckets {nonempty}");
    let start = |i: usize| if i == 0 { 0 } else { ends[i - 1] as usize };
    let mut first = [0usize; 256];
    for i in 0..n {
        if ends[i] as usize > start(i) {
            first[text[start(i)] as usize] += 1;
        }
    }
    let mut f: Vec<(usize, char)> = first.iter().enumerate().map(|(b, &c)| (c, b as u8 as char)).collect();
    f.sort_by(|a, b| b.cmp(a));
    println!("first letters {:?}", &f[..24]);

    let queries = std::fs::read_to_string(&args[2]).unwrap();
    let tokens: Vec<&str> = queries.lines().filter(|q| !q.contains(' ') && !q.contains('*') && q.chars().count() >= 3).step_by(17).collect();
    let typed = ["rep", "repo", "repor", "report", "chr", "chro", "chrome", "scr", "scre", "screen", "screenshot", "notepad", "note", "music", "mus", "bluetooth", "readme", "readme.md", "chorme", ".pdf", "index.html", "package.json", "cargo.toml"];

    let words_n = n.div_ceil(64);
    let mut letters = vec![0u64; 31 * words_n];
    for i in 0..n {
        for &b in &text[start(i)..ends[i] as usize] {
            letters[class(b) * words_n + i / 64] |= 1 << (i % 64);
        }
    }
    let tri_hash = |w: &[u8], rows: usize| -> usize {
        let v = (class(w[0]) * 961 + class(w[1]) * 31 + class(w[2])) as u32;
        (v.wrapping_mul(0x9E37_79B1) >> 16) as usize % rows
    };
    type Row = Box<dyn Fn(&[u8]) -> usize>;
    let kinds: Vec<(String, usize, usize, usize, Row)> = vec![
        ("bi64".into(), 961, 2, 64, Box::new(|w| class(w[0]) * 31 + class(w[1]))),
        ("tri1024x64".into(), 1024, 3, 64, Box::new(move |w| tri_hash(w, 1024))),
        ("tri2048x64".into(), 2048, 3, 64, Box::new(move |w| tri_hash(w, 2048))),
        ("tri2048x128".into(), 2048, 3, 128, Box::new(move |w| tri_hash(w, 2048))),
        ("tri4096x128".into(), 4096, 3, 128, Box::new(move |w| tri_hash(w, 4096))),
        ("tri1024x32".into(), 1024, 3, 32, Box::new(move |w| tri_hash(w, 1024))),
    ];
    let letter_pass = |q: &[u8]| -> Vec<u64> {
        let mut acc = vec![u64::MAX; words_n];
        let mut seen = 0u32;
        for &b in q {
            if seen >> class(b) & 1 == 0 {
                seen |= 1 << class(b);
                for (a, r) in acc.iter_mut().zip(&letters[class(b) * words_n..]) { *a &= r; }
            }
        }
        acc
    };
    let all: Vec<&str> = tokens.iter().copied().filter(|t| t.len() >= 3).collect();
    let passes: Vec<Vec<u64>> = all.iter().map(|q| letter_pass(q.as_bytes())).collect();
    let typed_pass: Vec<Vec<u64>> = typed.iter().map(|q| letter_pass(q.as_bytes())).collect();
    let count = |v: &[u64]| v.iter().map(|w| w.count_ones() as usize).sum::<usize>();
    let report = |label: &str, f: &dyn Fn(&[u8], &[u64]) -> usize| {
        let mut c: Vec<usize> = all.iter().zip(&passes).map(|(q, p)| f(q.as_bytes(), p)).collect();
        let mean = c.iter().sum::<usize>() / c.len();
        c.sort();
        println!("{label}: mean {mean} median {} p75 {} p90 {}", c[c.len() / 2], c[c.len() * 3 / 4], c[c.len() * 9 / 10]);
        for (q, p) in typed.iter().zip(&typed_pass) { print!("{q}:{} ", f(q.as_bytes(), p)); }
        println!();
    };
    report("letters", &|_, p| count(p));
    for (label, rows, gram, block, row) in &kinds {
        let blocks = n.div_ceil(*block);
        let words = blocks.div_ceil(64);
        let mut bits = vec![0u64; rows * words];
        for i in 0..n {
            let b = i / block;
            for w in text[start(i)..ends[i] as usize].windows(*gram) {
                bits[row(w) * words + b / 64] |= 1 << (b % 64);
            }
        }
        let set = bits.iter().map(|w| w.count_ones() as usize).sum::<usize>();
        println!("-- {label} {:.2} MB density {:.3}", bits.len() as f64 * 8e-6, set as f64 / (rows * blocks) as f64);
        report(label, &|q, p| {
            let mut acc = vec![u64::MAX; words];
            for w in q.windows(*gram) {
                let r = row(w) * words;
                for k in 0..words { acc[k] &= bits[r + k]; }
            }
            (0..n).filter(|i| p[i / 64] >> (i % 64) & 1 == 1 && acc[i / block / 64] >> (i / block % 64) & 1 == 1).count()
        });
    }
}
