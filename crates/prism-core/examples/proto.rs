// What does one existence check cost? (scratch)
use std::time::Instant;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetFileAttributesW(p: *const u16) -> u32;
    fn GetCurrentThread() -> isize;
    fn QueryThreadCycleTime(t: isize, c: *mut u64) -> i32;
}
fn cyc() -> u64 { let mut c = 0; unsafe { QueryThreadCycleTime(GetCurrentThread(), &mut c) }; c }
fn main() {
    let paths: Vec<String> = std::fs::read_to_string(std::env::args().nth(1).unwrap()).unwrap().lines().map(String::from).collect();
    let run = |name: &str, f: &dyn Fn(&str) -> bool| {
        let mut best = (f64::MAX, u64::MAX, 0);
        for _ in 0..15 {
            let (t, c) = (Instant::now(), cyc());
            let n = paths.iter().filter(|p| f(p)).count();
            let r = (t.elapsed().as_secs_f64() * 1e6 / paths.len() as f64, (cyc() - c) / paths.len() as u64, n);
            if r.0 < best.0 { best = r; }
        }
        println!("{name:<28} {:.1} us, {} cycles each, {} of {} exist", best.0, best.1, best.2, paths.len());
    };
    run("Path::exists", &|p| std::path::Path::new(p).exists());
    run("symlink_metadata", &|p| std::fs::symlink_metadata(p).is_ok());
    run("GetFileAttributesW", &|p| { let w: Vec<u16> = std::ffi::OsStr::new(p).encode_wide().chain([0]).collect(); unsafe { GetFileAttributesW(w.as_ptr()) != u32::MAX } });
    run("open handle, no access", &|p| std::fs::OpenOptions::new().access_mode(0).custom_flags(0x0200_0000).open(p).is_ok());
}
