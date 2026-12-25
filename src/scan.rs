//! 多线程目录遍历。不需要管理员权限，适用于任何文件系统。

use crate::index::{Id, Index, NewEntry, flag};
use parking_lot::{Condvar, Mutex, RwLock};
use std::fs::{self, Metadata};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::UNIX_EPOCH;

#[derive(Default)]
pub struct Progress {
    pub items: AtomicU64,
    /// 没有权限等原因读不了的文件夹数。
    pub unreadable: AtomicU64,
    pub cancel: AtomicBool,
}

/// 读到一个文件夹的内容后询问是否保留。返回 false 时整个文件夹视为空。
pub type KeepDir<'a> = &'a (dyn Fn(&Path, &[NewEntry]) -> bool + Sync);

pub struct Options<'a> {
    pub recurse: bool,
    pub keep_dir: Option<KeepDir<'a>>,
}

impl Default for Options<'_> {
    fn default() -> Self {
        Options {
            recurse: true,
            keep_dir: None,
        }
    }
}

pub fn mtime_of(meta: &Metadata) -> u32 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs().min(u32::MAX as u64) as u32)
}

/// Windows 文件属性到索引标志位的映射，目录遍历和 MFT 解析共用。
pub fn attr_flags(attrs: u32) -> u8 {
    const HIDDEN: u32 = 0x2;
    const SYSTEM: u32 = 0x4;
    const OFFLINE: u32 = 0x1000;
    const RECALL_ON_OPEN: u32 = 0x4_0000;
    const RECALL_ON_DATA_ACCESS: u32 = 0x40_0000;
    let mut f = 0;
    if attrs & HIDDEN != 0 {
        f |= flag::HIDDEN;
    }
    if attrs & SYSTEM != 0 {
        f |= flag::SYSTEM;
    }
    if attrs & (OFFLINE | RECALL_ON_OPEN | RECALL_ON_DATA_ACCESS) != 0 {
        f |= flag::NOSPACE;
    }
    f
}

pub fn describe(name: String, meta: &Metadata) -> NewEntry {
    let ft = meta.file_type();
    let mut flags = 0;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        flags |= attr_flags(meta.file_attributes());
        // 指向目录的联接点本身带有目录属性，按文件夹显示但不进入。
        if ft.is_symlink() && meta.file_attributes() & 0x10 != 0 {
            flags |= flag::DIR;
        }
    }
    #[cfg(not(windows))]
    if name.starts_with('.') {
        flags |= flag::HIDDEN;
    }
    if ft.is_dir() {
        flags |= flag::DIR;
    }
    if ft.is_symlink() {
        flags |= flag::LINK;
    }
    NewEntry {
        name,
        size: if ft.is_file() { meta.len() } else { 0 },
        mtime: mtime_of(meta),
        flags,
    }
}

pub fn read_dir(path: &Path) -> std::io::Result<Vec<NewEntry>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(path)? {
        // 单个条目读取失败（例如刚被删除）不影响其余条目。
        let Ok(entry) = entry else { continue };
        let Ok(meta) = entry.metadata() else { continue };
        out.push(describe(
            entry.file_name().to_string_lossy().into_owned(),
            &meta,
        ));
    }
    Ok(out)
}

struct Queue {
    dirs: Vec<(Id, PathBuf)>,
    /// 正在读取、可能还会产生子目录的线程数。
    busy: usize,
}

/// 扫描 `path` 并把内容挂到已有条目 `root` 下。边扫描边写入，过程中索引可以同时被搜索。
/// 返回 false 表示被取消。
pub fn scan_tree(
    index: &RwLock<Index>,
    root: Id,
    path: PathBuf,
    progress: &Progress,
    opts: &Options<'_>,
) -> bool {
    let threads = std::thread::available_parallelism()
        .map_or(4, |n| n.get() * 2)
        .clamp(4, 16);
    let queue = Mutex::new(Queue {
        dirs: vec![(root, path)],
        busy: 0,
    });
    let ready = Condvar::new();

    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                loop {
                    let (id, dir) = {
                        let mut q = queue.lock();
                        loop {
                            if progress.cancel.load(Relaxed) {
                                ready.notify_all();
                                return;
                            }
                            if let Some(job) = q.dirs.pop() {
                                q.busy += 1;
                                break job;
                            }
                            if q.busy == 0 {
                                ready.notify_all();
                                return;
                            }
                            ready.wait(&mut q);
                        }
                    };

                    let mut found = Vec::new();
                    match read_dir(&dir) {
                        Ok(list) if opts.keep_dir.is_some_and(|keep| !keep(&dir, &list)) => {}
                        Ok(list) => {
                            progress.items.fetch_add(list.len() as u64, Relaxed);
                            let base = index.write().add_children(id, &list);
                            if opts.recurse {
                                for (i, e) in list.iter().enumerate() {
                                    if e.flags & (flag::DIR | flag::LINK) == flag::DIR {
                                        found.push((base + i as Id, dir.join(&e.name)));
                                    }
                                }
                            }
                        }
                        Err(_) => {
                            progress.unreadable.fetch_add(1, Relaxed);
                        }
                    }

                    let mut q = queue.lock();
                    let new_jobs = found.len();
                    q.dirs.append(&mut found);
                    q.busy -= 1;
                    let finished = q.busy == 0 && q.dirs.is_empty();
                    drop(q);
                    if finished {
                        ready.notify_all();
                    } else {
                        // 当前线程自己会取走一个，只需为其余的唤醒等待者。
                        for _ in 1..new_jobs.min(threads) {
                            ready.notify_one();
                        }
                    }
                }
            });
        }
    });
    !progress.cancel.load(Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walks_nested_folders() {
        let tmp = tempfile::tempdir().unwrap();
        let mut expected = 0u64;
        for i in 0..20 {
            let d = tmp.path().join(format!("d{i}/深/er"));
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("f.bin"), vec![0u8; i * 10]).unwrap();
            expected += i as u64 * 10;
        }
        let index = RwLock::new(Index::new());
        let root = index.write().add_root(tmp.path().to_str().unwrap());
        let progress = Progress::default();
        assert!(scan_tree(
            &index,
            root,
            tmp.path().into(),
            &progress,
            &Options::default()
        ));
        let ix = index.read();
        assert_eq!(ix.file_count(), 20);
        assert_eq!(ix.dir_count(), 61);
        assert_eq!(ix.get(root).size, expected);
        assert!(
            ix.lookup(&tmp.path().join("d7").join("深").join("er").join("f.bin"))
                .is_some()
        );
    }

    #[test]
    fn options_limit_the_walk() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join("app")).unwrap();
        fs::write(tmp.path().join("app/x.dll"), "x").unwrap();
        fs::write(tmp.path().join("a.txt"), "x").unwrap();
        let run = |opts: Options<'_>| {
            let index = RwLock::new(Index::new());
            let root = index.write().add_root(tmp.path().to_str().unwrap());
            scan_tree(&index, root, tmp.path().into(), &Progress::default(), &opts);
            index.into_inner().file_count()
        };
        assert_eq!(run(Options::default()), 2);
        assert_eq!(
            run(Options {
                recurse: false,
                keep_dir: None
            }),
            1
        );
        let keep = |_: &Path, l: &[NewEntry]| !l.iter().any(|e| e.name.ends_with(".dll"));
        assert_eq!(
            run(Options {
                recurse: true,
                keep_dir: Some(&keep)
            }),
            1
        );
    }
}
