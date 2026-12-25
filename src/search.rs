//! 并行搜索与排序，以及响应输入的后台搜索线程。

use crate::category::Category;
use crate::engine::Shared;
use crate::index::{Id, Index, NONE, flag};
use crate::query::Query;
use parking_lot::{Condvar, Mutex};
use rayon::prelude::*;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
pub enum SortBy {
    Name,
    Path,
    Size,
    Modified,
}

#[derive(Clone, PartialEq, Debug)]
pub struct Request {
    pub text: String,
    pub filter: Filter,
    pub sort: SortBy,
    pub descending: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Filter {
    All,
    Folders,
    Kind(Category),
}

const CHUNK: usize = 16 * 1024;

/// 返回匹配的条目；`cancelled` 变为 true 时尽快放弃并返回 `None`。
pub fn find(
    ix: &Index,
    query: &Query,
    filter: Filter,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Option<Vec<Id>> {
    let parts: Vec<Vec<Id>> = ix
        .entries()
        .par_chunks(CHUNK)
        .enumerate()
        .map(|(n, chunk)| {
            let mut out = Vec::new();
            if cancelled() {
                return out;
            }
            let mut scratch = Vec::new();
            for (i, e) in chunk.iter().enumerate() {
                if e.flags & (flag::DELETED | flag::ROOT) != 0 {
                    continue;
                }
                let pass = match filter {
                    Filter::All => true,
                    Filter::Folders => e.is_dir(),
                    Filter::Kind(c) => !e.is_dir() && e.category() == c,
                };
                let id = (n * CHUNK + i) as Id;
                if pass && query.matches(ix, id, e, &mut scratch) {
                    out.push(id);
                }
            }
            out
        })
        .collect();
    if cancelled() {
        None
    } else {
        Some(parts.concat())
    }
}

pub fn sort(ix: &Index, ids: &mut [Id], by: SortBy, descending: bool) {
    let name = |a: Id, b: Id| {
        ix.lower_name(ix.get(a))
            .cmp(ix.lower_name(ix.get(b)))
            .then_with(|| a.cmp(&b))
    };
    let dir = |o: Ordering| if descending { o.reverse() } else { o };
    match by {
        SortBy::Name => ids.par_sort_unstable_by(|&a, &b| dir(name(a, b))),
        SortBy::Size => ids.par_sort_unstable_by(|&a, &b| {
            dir(ix.get(a).size.cmp(&ix.get(b).size)).then_with(|| name(a, b))
        }),
        SortBy::Modified => ids.par_sort_unstable_by(|&a, &b| {
            dir(ix.get(a).mtime.cmp(&ix.get(b).mtime)).then_with(|| name(a, b))
        }),
        SortBy::Path => {
            // 只为出现过的文件夹拼一次路径并排出名次，之后比较名次即可。
            let mut parents: Vec<Id> = ids.iter().map(|&i| ix.get(i).parent).collect();
            parents.par_sort_unstable();
            parents.dedup();
            let mut keyed: Vec<(Vec<u8>, Id)> = parents
                .into_par_iter()
                .map(|p| {
                    let mut buf = Vec::new();
                    if p != NONE {
                        ix.lower_path_into(p, &mut buf);
                    }
                    (buf, p)
                })
                .collect();
            keyed.par_sort_unstable();
            let rank: HashMap<Id, u32> = keyed
                .iter()
                .enumerate()
                .map(|(i, (_, p))| (*p, i as u32))
                .collect();
            ids.par_sort_unstable_by(|&a, &b| {
                dir(rank[&ix.get(a).parent]
                    .cmp(&rank[&ix.get(b).parent])
                    .then_with(|| name(a, b)))
            });
        }
    }
}

#[derive(Default, Clone)]
pub struct Results {
    pub ids: Arc<Vec<Id>>,
    /// 编号所属的索引代次；与当前代次不同则编号已失效。
    pub generation: u64,
    pub total_size: u64,
    pub elapsed: Duration,
    pub error: Option<String>,
    /// 每次有新结果时递增，界面据此判断是否需要刷新。
    pub serial: u64,
}

struct Inner {
    shared: Arc<Shared>,
    pending: Mutex<Option<Request>>,
    ready: Condvar,
    ticket: AtomicU64,
    results: Mutex<Results>,
}

/// 后台搜索。连续输入时，只有最后一次请求会跑完。
pub struct Searcher {
    inner: Arc<Inner>,
}

impl Searcher {
    pub fn new(shared: Arc<Shared>) -> Self {
        let inner = Arc::new(Inner {
            shared,
            pending: Mutex::new(None),
            ready: Condvar::new(),
            ticket: AtomicU64::new(0),
            results: Mutex::new(Results::default()),
        });
        let worker = inner.clone();
        std::thread::Builder::new()
            .name("search".into())
            .spawn(move || worker.run())
            .expect("无法创建搜索线程");
        Searcher { inner }
    }

    pub fn submit(&self, req: Request) {
        *self.inner.pending.lock() = Some(req);
        self.inner.ticket.fetch_add(1, Relaxed);
        self.inner.ready.notify_one();
    }

    pub fn results(&self) -> Results {
        self.inner.results.lock().clone()
    }
}

impl Inner {
    fn run(&self) {
        loop {
            let (req, ticket) = {
                let mut p = self.pending.lock();
                while p.is_none() {
                    self.ready.wait(&mut p);
                }
                (p.take().unwrap(), self.ticket.load(Relaxed))
            };
            let started = Instant::now();
            let query = match Query::parse(&req.text) {
                Ok(q) => q,
                Err(e) => {
                    // 条件还没输完时保留上一次的结果，只提示写法。
                    self.results.lock().error = Some(e);
                    (self.shared.wake)();
                    continue;
                }
            };
            let cancelled = || self.ticket.load(Relaxed) != ticket;
            let ix = self.shared.index.read();
            let generation = self.shared.generation.load(Relaxed);
            let Some(mut ids) = find(&ix, &query, req.filter, &cancelled) else {
                continue;
            };
            sort(&ix, &mut ids, req.sort, req.descending);
            // 文件夹大小已包含其中的文件，只累加文件以免重复。
            let total_size = ids
                .par_iter()
                .map(|&i| ix.get(i))
                .filter(|e| !e.is_dir())
                .map(|e| e.counted_size())
                .sum();
            drop(ix);
            let mut r = self.results.lock();
            *r = Results {
                ids: Arc::new(ids),
                generation,
                total_size,
                elapsed: started.elapsed(),
                error: None,
                serial: r.serial + 1,
            };
            drop(r);
            (self.shared.wake)();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::NewEntry;

    fn sample() -> Index {
        let mut ix = Index::new();
        let root = ix.add_root(if cfg!(windows) { "C:\\" } else { "/" });
        let e = |name: &str, size, mtime, flags| NewEntry {
            name: name.into(),
            size,
            mtime,
            flags,
        };
        let base = ix.add_children(root, &[e("b", 0, 9, flag::DIR), e("a", 0, 8, flag::DIR)]);
        ix.add_children(base, &[e("x.jpg", 5, 3, 0), e("Y.txt", 7, 1, 0)]);
        ix.add_children(base + 1, &[e("z.jpg", 6, 2, 0)]);
        ix
    }

    fn run(q: &str, f: Filter, by: SortBy, desc: bool) -> Vec<String> {
        let ix = sample();
        let mut ids = find(&ix, &Query::parse(q).unwrap(), f, &|| false).unwrap();
        sort(&ix, &mut ids, by, desc);
        ids.iter().map(|&i| ix.name(i).to_owned()).collect()
    }

    #[test]
    fn sorts() {
        assert_eq!(
            run("file:", Filter::All, SortBy::Name, false),
            ["x.jpg", "Y.txt", "z.jpg"]
        );
        assert_eq!(
            run("file:", Filter::All, SortBy::Size, true),
            ["Y.txt", "z.jpg", "x.jpg"]
        );
        assert_eq!(
            run("file:", Filter::All, SortBy::Modified, false),
            ["Y.txt", "z.jpg", "x.jpg"]
        );
        assert_eq!(
            run("file:", Filter::All, SortBy::Path, false),
            ["z.jpg", "x.jpg", "Y.txt"]
        );
    }

    #[test]
    fn filters_and_cancels() {
        assert_eq!(run("", Filter::Folders, SortBy::Name, false), ["a", "b"]);
        assert_eq!(
            run("", Filter::Kind(Category::Image), SortBy::Name, false).len(),
            2
        );
        assert!(find(&sample(), &Query::parse("").unwrap(), Filter::All, &|| true).is_none());
    }
}
