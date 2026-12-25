//! 首页的概况：聊天软件、下载和桌面上积攒了多少没有整理的文件。

use crate::chat::{self, Verdict};
use crate::index::{Index, flag};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Pile {
    pub files: usize,
    pub bytes: u64,
}

#[derive(Clone, Debug, Default)]
pub struct Overview {
    /// 聊天软件里能整理出来的文件，以及散落的文件夹数。
    pub chat: Pile,
    pub chat_dirs: usize,
    pub chat_apps: Vec<&'static str>,
    /// 直接堆放在“下载”“桌面”里的文件。
    pub loose: Vec<(&'static str, PathBuf, Pile)>,
}

fn visible(flags: u8) -> bool {
    flags & (flag::HIDDEN | flag::SYSTEM | flag::LINK) == 0
}

/// 文件夹里直接存放的文件，快捷方式不算。
fn loose(ix: &Index, dir: &Path) -> Pile {
    let mut p = Pile::default();
    let Some(id) = ix.lookup(dir) else { return p };
    for c in ix.children(id) {
        let e = ix.get(c);
        let name = ix.name(c).to_ascii_lowercase();
        if !e.is_dir() && visible(e.flags) && !name.ends_with(".lnk") && !name.ends_with(".url") {
            p.files += 1;
            p.bytes += e.size;
        }
    }
    p
}

pub fn survey(ix: &Index, bases: &[PathBuf], folders: &[(&'static str, PathBuf)]) -> Overview {
    let mut out = Overview::default();
    for account in chat::accounts(bases) {
        if !out.chat_apps.contains(&account.app) {
            out.chat_apps.push(account.app);
        }
        let mut stack: Vec<_> = account
            .dirs
            .iter()
            .filter_map(|d| Some((ix.lookup(d)?, d.clone())))
            .collect();
        while let Some((dir, path)) = stack.pop() {
            let before = out.chat.files;
            for c in ix.children(dir) {
                let (e, name) = (ix.get(c), ix.name(c));
                let child = path.join(name);
                if e.is_dir() {
                    if !chat::is_cache_dir(name) {
                        stack.push((c, child));
                    }
                } else if visible(e.flags) && chat::judge(&child, name) == Verdict::Keep {
                    out.chat.files += 1;
                    out.chat.bytes += e.size;
                }
            }
            out.chat_dirs += (out.chat.files > before) as usize;
        }
    }
    out.loose = folders
        .iter()
        .map(|(name, path)| (*name, path.clone(), loose(ix, path)))
        .collect();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::{Options, Progress, scan_tree};
    use parking_lot::RwLock;
    use std::fs;

    #[test]
    fn counts_what_can_be_organized() {
        let t = tempfile::tempdir().unwrap();
        let put = |p: &str| {
            let p = t.path().join(p);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, "12345").unwrap();
        };
        put("xwechat_files/wxid_a/msg/file/2024-05/报价.xlsx");
        put("xwechat_files/wxid_a/msg/file/2024-06/合同.pdf");
        put("xwechat_files/wxid_a/msg/video/2024-06/a_thumb.jpg");
        put("xwechat_files/wxid_a/msg/attach/9e/2024-06/Img/a.dat");
        put("下载/a.zip");
        put("下载/工具.lnk");
        put("下载/已整理/b.zip");
        let ix = RwLock::new(Index::new());
        let root = ix.write().add_root(t.path().to_str().unwrap());
        let (p, o) = (Progress::default(), Options::default());
        scan_tree(&ix, root, t.path().to_owned(), &p, &o);
        let bases = [t.path().join("xwechat_files")];
        let v = survey(&ix.read(), &bases, &[("下载", t.path().join("下载"))]);
        assert_eq!((v.chat.files, v.chat.bytes, v.chat_dirs), (2, 10, 2));
        assert_eq!(v.chat_apps, ["微信"]);
        assert_eq!(v.loose[0].2, Pile { files: 1, bytes: 5 });
    }
}
