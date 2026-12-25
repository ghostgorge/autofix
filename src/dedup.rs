//! 找出内容相同的文件。先比大小，再比首尾片段，最后比全文，绝大多数文件不必完整读取。

use crate::scan::Progress;
use rayon::prelude::*;
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;

const PROBE: u64 = 64 * 1024;

fn probe(path: &Path, size: u64) -> io::Result<[u8; 32]> {
    let mut f = File::open(path)?;
    let mut h = blake3::Hasher::new();
    let mut buf = Vec::new();
    Read::by_ref(&mut f).take(PROBE).read_to_end(&mut buf)?;
    if size > PROBE * 2 {
        f.seek(SeekFrom::Start(size - PROBE))?;
    }
    f.take(PROBE).read_to_end(&mut buf)?;
    h.update(&buf);
    Ok(*h.finalize().as_bytes())
}

fn full(path: &Path, progress: &Progress) -> io::Result<[u8; 32]> {
    let mut f = File::open(path)?;
    let mut h = blake3::Hasher::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        if progress.cancel.load(Relaxed) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        match f.read(&mut buf)? {
            0 => return Ok(*h.finalize().as_bytes()),
            n => h.update(&buf[..n]),
        };
    }
}

/// 把 `groups` 里的每一组按 `key` 继续拆分，只留下仍有多个成员的组。读不了的文件视为不重复。
fn split(
    groups: Vec<Vec<usize>>,
    key: impl Fn(usize) -> io::Result<[u8; 32]> + Sync,
) -> Vec<Vec<usize>> {
    groups
        .into_par_iter()
        .flat_map_iter(|g| {
            let mut by_key: HashMap<[u8; 32], Vec<usize>> = HashMap::new();
            for (i, k) in g.par_iter().map(|&i| (i, key(i))).collect::<Vec<_>>() {
                if let Ok(k) = k {
                    by_key.entry(k).or_default().push(i);
                }
            }
            by_key.into_values().filter(|v| v.len() > 1)
        })
        .collect()
}

/// 返回内容相同的文件编号组。空文件不算重复。
pub fn groups(files: &[(PathBuf, u64)], progress: &Progress) -> Vec<Vec<usize>> {
    let mut by_size: HashMap<u64, Vec<usize>> = HashMap::new();
    for (i, (_, size)) in files.iter().enumerate() {
        if *size > 0 {
            by_size.entry(*size).or_default().push(i);
        }
    }
    let same_size = by_size.into_values().filter(|v| v.len() > 1).collect();
    let similar = split(same_size, |i| probe(&files[i].0, files[i].1));
    let (small, large): (Vec<_>, Vec<_>) = similar
        .into_iter()
        .partition(|g| files[g[0]].1 <= PROBE * 2);
    let mut out = small;
    out.extend(split(large, |i| full(&files[i].0, progress)));
    for g in &mut out {
        g.sort_unstable();
    }
    out.sort_unstable();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_whole_content() {
        let t = tempfile::tempdir().unwrap();
        let mut files = Vec::new();
        let mut add = |name: &str, data: &[u8]| {
            let p = t.path().join(name);
            std::fs::write(&p, data).unwrap();
            files.push((p, data.len() as u64));
        };
        let mut big = vec![7u8; 400_000];
        add("a", &big);
        add("b", b"hello");
        add("c", &big);
        big[200_000] = 1; // 首尾相同，只有中间不同
        add("d", &big);
        add("e", b"hello");
        add("f", b"world");
        add("g", b"");
        add("h", b"");
        let edge: Vec<u8> = (0..PROBE * 2).map(|i| i as u8).collect();
        add("i", &edge);
        let mut other = edge.clone();
        other[PROBE as usize + 5] ^= 1;
        add("j", &other);
        assert_eq!(
            groups(&files, &Progress::default()),
            vec![vec![0, 2], vec![1, 4]]
        );
    }
}
