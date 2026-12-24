//! What does the exclusion list do to an index? It works on a COPY of a data
//! folder: it brings `file-index-exclusions.txt` up to date, as a start of Prism
//! does, applies the list to the snapshot, and saves both in the copy. It walks
//! nothing. From the disk it reads only the cache tag files that the index names.
//!
//! `exclusions_audit <copy of a data folder> [folder names]`
//!
//! It prints, for each folder name that a rule took, how many folders and how
//! many entries went out of the index, the largest first. With `folder names`
//! it prints that many folder paths for each name too.

use std::collections::HashMap;
use std::path::Path;
use std::time::Instant;

use prism_core::catalog::exclusions::{self, is_cache_tag, CACHE_TAG_FILE};
use prism_core::catalog::store::{FsChange, FsNode};
use prism_core::catalog::FileIndex;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let folder = Path::new(args.first().expect("usage: exclusions_audit <copy of a data folder> [folder names]"));
    let samples: usize = args.get(1).map_or(0, |count| count.parse().expect("a number"));

    let index = FileIndex::default();
    index.init(folder);
    let store = index.store_handle();
    let rules = exclusions::load(folder);
    for meta in store.volumes() {
        let slot = store.volume_slot(&meta.volume_id).expect("a volume of the store");
        let before = store.live_count(slot);
        let started = Instant::now();
        let change = store.compare_exclusions(slot, &rules);
        let compared = started.elapsed();
        let tagged = change.tagged.into_iter().filter(|folder| is_cache_tag(&Path::new(&folder.path).join(CACHE_TAG_FILE)));
        let mut hide: Vec<(FsNode, bool)> = tagged.map(|folder| (folder.node, true)).collect();
        hide.extend(change.hide.into_iter().map(|node| (node, false)));
        println!("{}: {} folders out, {} no longer out (not walked here)", meta.mount_path, hide.len(), change.show.len());

        // The paths have to be read before the folders are hidden.
        let mut by_name: HashMap<String, Vec<String>> = HashMap::new();
        for (node, is_tagged) in &hide {
            let name = if *is_tagged { "<cachedir.tag>".to_string() } else { node.name.to_lowercase() };
            by_name.entry(name).or_default().extend(store.folder_path(slot, node.record));
        }
        let started = Instant::now();
        let changes: Vec<FsChange> = hide.into_iter().map(|(node, _)| FsChange::Upsert(node)).collect();
        store.apply(slot, &changes);
        store.finish_exclusions(slot, rules.fingerprint());
        let after = store.live_count(slot);
        println!(
            "entries {before} -> {after} ({:.1}%), compared in {} ms, applied in {} ms",
            after as f64 * 100.0 / before.max(1) as f64,
            compared.as_millis(),
            started.elapsed().as_millis(),
        );
        let mut names: Vec<_> = by_name.into_iter().collect();
        names.sort_by_key(|(name, paths)| (std::cmp::Reverse(paths.len()), name.clone()));
        for (name, paths) in names {
            println!("{:>7}  {name}", paths.len());
            for path in paths.iter().take(samples) {
                println!("             {path}");
            }
        }
    }
    let started = Instant::now();
    let (path, bytes) = store.save_and_map_in(folder).expect("save");
    println!("saved {} ({:.1} MB) in {} ms", path.display(), bytes as f64 / 1e6, started.elapsed().as_millis());
}
