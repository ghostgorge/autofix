//! 以管理员身份读取正在使用的系统盘，核对极速模式的结果。由 CI 在 Windows 上运行。

#![cfg(windows)]

use autofix::index::{Index, flag};
use autofix::scan::{Options, Progress, scan_tree};
use autofix::{ntfs, platform};
use parking_lot::RwLock;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// 用极速模式读取整个系统盘。
fn read_volume() -> Index {
    let root = "C:\\";
    let dev = platform::open_volume(root)
        .expect("系统盘不是 NTFS")
        .expect("打不开磁盘，需要管理员权限");
    let fast = RwLock::new(Index::new());
    let id = fast.write().add_root(root);
    let t = Instant::now();
    assert!(ntfs::scan_volume(&dev, &fast, id, &Progress::default()).unwrap());
    let fast = fast.into_inner();
    println!("极速模式：{} 项，{:?}", fast.len(), t.elapsed());
    fast
}

/// 列出和逐个文件夹扫描不一致的路径，以及检查的总数。
fn differences(fast: &Index, dir: &str) -> (Vec<String>, usize) {
    let walked = RwLock::new(Index::new());
    let id = walked.write().add_root(dir);
    let t = Instant::now();
    scan_tree(
        &walked,
        id,
        PathBuf::from(dir),
        &Progress::default(),
        &Options::default(),
    );
    let walked = walked.into_inner();
    let time = t.elapsed();

    let (mut total, mut wrong) = (0, Vec::new());
    for id in 0..walked.len() as u32 {
        let e = walked.get(id);
        if e.flags & flag::ROOT != 0 {
            continue;
        }
        total += 1;
        let path = walked.path_string(id);
        let found = fast.lookup(Path::new(&path)).map(|i| fast.get(i));
        // 正在写入的文件，目录里登记的大小会滞后，以打开文件得到的大小为准。
        let real_size = || std::fs::metadata(&path).map_or(e.size, |m| m.len());
        let same = found.is_some_and(|f| {
            f.is_dir() == e.is_dir() && (e.is_dir() || f.size == e.size || f.size == real_size())
        });
        if !same {
            if wrong.len() < 20 {
                let fast = found.map(|f| f.size);
                println!("不一致：{path}，遍历 {}，极速 {fast:?}", e.size);
            }
            wrong.push(path);
        }
    }
    println!(
        "{dir}：普通扫描 {total} 项，{time:?}，不一致 {} 项",
        wrong.len()
    );
    (wrong, total)
}

#[test]
#[ignore = "需要管理员权限"]
fn fast_mode_matches_directory_walk() {
    let mut fast = read_volume();
    for dir in ["C:\\Windows\\System32\\drivers", "C:\\Program Files"] {
        let (mut wrong, total) = differences(&fast, dir);
        assert!(total > 100, "{dir} 里的文件太少");
        // 系统正在运行，自动更新会在两次扫描之间换掉文件。重新读一遍，
        // 只有同一个文件两次都不一致，才是解析有错。
        if !wrong.is_empty() {
            fast = read_volume();
            let again = differences(&fast, dir).0;
            wrong.retain(|p| again.contains(p));
        }
        assert!(wrong.is_empty(), "{dir} 里解析有误：{wrong:?}");
    }
}
