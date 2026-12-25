//! 索引的生命周期：启动时载入缓存、后台重新扫描、监听变化、退出时保存。

use crate::config;
use crate::index::{Id, Index, NewEntry, flag};
use crate::ntfs;
use crate::platform;
use crate::scan::{Options, Progress, describe, mtime_of, scan_tree};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, unbounded};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use parking_lot::{Mutex, RwLock};
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// 合并短时间内的变化，避免下载大文件时频繁更新。
const SETTLE: Duration = Duration::from_millis(400);
/// 变化太多时放弃逐条处理，改为整体重扫。
const MAX_PENDING: usize = 50_000;
/// 自动重扫之间的最短间隔。
const RESCAN_COOLDOWN: Duration = Duration::from_secs(300);
/// 已删除条目积累到这个数量后重扫一次以回收内存。
const MAX_DEAD: usize = 300_000;

#[derive(Clone, PartialEq, Debug, Default)]
pub enum Phase {
    #[default]
    Loading,
    Scanning(String),
    Ready,
}

#[derive(Clone, Debug)]
pub struct RootStatus {
    pub path: String,
    /// 通过 MFT 读取，否则为逐个目录遍历。
    pub fast: bool,
    pub seconds: f32,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Status {
    pub phase: Phase,
    pub roots: Vec<RootStatus>,
    pub watch_error: Option<String>,
}

pub struct Shared {
    pub index: RwLock<Index>,
    /// 整个索引被替换时递增，旧编号随之失效。只在持有写锁时修改。
    pub generation: AtomicU64,
    /// 索引内容有任何变化时递增。
    pub revision: AtomicU64,
    pub progress: Progress,
    pub status: Mutex<Status>,
    /// 通知界面刷新。
    pub wake: Box<dyn Fn() + Send + Sync>,
    changes: Mutex<HashSet<PathBuf>>,
    overflow: AtomicBool,
}

impl Shared {
    pub fn new(wake: Box<dyn Fn() + Send + Sync>) -> Arc<Shared> {
        Arc::new(Shared {
            index: RwLock::new(Index::new()),
            generation: AtomicU64::new(1),
            revision: AtomicU64::new(1),
            progress: Progress::default(),
            status: Mutex::new(Status::default()),
            wake,
            changes: Mutex::new(HashSet::new()),
            overflow: AtomicBool::new(false),
        })
    }

    fn replace_index(&self, new: Index) {
        let mut ix = self.index.write();
        let old = std::mem::replace(&mut *ix, new);
        self.generation.fetch_add(1, Relaxed);
        self.revision.fetch_add(1, Relaxed);
        drop(ix);
        // 释放百万条目需要一点时间，放在锁外。
        drop(old);
    }

    fn set_phase(&self, phase: Phase) {
        self.status.lock().phase = phase;
        (self.wake)();
    }

    fn note_event(&self, event: notify::Result<notify::Event>) {
        let Ok(event) = event else {
            self.overflow.store(true, Relaxed);
            return;
        };
        if event.need_rescan() {
            self.overflow.store(true, Relaxed);
        }
        if event.kind.is_access() {
            return;
        }
        let mut pending = self.changes.lock();
        if pending.len() < MAX_PENDING {
            pending.extend(event.paths);
        } else {
            self.overflow.store(true, Relaxed);
        }
    }
}

enum Command {
    Scan(Vec<String>),
    Quit,
}

pub struct Engine {
    pub shared: Arc<Shared>,
    commands: Sender<Command>,
    worker: Option<JoinHandle<()>>,
}

impl Engine {
    /// `cache` 为 `None` 时不读写磁盘缓存。
    pub fn start(shared: Arc<Shared>, roots: Vec<String>, cache: Option<PathBuf>) -> Engine {
        let (tx, rx) = unbounded();
        let mut worker = Worker {
            shared: shared.clone(),
            commands: rx,
            roots,
            cache,
            watcher: None,
            last_scan: Instant::now(),
            saved_revision: 0,
            complete: false,
        };
        let handle = std::thread::Builder::new()
            .name("index".into())
            .spawn(move || worker.run())
            .expect("无法创建索引线程");
        Engine {
            shared,
            commands: tx,
            worker: Some(handle),
        }
    }

    pub fn rescan(&self, roots: Vec<String>) {
        self.shared.progress.cancel.store(true, Relaxed);
        let _ = self.commands.send(Command::Scan(roots));
    }

    /// 停止后台线程并保存缓存。
    pub fn shutdown(&mut self) {
        let _ = self.commands.send(Command::Quit);
        if let Some(w) = self.worker.take() {
            // 线程可能正要开始新的扫描并清除取消标志，所以反复设置直到它退出。
            while !w.is_finished() {
                self.shared.progress.cancel.store(true, Relaxed);
                std::thread::sleep(Duration::from_millis(5));
            }
            let _ = w.join();
        }
    }
}

struct Worker {
    shared: Arc<Shared>,
    commands: Receiver<Command>,
    roots: Vec<String>,
    cache: Option<PathBuf>,
    watcher: Option<RecommendedWatcher>,
    last_scan: Instant,
    saved_revision: u64,
    /// 当前索引来自一次完整的扫描或缓存，可以保存。
    complete: bool,
}

impl Worker {
    fn run(&mut self) {
        self.load_cache();
        self.scan();
        loop {
            match self.commands.recv_timeout(SETTLE) {
                Ok(Command::Quit) | Err(RecvTimeoutError::Disconnected) => break,
                Ok(Command::Scan(roots)) => {
                    // 连续点了几次就只执行最后一次；Quit 不能被吞掉。
                    self.roots = roots;
                    let mut quit = false;
                    while let Ok(c) = self.commands.try_recv() {
                        match c {
                            Command::Scan(r) => self.roots = r,
                            Command::Quit => quit = true,
                        }
                    }
                    if quit {
                        break;
                    }
                    self.scan();
                }
                Err(RecvTimeoutError::Timeout) => {
                    let dead = {
                        let ix = self.shared.index.read();
                        ix.len() - ix.file_count() - ix.dir_count()
                    };
                    let stale = self.shared.overflow.load(Relaxed) || dead > MAX_DEAD;
                    if stale && self.last_scan.elapsed() > RESCAN_COOLDOWN {
                        self.scan();
                    } else {
                        self.apply_changes();
                    }
                }
            }
        }
        self.save_cache();
    }

    fn load_cache(&mut self) {
        let Some(path) = &self.cache else { return };
        let Ok(mut file) = fs::File::open(path) else {
            return;
        };
        let Ok(ix) = Index::load(&mut file) else {
            return;
        };
        let cached: Vec<&str> = ix.roots().iter().map(|&r| ix.name(r)).collect();
        if cached != self.roots {
            return;
        }
        self.shared.replace_index(ix);
        self.saved_revision = self.shared.revision.load(Relaxed);
        self.complete = true;
        (self.shared.wake)();
    }

    fn save_cache(&mut self) {
        let Some(path) = &self.cache else { return };
        let revision = self.shared.revision.load(Relaxed);
        if !self.complete || revision == self.saved_revision {
            return;
        }
        let ix = self.shared.index.read();
        // 缓存只影响下次启动速度，写不了就算了。
        if config::write_atomic(path, |mut w| ix.save(&mut w)).is_ok() {
            self.saved_revision = revision;
        }
    }

    fn watch(&mut self) {
        self.watcher = None;
        self.shared.changes.lock().clear();
        let sink = self.shared.clone();
        let mut problem = None;
        match notify::recommended_watcher(move |e| sink.note_event(e)) {
            Ok(mut w) => {
                for r in &self.roots {
                    if let Err(e) = w.watch(Path::new(r), RecursiveMode::Recursive) {
                        problem = Some(format!("{r}：{e}"));
                    }
                }
                self.watcher = Some(w);
            }
            Err(e) => problem = Some(e.to_string()),
        }
        self.shared.status.lock().watch_error = problem;
    }

    fn scan(&mut self) {
        let shared = self.shared.clone();
        shared.progress.cancel.store(false, Relaxed);
        shared.overflow.store(false, Relaxed);
        shared.status.lock().roots.clear();
        // 命令可能在清除取消标志之前刚刚到达，此时让主循环先去处理它。
        if !self.commands.is_empty() {
            return;
        }
        // 先开始监听再扫描，扫描期间的变化留到之后补上。
        self.watch();

        // 首次扫描直接写进正在使用的索引，边扫边能搜；之后的扫描另建一份，完成后替换。
        let live = shared.index.read().is_empty();
        let fresh = RwLock::new(Index::new());
        let target = if live { &shared.index } else { &fresh };
        let mut finished = true;
        for root in self.roots.clone() {
            shared.set_phase(Phase::Scanning(root.clone()));
            shared.progress.items.store(0, Relaxed);
            let started = Instant::now();
            let id = target.write().add_root(&root);
            let (done, fast, error) = scan_root(&shared, target, id, &root);
            shared.status.lock().roots.push(RootStatus {
                path: root,
                fast,
                seconds: started.elapsed().as_secs_f32(),
                error,
            });
            shared.revision.fetch_add(1, Relaxed);
            if !done {
                finished = false;
                break;
            }
        }
        if finished {
            if !live {
                shared.replace_index(fresh.into_inner());
            }
            self.complete = true;
            self.last_scan = Instant::now();
            self.apply_changes();
            self.save_cache();
        } else if live {
            shared.replace_index(Index::new());
            self.complete = false;
        }
        shared.set_phase(Phase::Ready);
    }

    fn apply_changes(&mut self) {
        let mut paths: Vec<PathBuf> = {
            let mut pending = self.shared.changes.lock();
            if pending.is_empty() {
                return;
            }
            std::mem::take(&mut *pending).into_iter().collect()
        };
        // 先处理上级，这样新文件夹里的文件能找到归属。
        paths.sort_by_key(|p| p.as_os_str().len());
        let mut changed = false;
        for p in paths {
            changed |= self.apply_one(&p);
        }
        if changed {
            self.shared.revision.fetch_add(1, Relaxed);
            (self.shared.wake)();
        }
    }

    /// 让索引中的 `path` 与磁盘一致，返回是否有改动。
    fn apply_one(&self, path: &Path) -> bool {
        let shared = &self.shared;
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return false;
        };
        let name = name.to_string_lossy().into_owned();
        let existing = shared.index.read().lookup(path);
        let meta = match fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let Some(id) = existing else { return false };
                shared.index.write().remove(id);
                return true;
            }
            // 没有权限不代表文件不存在。
            Err(_) => return false,
        };
        let entry = describe(name, &meta);
        if let Some(id) = existing {
            let old = *shared.index.read().get(id);
            if old.flags & flag::ROOT != 0 {
                return false;
            }
            if old.is_dir() == (entry.flags & flag::DIR != 0) {
                if old.mtime == entry.mtime && (old.is_dir() || old.size == entry.size) {
                    return false;
                }
                shared.index.write().update(id, entry.size, mtime_of(&meta));
                return true;
            }
            shared.index.write().remove(id);
        }
        if is_short_alias(path, &entry) {
            return false;
        }
        let id = {
            let mut ix = shared.index.write();
            let Some(parent) = ix.lookup(parent) else {
                return false;
            };
            ix.add_children(parent, std::slice::from_ref(&entry))
        };
        if entry.flags & (flag::DIR | flag::LINK) == flag::DIR {
            let progress = Progress::default();
            scan_tree(
                &shared.index,
                id,
                path.to_owned(),
                &progress,
                &Options::default(),
            );
        }
        true
    }
}

/// 有的程序用 8.3 短名（如 `PROGRA~1`）访问文件，通知里也会是短名，不能当成新文件。
fn is_short_alias(path: &Path, entry: &NewEntry) -> bool {
    cfg!(windows)
        && entry.name.contains('~')
        && fs::canonicalize(path).is_ok_and(|real| {
            real.file_name()
                .is_some_and(|n| n.to_string_lossy().to_lowercase() != entry.name.to_lowercase())
        })
}

/// 返回 (是否完成, 是否走了 MFT, 需要提示用户的问题)。
fn scan_root(
    shared: &Shared,
    target: &RwLock<Index>,
    id: Id,
    root: &str,
) -> (bool, bool, Option<String>) {
    if !Path::new(root).is_dir() {
        return (true, false, Some("找不到这个位置".into()));
    }
    let mut note = None;
    match platform::open_volume(root) {
        Some(Ok(dev)) => match ntfs::scan_volume(&dev, target, id, &shared.progress) {
            Ok(done) => return (done, true, None),
            Err(e) => note = Some(format!("无法使用极速模式（{e}），已改为普通扫描")),
        },
        Some(Err(e)) => note = Some(format!("无法使用极速模式（{e}），已改为普通扫描")),
        None => {}
    }
    let before = shared.progress.unreadable.load(Relaxed);
    let done = scan_tree(
        target,
        id,
        PathBuf::from(root),
        &shared.progress,
        &Options::default(),
    );
    let denied = shared.progress.unreadable.load(Relaxed) - before;
    if note.is_none() && denied > 0 {
        note = Some(format!("{denied} 个文件夹没有权限读取"));
    }
    (done, false, note)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait(what: &str, mut ok: impl FnMut() -> bool) {
        let start = Instant::now();
        while !ok() {
            assert!(start.elapsed() < Duration::from_secs(20), "超时：{what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn follows_changes_and_reloads_from_cache() {
        let tmp = tempfile::tempdir().unwrap();
        // macOS 与部分 Windows 环境的临时目录带有别名，先取真实路径。
        let base = tmp.path().join("root");
        fs::create_dir(&base).unwrap();
        fs::write(base.join("one.txt"), "12345").unwrap();
        let cache = tmp.path().join("cache").join("index.bin");
        let roots = vec![base.to_str().unwrap().to_owned()];
        let shared = Shared::new(Box::new(|| {}));
        let mut engine = Engine::start(shared.clone(), roots.clone(), Some(cache.clone()));
        let ready = |s: &Shared| s.status.lock().phase == Phase::Ready;
        wait("首次扫描", || ready(&shared));
        let has = |p: &Path| shared.index.read().lookup(p).is_some();
        let total = || shared.index.read().get(0).size;
        assert!(has(&base.join("one.txt")));

        // 新文件夹连同里面的内容
        fs::create_dir_all(base.join("new/deep")).unwrap();
        fs::write(base.join("new/deep/two.bin"), [0; 100]).unwrap();
        wait("新增", || {
            has(&base.join("new/deep/two.bin")) && total() == 105
        });
        fs::write(base.join("one.txt"), "1").unwrap();
        wait("改大小", || total() == 101);
        fs::rename(base.join("new"), base.join("renamed")).unwrap();
        wait("重命名", || {
            has(&base.join("renamed/deep/two.bin")) && !has(&base.join("new")) && total() == 101
        });
        fs::remove_dir_all(base.join("renamed")).unwrap();
        wait("删除", || total() == 1);
        engine.shutdown();

        // 关闭期间的变化由下次启动时的扫描补上。
        fs::write(base.join("later.txt"), "xx").unwrap();
        let shared = Shared::new(Box::new(|| {}));
        let mut engine = Engine::start(shared.clone(), roots, Some(cache));
        wait("再次扫描", || ready(&shared));
        let ix = shared.index.read();
        assert!(ix.lookup(&base.join("later.txt")).is_some());
        assert_eq!(ix.file_count(), 2);
        // 用到了缓存，所以新扫描结果是以替换的方式生效的。
        assert_eq!(shared.generation.load(Relaxed), 3);
        drop(ix);
        engine.shutdown();
    }

    #[test]
    fn missing_root_is_reported() {
        let shared = Shared::new(Box::new(|| {}));
        let mut engine = Engine::start(shared.clone(), vec!["/no/such/place".into()], None);
        wait("扫描", || shared.status.lock().phase == Phase::Ready);
        assert!(shared.status.lock().roots[0].error.is_some());
        engine.shutdown();
    }
}
