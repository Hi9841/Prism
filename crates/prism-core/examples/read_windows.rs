//! Reads a list from Windows as Prism does, in a child process, into a folder
//! of your choice, and prints what it cost the child and this process.
//!
//! `read_windows <folder> tools|settings|apps|all-apps`
//!
//! `apps` walks the Start Menu and the folders of installed programs.

use std::path::PathBuf;
use std::time::Instant;

use prism_core::reader::{self, List};
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::Win32::System::WindowsProgramming::QueryProcessCycleTime;

fn megacycles() -> f64 {
    let mut cycles = 0;
    let _ = unsafe { QueryProcessCycleTime(GetCurrentProcess(), &mut cycles) };
    cycles as f64 / 1e6
}

fn main() {
    if reader::run_if_requested() {
        return;
    }
    let mut args = std::env::args().skip(1);
    let folder = PathBuf::from(args.next().expect("usage: read_windows <folder> <list>"));
    std::fs::create_dir_all(&folder).expect("the folder");
    let name = args.next().expect("a list");
    let list = List::ALL.into_iter().find(|list| list.name() == name).expect("tools, settings, apps or all-apps");
    reader::use_child_process();
    let (started, before) = (Instant::now(), megacycles());
    let result = reader::read(&folder, list);
    println!("{name}: {result:?} in {:.0} ms, {:.1} Mcycles in this process", started.elapsed().as_secs_f64() * 1e3, megacycles() - before);
    for entry in std::fs::read_dir(&folder).expect("the folder").flatten() {
        println!("  {} {} bytes", entry.file_name().to_string_lossy(), entry.metadata().map_or(0, |file| file.len()));
    }
}
