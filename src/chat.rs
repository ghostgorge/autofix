//! 聊天软件的文件存放位置。
//!
//! 微信、企业微信、QQ 把收到的文件放在以账号和哈希值命名的多层文件夹里，旁边就是聊天
//! 数据库和缓存。这里只挑出真正存放用户文件的子文件夹，其余一概不碰。

use crate::index::{Id, Index, flag};
use crate::naming::FileDate;
use std::fs;
use std::path::{Path, PathBuf};

struct App {
    /// 数据根目录的名字，小写。
    base: &'static str,
    label: &'static str,
    /// 账号文件夹下存放用户文件的位置。
    content: &'static [&'static str],
}

const APPS: &[App] = &[
    App {
        base: "xwechat_files",
        label: "微信",
        content: &["msg/file", "msg/video", "msg/attach"],
    },
    App {
        base: "wechat files",
        label: "微信（旧版）",
        content: &[
            "FileStorage/File",
            "FileStorage/Video",
            "FileStorage/MsgAttach",
        ],
    },
    App {
        base: "wxwork",
        label: "企业微信",
        content: &["Cache/File", "Cache/Video", "Cache/Image"],
    },
    App {
        base: "tencent files",
        label: "QQ",
        content: &["FileRecv", "nt_qq/nt_data/File", "nt_qq/nt_data/Video"],
    },
];

/// 各聊天软件的程序名，清理前需要先退出。
pub const PROGRAMS: &[&str] = &["weixin.exe", "wechat.exe", "wxwork.exe", "qq.exe"];

/// 账号文件夹下由软件自己生成、删掉会重新生成的缓存。
const CACHES: &[(&str, &[&str])] = &[
    ("xwechat_files", &["cache", "temp"]),
    ("wechat files", &["FileStorage/Cache", "FileStorage/Temp"]),
];

pub fn caches(bases: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for base in bases {
        let name = base
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase();
        let Some((_, subs)) = CACHES.iter().find(|(b, _)| *b == name) else {
            continue;
        };
        for account in fs::read_dir(base).into_iter().flatten().flatten() {
            let dirs = subs
                .iter()
                .map(|s| account.path().join(s))
                .filter(|p| p.is_dir());
            out.extend(dirs);
        }
    }
    out
}

/// 索引和默认位置里能找到的全部数据目录。
pub fn all_bases(ix: &Index) -> Vec<PathBuf> {
    let mut bases = locate(ix);
    for d in default_locations() {
        if !bases.iter().any(|b| crate::platform::same_path(b, &d)) {
            bases.push(d);
        }
    }
    bases
}

/// 聊天软件按月份存放文件，文件夹名就是收到的月份。换过电脑或迁移过记录后，文件自身的
/// 修改时间会变，与文件夹不一致时以文件夹为准。
pub fn received(path: &Path, mtime: u32) -> Option<FileDate> {
    let own = FileDate::from_mtime(mtime);
    let folder = path
        .ancestors()
        .skip(1)
        .take(6)
        .filter_map(|p| p.file_name()?.to_str())
        .find_map(FileDate::from_month_folder);
    match (own, folder) {
        (Some(a), Some(b)) if (a.year, a.month) == (b.year, b.month) => Some(a),
        (_, Some(b)) => Some(b),
        (own, None) => own,
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Account {
    pub app: &'static str,
    /// 账号文件夹名，例如 `wxid_abc123`。
    pub id: String,
    pub dirs: Vec<PathBuf>,
}

/// 路径里属于聊天软件数据的那一级，例如 `…\WeChat Files`。
pub fn data_root(path: &Path) -> Option<&Path> {
    path.ancestors().find(|p| {
        p.file_name().is_some_and(|n| {
            let n = n.to_string_lossy().to_lowercase();
            APPS.iter().any(|a| a.base == n)
        })
    })
}

/// 从全盘索引里找出所有数据目录，不论用户把它们改放到了哪个磁盘。
pub fn locate(ix: &Index) -> Vec<PathBuf> {
    (0..ix.len() as Id)
        .filter(|&id| {
            let e = ix.get(id);
            e.is_dir()
                && !e.is_deleted()
                && e.flags & flag::LINK == 0
                && APPS.iter().any(|a| a.base.as_bytes() == ix.lower_name(e))
        })
        .map(|id| ix.path(id))
        .collect()
}

/// 默认位置，索引还没建好时使用。
pub fn default_locations() -> Vec<PathBuf> {
    let Some(docs) = dirs::document_dir() else {
        return Vec::new();
    };
    ["xwechat_files", "WeChat Files", "WXWork", "Tencent Files"]
        .iter()
        .map(|n| docs.join(n))
        .filter(|p| p.is_dir())
        .collect()
}

/// 列出这些数据目录里有文件的账号。
pub fn accounts(bases: &[PathBuf]) -> Vec<Account> {
    let mut out: Vec<Account> = Vec::new();
    for base in bases {
        let Some(name) = base.file_name() else {
            continue;
        };
        let name = name.to_string_lossy().to_lowercase();
        let Some(app) = APPS.iter().find(|a| a.base == name) else {
            continue;
        };
        for entry in fs::read_dir(base).into_iter().flatten().flatten() {
            let dirs: Vec<PathBuf> = app
                .content
                .iter()
                .map(|c| c.split('/').fold(entry.path(), |p, part| p.join(part)))
                .filter(|p| p.is_dir())
                .collect();
            if !dirs.is_empty() {
                let id = entry.file_name().to_string_lossy().into_owned();
                let account = Account {
                    app: app.label,
                    id,
                    dirs,
                };
                if !out.contains(&account) {
                    out.push(account);
                }
            }
        }
    }
    out.sort_by(|a, b| (a.app, &a.id).cmp(&(b.app, &b.id)));
    out
}

/// 缩略图和临时文件所在的子文件夹。
pub fn is_cache_dir(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "thumb" | "temp" | "tmp" | "cache" | "thumbtemp"
    )
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Verdict {
    Keep,
    /// 微信自己加密保存的聊天图片，只有微信能打开。
    Encrypted,
    Ignore,
}

/// 判断聊天目录里的一个文件是不是用户想要的。
pub fn judge(path: &Path, name: &str) -> Verdict {
    let lower = name.to_lowercase();
    let (stem, ext) = lower.rsplit_once('.').unwrap_or((&lower, ""));
    match ext {
        "dat" => return Verdict::Encrypted,
        "db" | "db-wal" | "db-shm" | "xml" | "ini" | "log" | "tmp" | "" => return Verdict::Ignore,
        _ => {}
    }
    // 视频文件夹里的图片都是封面。
    let image = matches!(ext, "jpg" | "jpeg" | "png" | "webp");
    let in_video_dir = path.ancestors().skip(1).take(4).any(|p| {
        p.file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case("video"))
    });
    if image && (in_video_dir || stem.ends_with("_thumb") || stem.ends_with("_t")) {
        return Verdict::Ignore;
    }
    Verdict::Keep
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::{Options, Progress, scan_tree};
    use parking_lot::RwLock;

    #[test]
    fn finds_accounts_wherever_they_are() {
        let t = tempfile::tempdir().unwrap();
        for d in [
            "D/moved/xwechat_files/wxid_a_1f/msg/file/2025-01",
            "D/moved/xwechat_files/wxid_a_1f/db_storage",
            "D/moved/xwechat_files/all_users/config",
            "Docs/WeChat Files/wxid_b/FileStorage/File/2023-02",
            "Docs/WeChat Files/wxid_b/FileStorage/MsgAttach/9e107d9d/File/2023-02",
            "Docs/WeChat Files/All Users/config",
            "Docs/Tencent Files/12345/FileRecv",
        ] {
            fs::create_dir_all(t.path().join(d)).unwrap();
        }
        let index = RwLock::new(Index::new());
        let root = index.write().add_root(t.path().to_str().unwrap());
        scan_tree(
            &index,
            root,
            t.path().into(),
            &Progress::default(),
            &Options::default(),
        );
        let bases = locate(&index.read());
        assert_eq!(bases.len(), 3);
        let found = accounts(&bases);
        let ids: Vec<_> = found
            .iter()
            .map(|a| (a.app, a.id.as_str(), a.dirs.len()))
            .collect();
        assert_eq!(
            ids,
            [
                ("QQ", "12345", 1),
                ("微信", "wxid_a_1f", 1),
                ("微信（旧版）", "wxid_b", 2)
            ]
        );
    }

    #[test]
    fn recognises_data_directories() {
        let p = Path::new("/d/WeChat Files/wxid/FileStorage");
        assert_eq!(data_root(p), Some(Path::new("/d/WeChat Files")));
        assert_eq!(data_root(Path::new("/d/Documents")), None);
    }

    #[test]
    fn picks_user_files_only() {
        let j = |p: &str| judge(Path::new(p), p.rsplit('/').next().unwrap());
        assert_eq!(j("/msg/file/2025-01/合同.pdf"), Verdict::Keep);
        assert_eq!(j("/msg/video/2025-01/ab12.mp4"), Verdict::Keep);
        assert_eq!(j("/msg/video/2025-01/ab12.jpg"), Verdict::Ignore);
        assert_eq!(j("/msg/attach/ff/2025-01/Img/ab.dat"), Verdict::Encrypted);
        assert_eq!(j("/msg/file/2025-01/a.jpg"), Verdict::Keep);
        assert_eq!(j("/msg/x_thumb.jpg"), Verdict::Ignore);
        assert_eq!(j("/msg/x.db"), Verdict::Ignore);
    }
}
