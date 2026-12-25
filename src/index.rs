//! 内存中的文件索引。
//!
//! 每个条目固定 32 字节，文件名集中放在一块连续内存里，所以百万级文件也只占几十 MB，
//! 并且可以直接线性扫描。父子关系用链表（first_child / next）表示，新增和删除都不需要
//! 搬动其他条目，条目编号在一次索引的生命周期内保持不变。

use crate::category::Category;
use anyhow::{Result, bail, ensure};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

pub type Id = u32;
pub const NONE: Id = u32::MAX;

pub mod flag {
    pub const DIR: u8 = 1;
    pub const DELETED: u8 = 2;
    pub const HIDDEN: u8 = 4;
    pub const SYSTEM: u8 = 8;
    /// 不占用本地空间：重复的硬链接、仅在云端的占位文件。
    pub const NOSPACE: u8 = 16;
    /// 符号链接或目录联接，不进入其中扫描。
    pub const LINK: u8 = 32;
    pub const ROOT: u8 = 64;
}

#[derive(Clone, Copy, Debug)]
pub struct Entry {
    /// 文件为自身大小；文件夹为其下所有内容之和。
    pub size: u64,
    /// 修改时间，Unix 秒；0 表示未知。
    pub mtime: u32,
    pub parent: Id,
    pub first_child: Id,
    pub next: Id,
    name_off: u32,
    name_len: u16,
    pub flags: u8,
    cat: u8,
}

impl Entry {
    pub fn is_dir(&self) -> bool {
        self.flags & flag::DIR != 0
    }
    pub fn is_deleted(&self) -> bool {
        self.flags & flag::DELETED != 0
    }
    pub fn category(&self) -> Category {
        Category::from_u8(self.cat)
    }
    /// 计入上级文件夹的大小。
    pub fn counted_size(&self) -> u64 {
        if self.flags & flag::NOSPACE != 0 && !self.is_dir() {
            0
        } else {
            self.size
        }
    }
}

/// 待加入索引的条目。
#[derive(Clone, Debug)]
pub struct NewEntry {
    pub name: String,
    pub size: u64,
    pub mtime: u32,
    pub flags: u8,
}

#[derive(Default)]
pub struct Index {
    entries: Vec<Entry>,
    names: Vec<u8>,
    /// 与 `names` 逐字节对应的小写版本，用于不区分大小写的匹配。
    lower: Vec<u8>,
    roots: Vec<Id>,
    files: usize,
    dirs: usize,
}

/// 转小写并保证字节长度不变，这样大小写两份名字可以共用同一个偏移。
pub fn fold_into(s: &str, out: &mut Vec<u8>) {
    if s.is_ascii() {
        out.extend(s.bytes().map(|b| b.to_ascii_lowercase()));
        return;
    }
    let mut buf = [0u8; 4];
    for c in s.chars() {
        let mut lower = c.to_lowercase();
        let l = match (lower.next(), lower.next()) {
            (Some(l), None) if l.len_utf8() == c.len_utf8() => l,
            _ => c,
        };
        out.extend_from_slice(l.encode_utf8(&mut buf).as_bytes());
    }
}

pub fn fold(s: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(s.len());
    fold_into(s, &mut v);
    v
}

impl Index {
    pub fn new() -> Self {
        Self::default()
    }

    /// 条目总数，包含已删除的；有效编号为 `0..len()`。
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    pub fn file_count(&self) -> usize {
        self.files
    }
    pub fn dir_count(&self) -> usize {
        self.dirs
    }
    pub fn roots(&self) -> &[Id] {
        &self.roots
    }
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }
    pub fn get(&self, id: Id) -> &Entry {
        &self.entries[id as usize]
    }

    /// 条目仍然存在时返回它。界面持有的编号可能指向已删除的文件。
    pub fn alive(&self, id: Id) -> Option<&Entry> {
        self.entries.get(id as usize).filter(|e| !e.is_deleted())
    }

    pub fn name(&self, id: Id) -> &str {
        let e = self.get(id);
        let range = e.name_off as usize..e.name_off as usize + e.name_len as usize;
        std::str::from_utf8(&self.names[range]).unwrap_or("")
    }

    pub fn lower_name(&self, e: &Entry) -> &[u8] {
        &self.lower[e.name_off as usize..e.name_off as usize + e.name_len as usize]
    }

    fn push(&mut self, new: &NewEntry, parent: Id) -> Id {
        // 单个文件名最长 255 个 UTF-16 单元；根路径可能更长，但也远小于 64K。
        let mut end = new.name.len().min(u16::MAX as usize);
        while !new.name.is_char_boundary(end) {
            end -= 1;
        }
        let name = &new.name[..end];
        let id = self.entries.len() as Id;
        let name_off = self.names.len() as u32;
        self.names.extend_from_slice(name.as_bytes());
        fold_into(name, &mut self.lower);
        let is_dir = new.flags & flag::DIR != 0;
        let cat = if is_dir {
            Category::Other
        } else {
            Category::of_name(name)
        };
        self.entries.push(Entry {
            size: if is_dir { 0 } else { new.size },
            mtime: new.mtime,
            parent,
            first_child: NONE,
            next: NONE,
            name_off,
            name_len: end as u16,
            flags: new.flags,
            cat: cat as u8,
        });
        if is_dir {
            self.dirs += 1;
        } else {
            self.files += 1;
        }
        id
    }

    pub fn add_root(&mut self, path: &str) -> Id {
        let id = self.push(
            &NewEntry {
                name: path.to_owned(),
                size: 0,
                mtime: 0,
                flags: flag::DIR | flag::ROOT,
            },
            NONE,
        );
        self.roots.push(id);
        id
    }

    /// 把一批条目加到 `parent` 下，返回第一个的编号，其余依次递增。
    pub fn add_children(&mut self, parent: Id, children: &[NewEntry]) -> Id {
        let base = self.entries.len() as Id;
        let mut added = 0u64;
        for c in children {
            let id = self.push(c, parent);
            let head = self.entries[parent as usize].first_child;
            self.entries[id as usize].next = head;
            self.entries[parent as usize].first_child = id;
            added += self.entries[id as usize].counted_size();
        }
        self.propagate(parent, added as i64);
        base
    }

    fn propagate(&mut self, mut id: Id, delta: i64) {
        if delta == 0 {
            return;
        }
        while id != NONE {
            let e = &mut self.entries[id as usize];
            e.size = e.size.saturating_add_signed(delta);
            id = e.parent;
        }
    }

    pub fn update(&mut self, id: Id, size: u64, mtime: u32) {
        let e = &mut self.entries[id as usize];
        e.mtime = mtime;
        if e.is_dir() {
            return;
        }
        let before = e.counted_size();
        e.size = size;
        let delta = e.counted_size() as i64 - before as i64;
        let parent = e.parent;
        self.propagate(parent, delta);
    }

    /// 删除条目及其全部下级。编号不会被复用。
    pub fn remove(&mut self, id: Id) {
        let e = self.entries[id as usize];
        if e.is_deleted() || e.flags & flag::ROOT != 0 {
            return;
        }
        self.propagate(e.parent, -(e.counted_size() as i64));
        let parent = &mut self.entries[e.parent as usize];
        if parent.first_child == id {
            parent.first_child = e.next;
        } else {
            let mut cur = parent.first_child;
            while cur != NONE {
                let next = self.entries[cur as usize].next;
                if next == id {
                    self.entries[cur as usize].next = e.next;
                    break;
                }
                cur = next;
            }
        }
        let mut stack = vec![id];
        while let Some(id) = stack.pop() {
            stack.extend(self.children(id));
            let e = &mut self.entries[id as usize];
            e.flags |= flag::DELETED;
            if e.is_dir() {
                self.dirs -= 1;
            } else {
                self.files -= 1;
            }
        }
    }

    pub fn children(&self, id: Id) -> Children<'_> {
        Children {
            index: self,
            next: self.get(id).first_child,
        }
    }

    pub fn find_child(&self, parent: Id, name: &str) -> Option<Id> {
        if cfg!(windows) {
            let folded = fold(name);
            self.children(parent)
                .find(|&c| self.lower_name(self.get(c)) == folded)
        } else {
            self.children(parent).find(|&c| self.name(c) == name)
        }
    }

    /// 由完整路径找到条目。
    pub fn lookup(&self, path: &Path) -> Option<Id> {
        self.roots.iter().find_map(|&root| {
            let rest = path.strip_prefix(self.name(root)).ok()?;
            rest.iter().try_fold(root, |id, part| {
                self.find_child(id, &part.to_string_lossy())
            })
        })
    }

    fn ancestors(&self, id: Id) -> Vec<Id> {
        let mut chain = vec![id];
        let mut cur = self.get(id).parent;
        while cur != NONE {
            chain.push(cur);
            cur = self.get(cur).parent;
        }
        chain.reverse();
        chain
    }

    pub fn path(&self, id: Id) -> PathBuf {
        PathBuf::from(self.path_string(id))
    }

    pub fn path_string(&self, id: Id) -> String {
        let mut s = String::new();
        for part in self.ancestors(id) {
            if !s.is_empty() && !s.ends_with(std::path::MAIN_SEPARATOR) {
                s.push(std::path::MAIN_SEPARATOR);
            }
            s.push_str(self.name(part));
        }
        s
    }

    /// 所在文件夹的完整路径；根条目返回空串。
    pub fn dir_string(&self, id: Id) -> String {
        match self.get(id).parent {
            NONE => String::new(),
            p => self.path_string(p),
        }
    }

    /// 把小写的完整路径写进 `buf`，供路径匹配复用缓冲区。
    pub fn lower_path_into(&self, id: Id, buf: &mut Vec<u8>) {
        buf.clear();
        // 路径深度通常不到 20 层，用栈上数组避免分配；更深的再退回到堆上。
        let mut chain = [NONE; 64];
        let mut n = 0;
        let mut cur = id;
        while cur != NONE && n < chain.len() {
            chain[n] = cur;
            n += 1;
            cur = self.get(cur).parent;
        }
        if cur != NONE {
            fold_into(&self.path_string(id), buf);
            return;
        }
        for &part in chain[..n].iter().rev() {
            if !buf.is_empty() && buf.last() != Some(&(std::path::MAIN_SEPARATOR as u8)) {
                buf.push(std::path::MAIN_SEPARATOR as u8);
            }
            buf.extend_from_slice(self.lower_name(self.get(part)));
        }
    }

    // ---- 磁盘缓存 ----

    const MAGIC: &'static [u8; 8] = b"AFIXIDX1";

    pub fn save(&self, out: &mut impl Write) -> Result<()> {
        let mut w = Hashing {
            inner: out,
            hash: HASH_SEED,
        };
        w.write_all(Self::MAGIC)?;
        for n in [self.entries.len(), self.names.len(), self.roots.len()] {
            w.write_all(&(n as u64).to_le_bytes())?;
        }
        let mut buf = Vec::with_capacity(32 * 4096);
        for chunk in self.entries.chunks(4096) {
            buf.clear();
            for e in chunk {
                buf.extend_from_slice(&e.size.to_le_bytes());
                for v in [e.mtime, e.parent, e.first_child, e.next, e.name_off] {
                    buf.extend_from_slice(&v.to_le_bytes());
                }
                buf.extend_from_slice(&e.name_len.to_le_bytes());
                buf.extend_from_slice(&[e.flags, e.cat]);
            }
            w.write_all(&buf)?;
        }
        w.write_all(&self.names)?;
        for r in &self.roots {
            w.write_all(&r.to_le_bytes())?;
        }
        let hash = w.hash;
        out.write_all(&hash.to_le_bytes())?;
        Ok(())
    }

    /// 读取缓存。任何不一致都返回错误，由调用方重新扫描。
    pub fn load(input: &mut impl Read) -> Result<Index> {
        let mut data = Vec::new();
        input.read_to_end(&mut data)?;
        ensure!(data.len() >= 40, "索引缓存不完整");
        let (body, tail) = data.split_at(data.len() - 8);
        ensure!(
            update_hash(HASH_SEED, body).to_le_bytes() == tail,
            "索引缓存校验失败"
        );
        ensure!(&body[..8] == Self::MAGIC, "索引缓存版本不匹配");
        let count = |i: usize| u64::from_le_bytes(body[8 + i * 8..16 + i * 8].try_into().unwrap());
        let (n, names_len, roots_len) = (count(0), count(1), count(2));
        let expect = 32u128 + n as u128 * 32 + names_len as u128 + roots_len as u128 * 4;
        ensure!(expect == body.len() as u128, "索引缓存长度不匹配");

        let (raw, rest) = body[32..].split_at(n as usize * 32);
        let (names, raw_roots) = rest.split_at(names_len as usize);
        let text = std::str::from_utf8(names)?;
        let mut index = Index {
            names: names.to_vec(),
            ..Index::default()
        };
        fold_into(text, &mut index.lower);

        index.entries.reserve_exact(n as usize);
        let link_ok = |id: Id| id == NONE || (id as u64) < n;
        for r in raw.chunks_exact(32) {
            let u32_at = |o: usize| u32::from_le_bytes(r[o..o + 4].try_into().unwrap());
            let e = Entry {
                size: u64::from_le_bytes(r[..8].try_into().unwrap()),
                mtime: u32_at(8),
                parent: u32_at(12),
                first_child: u32_at(16),
                next: u32_at(20),
                name_off: u32_at(24),
                name_len: u16::from_le_bytes([r[28], r[29]]),
                flags: r[30],
                cat: r[31],
            };
            let end = e.name_off as usize + e.name_len as usize;
            if end > names.len()
                || !text.is_char_boundary(e.name_off as usize)
                || !text.is_char_boundary(end)
                || ![e.parent, e.first_child, e.next].into_iter().all(link_ok)
            {
                bail!("索引缓存内容无效");
            }
            if !e.is_deleted() {
                if e.is_dir() {
                    index.dirs += 1;
                } else {
                    index.files += 1;
                }
            }
            index.entries.push(e);
        }
        for r in raw_roots.chunks_exact(4) {
            let id = u32::from_le_bytes(r.try_into().unwrap());
            ensure!((id as u64) < n, "索引缓存内容无效");
            index.roots.push(id);
        }
        Ok(index)
    }
}

pub struct Children<'a> {
    index: &'a Index,
    next: Id,
}

impl Iterator for Children<'_> {
    type Item = Id;
    fn next(&mut self) -> Option<Id> {
        if self.next == NONE {
            return None;
        }
        let id = self.next;
        self.next = self.index.get(id).next;
        Some(id)
    }
}

const HASH_SEED: u64 = 0xcbf2_9ce4_8422_2325;

/// FNV-1a，只用来发现写了一半或损坏的缓存文件。
fn update_hash(mut h: u64, data: &[u8]) -> u64 {
    for &b in data {
        h = (h ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

struct Hashing<'a, W: Write> {
    inner: &'a mut W,
    hash: u64,
}

impl<W: Write> Write for Hashing<'_, W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hash = update_hash(self.hash, &buf[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str, size: u64) -> NewEntry {
        NewEntry {
            name: name.into(),
            size,
            mtime: 1,
            flags: 0,
        }
    }
    fn dir(name: &str) -> NewEntry {
        NewEntry {
            name: name.into(),
            size: 0,
            mtime: 1,
            flags: flag::DIR,
        }
    }

    fn sample() -> (Index, Id, Id) {
        let mut ix = Index::new();
        let root = ix.add_root(if cfg!(windows) { "C:\\" } else { "/" });
        let base = ix.add_children(root, &[dir("Docs"), file("a.txt", 10)]);
        ix.add_children(base, &[file("报告.PDF", 100), dir("Sub")]);
        (ix, root, base)
    }

    fn p(parts: &[&str]) -> PathBuf {
        let mut s = String::from(if cfg!(windows) { "C:\\" } else { "/" });
        s.push_str(&parts.join(std::path::MAIN_SEPARATOR_STR));
        PathBuf::from(s)
    }

    #[test]
    fn sizes_roll_up_and_down() {
        let (mut ix, root, docs) = sample();
        assert_eq!(ix.get(root).size, 110);
        let sub = ix.lookup(&p(&["Docs", "Sub"])).unwrap();
        ix.add_children(sub, &[file("x.bin", 1000)]);
        assert_eq!(ix.get(root).size, 1110);
        assert_eq!(ix.get(docs).size, 1100);
        let x = ix.lookup(&p(&["Docs", "Sub", "x.bin"])).unwrap();
        ix.update(x, 500, 2);
        assert_eq!(ix.get(root).size, 610);
        ix.remove(docs);
        assert_eq!(ix.get(root).size, 10);
        assert!(ix.alive(x).is_none());
        assert_eq!((ix.file_count(), ix.dir_count()), (1, 1));
        assert!(ix.lookup(&p(&["Docs"])).is_none());
        assert!(ix.lookup(&p(&["a.txt"])).is_some());
    }

    #[test]
    fn hardlinks_do_not_count_twice() {
        let (mut ix, root, _) = sample();
        let mut f = file("again.txt", 10);
        f.flags = flag::NOSPACE;
        let id = ix.add_children(root, &[f]);
        assert_eq!(ix.get(root).size, 110);
        ix.remove(id);
        assert_eq!(ix.get(root).size, 110);
    }

    #[test]
    fn paths() {
        let (ix, _, _) = sample();
        let id = ix.lookup(&p(&["Docs", "报告.PDF"])).unwrap();
        assert_eq!(ix.path(id), p(&["Docs", "报告.PDF"]));
        let mut buf = Vec::new();
        ix.lower_path_into(id, &mut buf);
        assert_eq!(buf, fold(p(&["Docs", "报告.PDF"]).to_str().unwrap()));
    }

    #[test]
    fn folding_keeps_byte_length() {
        for s in ["ABC", "İstanbul", "ẞß", "K", "中文ＡＢＣ", "Ⱥ"] {
            assert_eq!(fold(s).len(), s.len(), "{s}");
            assert!(std::str::from_utf8(&fold(s)).is_ok());
        }
    }

    #[test]
    fn save_and_load() {
        let (mut ix, root, docs) = sample();
        let sub = ix.lookup(&p(&["Docs", "Sub"])).unwrap();
        ix.remove(sub);
        let mut bytes = Vec::new();
        ix.save(&mut bytes).unwrap();
        let back = Index::load(&mut &bytes[..]).unwrap();
        assert_eq!(back.len(), ix.len());
        assert_eq!(
            (back.file_count(), back.dir_count()),
            (ix.file_count(), ix.dir_count())
        );
        assert_eq!(back.get(root).size, 110);
        assert_eq!(back.children(docs).count(), 1);
        assert_eq!(back.roots(), ix.roots());

        assert!(Index::load(&mut &bytes[..bytes.len() - 3]).is_err());
        let mut broken = bytes.clone();
        broken[50] ^= 1;
        assert!(Index::load(&mut &broken[..]).is_err());
    }
}
