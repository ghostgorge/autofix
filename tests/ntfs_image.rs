//! 用真实 NTFS 镜像核对 MFT 解析结果，由 scripts/test-ntfs.sh 准备镜像后运行。

#![cfg(unix)]

use autofix::index::{Index, flag};
use autofix::scan::{Options, Progress, scan_tree};
use parking_lot::RwLock;
use std::collections::BTreeMap;
use std::fs::File;
use std::path::PathBuf;
use std::time::Instant;

type Listing = BTreeMap<String, (bool, u64, u32)>;

fn listing(ix: &Index, strip: &str) -> Listing {
    (0..ix.len() as u32)
        .filter(|&id| ix.get(id).flags & flag::ROOT == 0)
        .map(|id| {
            let e = ix.get(id);
            let path = ix.path_string(id).strip_prefix(strip).unwrap().to_owned();
            (
                path,
                (e.is_dir(), if e.is_dir() { 0 } else { e.size }, e.mtime),
            )
        })
        .collect()
}

#[test]
#[ignore = "需要 NTFS_IMAGE 和 NTFS_MOUNT，见 scripts/test-ntfs.sh"]
fn mft_matches_directory_walk() {
    let image = std::env::var("NTFS_IMAGE").unwrap();
    let mount = std::env::var("NTFS_MOUNT").unwrap();

    let walked = RwLock::new(Index::new());
    let root = walked.write().add_root(&mount);
    let t = Instant::now();
    scan_tree(
        &walked,
        root,
        PathBuf::from(&mount),
        &Progress::default(),
        &Options::default(),
    );
    let walk_time = t.elapsed();

    let parsed = RwLock::new(Index::new());
    let root = parsed.write().add_root("/");
    let t = Instant::now();
    let dev = File::open(image).unwrap();
    assert!(autofix::ntfs::scan_volume(&dev, &parsed, root, &Progress::default()).unwrap());
    let mft_time = t.elapsed();

    let walked = listing(&walked.read(), &format!("{mount}/"));
    let parsed_ix = parsed.read();
    let parsed = listing(&parsed_ix, "/");
    println!(
        "条目 {}，遍历 {walk_time:?}，MFT {mft_time:?}",
        parsed.len()
    );
    for (path, info) in &walked {
        assert_eq!(parsed.get(path), Some(info), "MFT 结果不一致: {path}");
    }
    for path in parsed.keys() {
        assert!(walked.contains_key(path), "MFT 多出: {path}");
    }
    assert!(!walked.is_empty());

    // hard.bin 与 multi.bin 是同一个文件，只应计一次空间。
    let hard = parsed_ix.lookup("/hard.bin".as_ref()).unwrap();
    let multi = parsed_ix.lookup("/multi.bin".as_ref()).unwrap();
    let counted: u64 = [hard, multi]
        .iter()
        .map(|&i| parsed_ix.get(i).counted_size())
        .sum();
    assert_eq!(counted, parsed_ix.get(hard).size);
}
