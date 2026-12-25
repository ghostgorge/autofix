//! 直接读取 NTFS 主文件表（MFT）。
//!
//! 整个卷的文件名、大小和时间都集中在 MFT 里，顺序读一遍就能得到全部文件，比逐个目录
//! 遍历快一个数量级。代价是需要管理员权限才能打开卷设备。
//!
//! 解析代码只依赖 [`ReadAt`]，因此可以在任何系统上用磁盘镜像测试。

use crate::index::{Id, Index, NewEntry, flag};
use crate::scan::{Progress, attr_flags};
use anyhow::{Context, Result, bail, ensure};
use parking_lot::RwLock;
use std::sync::atomic::Ordering::Relaxed;

pub trait ReadAt {
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<()>;
}

#[cfg(windows)]
impl ReadAt for std::fs::File {
    fn read_exact_at(&self, mut buf: &mut [u8], mut offset: u64) -> std::io::Result<()> {
        use std::os::windows::fs::FileExt;
        while !buf.is_empty() {
            let n = self.seek_read(buf, offset)?;
            if n == 0 {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
            buf = &mut buf[n..];
            offset += n as u64;
        }
        Ok(())
    }
}

#[cfg(unix)]
impl ReadAt for std::fs::File {
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
        std::os::unix::fs::FileExt::read_exact_at(self, buf, offset)
    }
}

const ATTR_STANDARD_INFORMATION: u32 = 0x10;
const ATTR_ATTRIBUTE_LIST: u32 = 0x20;
const ATTR_FILE_NAME: u32 = 0x30;
const ATTR_DATA: u32 = 0x80;
const ATTR_REPARSE_POINT: u32 = 0xC0;
const ATTR_END: u32 = 0xFFFF_FFFF;

const ROOT_RECORD: u32 = 5;
/// 前 24 个记录留给 `$MFT`、`$LogFile` 等元文件，不对用户显示。
const FIRST_USER_RECORD: u32 = 24;
const REF_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

fn le16(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?))
}
fn le32(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?))
}
fn le64(b: &[u8], o: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(o..o + 8)?.try_into().ok()?))
}

struct Volume<'a> {
    dev: &'a dyn ReadAt,
    cluster: u64,
    record: usize,
    /// MFT 自身的数据区段：(起始簇, 簇数)，按逻辑顺序排列。
    runs: Vec<(Option<u64>, u64)>,
}

/// 一条属性。`body` 对常驻属性是其内容，对非常驻属性是整个属性头。
struct Attr<'a> {
    kind: u32,
    named: bool,
    resident: bool,
    raw: &'a [u8],
}

impl<'a> Attr<'a> {
    fn content(&self) -> Option<&'a [u8]> {
        if !self.resident {
            return None;
        }
        let len = le32(self.raw, 0x10)? as usize;
        let off = le16(self.raw, 0x14)? as usize;
        self.raw.get(off..off.checked_add(len)?)
    }
}

fn attributes(rec: &[u8]) -> impl Iterator<Item = Attr<'_>> {
    let mut off = le16(rec, 0x14).unwrap_or(0) as usize;
    let used = (le32(rec, 0x18).unwrap_or(0) as usize).min(rec.len());
    std::iter::from_fn(move || {
        let kind = le32(rec, off)?;
        if kind == ATTR_END || off < 0x18 {
            return None;
        }
        let len = le32(rec, off + 4)? as usize;
        if len < 0x18 || off + len > used {
            return None;
        }
        let raw = &rec[off..off + len];
        off += len;
        Some(Attr {
            kind,
            named: raw[9] != 0,
            resident: raw[8] == 0,
            raw,
        })
    })
}

/// 还原每个扇区末尾被替换掉的两个字节，同时检查记录是否写完整。
fn fixup(rec: &mut [u8]) -> bool {
    if rec.get(..4) != Some(b"FILE") {
        return false;
    }
    let (Some(off), Some(count)) = (le16(rec, 4), le16(rec, 6)) else {
        return false;
    };
    let (off, count) = (off as usize, count as usize);
    // 更新序列固定以 512 字节为单位，与磁盘实际扇区大小无关。
    if count == 0 || (count - 1) * 512 > rec.len() || off + count * 2 > rec.len() {
        return false;
    }
    let usn = [rec[off], rec[off + 1]];
    for i in 1..count {
        let end = i * 512;
        if rec[end - 2..end] != usn {
            return false;
        }
        rec[end - 2] = rec[off + i * 2];
        rec[end - 1] = rec[off + i * 2 + 1];
    }
    true
}

/// 解析非常驻属性的数据区段。`None` 表示稀疏段。
fn parse_runs(raw: &[u8]) -> Option<Vec<(Option<u64>, u64)>> {
    let mut p = le16(raw, 0x20)? as usize;
    let mut runs = Vec::new();
    let mut lcn = 0i64;
    loop {
        let head = *raw.get(p)?;
        if head == 0 {
            return Some(runs);
        }
        let (len_size, off_size) = ((head & 15) as usize, (head >> 4) as usize);
        if len_size == 0 || len_size > 8 || off_size > 8 {
            return None;
        }
        let field = |start: usize, size: usize| -> Option<u64> {
            let bytes = raw.get(start..start + size)?;
            Some(bytes.iter().rev().fold(0u64, |v, &b| v << 8 | b as u64))
        };
        let len = field(p + 1, len_size)?;
        if off_size == 0 {
            runs.push((None, len));
        } else {
            let v = field(p + 1 + len_size, off_size)?;
            let shift = 64 - off_size as u32 * 8;
            lcn = lcn.checked_add((v << shift) as i64 >> shift)?;
            runs.push((Some(u64::try_from(lcn).ok()?), len));
        }
        p += 1 + len_size + off_size;
    }
}

impl<'a> Volume<'a> {
    fn open(dev: &'a dyn ReadAt) -> Result<Self> {
        // 卷设备只能按扇区读取，4096 对 512 和 4K 扇区都成立。
        let mut boot = [0u8; 4096];
        dev.read_exact_at(&mut boot, 0)
            .context("读取引导扇区失败")?;
        ensure!(&boot[3..11] == b"NTFS    ", "不是 NTFS 卷");
        let sector = le16(&boot, 0x0B).unwrap() as u64;
        let per_cluster = match boot[0x0D] {
            n @ 0..=0x80 => n as u64,
            n => 1u64 << (256 - n as u32).min(16),
        };
        let cluster = sector * per_cluster;
        ensure!(
            sector.is_power_of_two() && cluster.is_power_of_two(),
            "NTFS 参数无效"
        );
        let record = match boot[0x40] as i8 {
            n if n > 0 => n as u64 * cluster,
            n => 1u64 << (n as i32).unsigned_abs().min(20),
        };
        ensure!((512..=65536).contains(&record), "NTFS 参数无效");
        let mft_offset = le64(&boot, 0x30)
            .and_then(|lcn| lcn.checked_mul(cluster))
            .context("NTFS 参数无效")?;

        let record = record as usize;
        let mut vol = Volume {
            dev,
            cluster,
            record,
            runs: Vec::new(),
        };
        // 读满 4096 的整数倍，保证在 4K 扇区磁盘上也对齐。
        let mut first = vec![0u8; record.next_multiple_of(4096)];
        dev.read_exact_at(&mut first, mft_offset)
            .context("读取 MFT 失败")?;
        let first = &mut first[..record];
        ensure!(fixup(first), "MFT 首记录损坏");

        // 碎片很多时，$MFT 的数据区段会延伸到其他记录，按起始 VCN 依次拼接。
        let mut more = Vec::new();
        for a in attributes(first) {
            match a.kind {
                ATTR_DATA if !a.named && !a.resident => {
                    vol.runs = parse_runs(a.raw).context("MFT 数据区段损坏")?;
                }
                ATTR_ATTRIBUTE_LIST => {
                    let list = match a.content() {
                        Some(c) => c.to_vec(),
                        None => vol.read_nonresident(a.raw)?,
                    };
                    let mut p = 0;
                    while let (Some(kind), Some(len)) = (le32(&list, p), le16(&list, p + 4)) {
                        if len < 0x1A {
                            break;
                        }
                        let vcn = le64(&list, p + 8).unwrap_or(0);
                        let rec = le64(&list, p + 0x10).unwrap_or(0) & REF_MASK;
                        if kind == ATTR_DATA && rec != 0 {
                            more.push((vcn, rec));
                        }
                        p += len as usize;
                    }
                }
                _ => {}
            }
        }
        ensure!(!vol.runs.is_empty(), "找不到 MFT 数据");
        more.sort_unstable();
        for (vcn, rec) in more {
            let have: u64 = vol.runs.iter().map(|r| r.1).sum();
            ensure!(vcn == have, "MFT 数据区段不连续");
            let mut buf = vec![0u8; vol.record];
            vol.read_logical(rec * vol.record as u64, &mut buf)?;
            ensure!(fixup(&mut buf), "MFT 扩展记录损坏");
            let runs = attributes(&buf)
                .find(|a| a.kind == ATTR_DATA && !a.named && !a.resident)
                .and_then(|a| parse_runs(a.raw))
                .context("MFT 扩展记录损坏")?;
            vol.runs.extend(runs);
        }
        Ok(vol)
    }

    fn read_nonresident(&self, raw: &[u8]) -> Result<Vec<u8>> {
        let size = le64(raw, 0x30).context("属性损坏")? as usize;
        ensure!(size <= 16 << 20, "属性列表过大");
        let mut out = Vec::new();
        for (lcn, len) in parse_runs(raw).context("属性损坏")? {
            let start = out.len();
            let bytes = len.checked_mul(self.cluster).filter(|b| *b <= 32 << 20);
            out.resize(start + bytes.context("属性损坏")? as usize, 0);
            if let Some(lcn) = lcn {
                self.dev
                    .read_exact_at(&mut out[start..], lcn * self.cluster)?;
            }
        }
        out.truncate(size);
        Ok(out)
    }

    /// 从 MFT 的逻辑偏移读取，偏移和长度可以跨越多个区段。
    fn read_logical(&self, mut pos: u64, mut buf: &mut [u8]) -> Result<()> {
        let mut start = 0u64;
        for &(lcn, len) in &self.runs {
            let size = len * self.cluster;
            if pos < start + size {
                let inside = pos - start;
                let n = ((size - inside) as usize).min(buf.len());
                let (now, rest) = buf.split_at_mut(n);
                match lcn {
                    // 对齐到 4096 读取，因为单条记录可能小于一个物理扇区。
                    Some(lcn) => {
                        let at = lcn * self.cluster + inside;
                        let lead = (at % 4096) as usize;
                        if lead == 0 && n % 4096 == 0 {
                            self.dev.read_exact_at(now, at)?;
                        } else {
                            let mut tmp = vec![0u8; (lead + n).next_multiple_of(4096)];
                            self.dev.read_exact_at(&mut tmp, at - lead as u64)?;
                            now.copy_from_slice(&tmp[lead..lead + n]);
                        }
                    }
                    None => now.fill(0),
                }
                buf = rest;
                pos += n as u64;
                if buf.is_empty() {
                    return Ok(());
                }
            }
            start += size;
        }
        bail!("超出 MFT 范围")
    }
}

#[derive(Clone, Copy, Default)]
struct Record {
    size: u64,
    mtime: u32,
    flags: u8,
    in_use: bool,
    /// 已经作为某个链接放进索引，其余硬链接不再计入空间。
    placed: bool,
}

struct Link {
    parent: u32,
    record: u32,
    name_off: u32,
    name_len: u16,
}

fn filetime_to_unix(ft: u64) -> u32 {
    (ft / 10_000_000)
        .saturating_sub(11_644_473_600)
        .min(u32::MAX as u64) as u32
}

#[derive(Default)]
struct Table {
    records: Vec<Record>,
    links: Vec<Link>,
    names: String,
}

impl Table {
    fn parse(&mut self, number: u32, rec: &[u8]) {
        let flags = le16(rec, 0x16).unwrap_or(0);
        if flags & 1 == 0 {
            return;
        }
        // 扩展记录里的属性归属于基础记录。
        let base = le64(rec, 0x20).unwrap_or(0) & REF_MASK;
        let owner = if base == 0 { number } else { base as u32 };
        let Some(slot) = self.records.get_mut(owner as usize) else {
            return;
        };
        if base == 0 {
            slot.in_use = true;
            if flags & 2 != 0 {
                slot.flags |= flag::DIR;
            }
        }
        for a in attributes(rec) {
            match a.kind {
                ATTR_STANDARD_INFORMATION => {
                    let Some(c) = a.content() else { continue };
                    slot.mtime = filetime_to_unix(le64(c, 8).unwrap_or(0));
                    slot.flags |= attr_flags(le32(c, 0x20).unwrap_or(0));
                }
                ATTR_FILE_NAME => {
                    let Some(c) = a.content() else { continue };
                    let (Some(parent), Some(&len), Some(&space)) =
                        (le64(c, 0), c.get(0x40), c.get(0x41))
                    else {
                        continue;
                    };
                    // 2 是 8.3 短文件名，对应的长文件名在另一条属性里。
                    if space == 2 {
                        continue;
                    }
                    let Some(raw) = c.get(0x42..0x42 + len as usize * 2) else {
                        continue;
                    };
                    let units = raw
                        .chunks_exact(2)
                        .map(|b| u16::from_le_bytes([b[0], b[1]]));
                    let name_off = self.names.len();
                    self.names.extend(
                        char::decode_utf16(units).map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER)),
                    );
                    self.links.push(Link {
                        parent: (parent & REF_MASK) as u32,
                        record: owner,
                        name_off: name_off as u32,
                        name_len: (self.names.len() - name_off) as u16,
                    });
                }
                ATTR_DATA if !a.named => {
                    if a.resident {
                        slot.size = le32(a.raw, 0x10).unwrap_or(0) as u64;
                    } else if le64(a.raw, 0x10) == Some(0) {
                        slot.size = le64(a.raw, 0x30).unwrap_or(0);
                    }
                }
                ATTR_REPARSE_POINT => {
                    // 最高位区分的是“名字代理”：符号链接和联接点。云盘占位等不算。
                    let tag = a.content().and_then(|c| le32(c, 0)).unwrap_or(0);
                    if tag & 0x2000_0000 != 0 {
                        slot.flags |= flag::LINK;
                    }
                }
                _ => {}
            }
        }
    }
}

/// 读取整个卷并挂到 `root` 下。返回 false 表示被取消。
pub fn scan_volume(
    dev: &dyn ReadAt,
    index: &RwLock<Index>,
    root: Id,
    progress: &Progress,
) -> Result<bool> {
    let vol = Volume::open(dev)?;
    let total = vol.runs.iter().map(|r| r.1 * vol.cluster).sum::<u64>();
    let count = total / vol.record as u64;
    ensure!(count < u32::MAX as u64, "MFT 过大");
    let mut table = Table {
        records: vec![Record::default(); count as usize],
        ..Table::default()
    };

    let mut buf = vec![0u8; (4 << 20) / vol.record * vol.record];
    let mut number = 0u32;
    while (number as u64) < count {
        if progress.cancel.load(Relaxed) {
            return Ok(false);
        }
        let left = (count - number as u64) as usize * vol.record;
        let n = left.min(buf.len());
        let chunk = &mut buf[..n];
        vol.read_logical(number as u64 * vol.record as u64, chunk)?;
        for rec in chunk.chunks_exact_mut(vol.record) {
            if fixup(rec) {
                table.parse(number, rec);
            }
            number += 1;
        }
        progress.items.store(table.links.len() as u64, Relaxed);
    }
    let Table {
        mut records,
        links,
        names,
    } = table;
    ensure!(
        records.get(ROOT_RECORD as usize).is_some_and(|r| r.in_use),
        "找不到根目录"
    );

    // 按父目录分桶，得到每个目录的子项列表。
    let mut starts = vec![0u32; records.len() + 1];
    let usable = |l: &Link| {
        (l.parent as usize) < records.len()
            && l.record >= FIRST_USER_RECORD
            && records[l.record as usize].in_use
    };
    let links: Vec<Link> = links.into_iter().filter(usable).collect();
    for l in &links {
        starts[l.parent as usize + 1] += 1;
    }
    for i in 1..starts.len() {
        starts[i] += starts[i - 1];
    }
    let mut cursor = starts.clone();
    let mut order = vec![0u32; links.len()];
    for (i, l) in links.iter().enumerate() {
        let c = &mut cursor[l.parent as usize];
        order[*c as usize] = i as u32;
        *c += 1;
    }

    let mut stack = vec![(ROOT_RECORD, root)];
    let mut batch = Vec::new();
    while let Some((dir, id)) = stack.pop() {
        if progress.cancel.load(Relaxed) {
            return Ok(false);
        }
        batch.clear();
        let kids = &order[starts[dir as usize] as usize..starts[dir as usize + 1] as usize];
        let mut subdirs = Vec::new();
        for &k in kids {
            let l = &links[k as usize];
            let r = &mut records[l.record as usize];
            let is_dir = r.flags & flag::DIR != 0;
            // 目录只有一个父目录；再次遇到说明 MFT 不一致，跳过以免成环。
            if is_dir && r.placed {
                continue;
            }
            let mut flags = r.flags;
            if r.placed {
                flags |= flag::NOSPACE;
            }
            r.placed = true;
            if is_dir && flags & flag::LINK == 0 {
                subdirs.push((l.record, batch.len() as Id));
            }
            let off = l.name_off as usize;
            batch.push(NewEntry {
                name: names[off..off + l.name_len as usize].to_owned(),
                size: r.size,
                mtime: r.mtime,
                flags,
            });
        }
        let base = index.write().add_children(id, &batch);
        stack.extend(subdirs.into_iter().map(|(rec, i)| (rec, base + i)));
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_runs() {
        // 两段：长度 0x18 起始 0x5634；长度 0x10 相对偏移 -0x34。
        let mut raw = vec![0u8; 0x40];
        raw[0x20] = 0x40;
        raw.extend([0x21, 0x18, 0x34, 0x56, 0x11, 0x10, 0xCC, 0x01, 0x05, 0x00]);
        assert_eq!(
            parse_runs(&raw).unwrap(),
            vec![(Some(0x5634), 0x18), (Some(0x5600), 0x10), (None, 5)]
        );
        // 缺少结束标记时不能越界。
        raw.pop();
        assert!(parse_runs(&raw).is_none());
    }

    #[test]
    fn rejects_garbage() {
        struct Zeros;
        impl ReadAt for Zeros {
            fn read_exact_at(&self, buf: &mut [u8], _: u64) -> std::io::Result<()> {
                buf.fill(0);
                Ok(())
            }
        }
        assert!(Volume::open(&Zeros).is_err());
        assert!(!fixup(&mut [0u8; 1024]));
        assert_eq!(attributes(&[0u8; 1024]).count(), 0);
    }

    #[test]
    fn converts_time() {
        assert_eq!(filetime_to_unix(116_444_736_000_000_000), 0);
        assert_eq!(filetime_to_unix(133_801_632_000_000_000), 1_735_689_600);
        assert_eq!(filetime_to_unix(0), 0);
    }
}
