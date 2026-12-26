//! 清理：找出可以删除的文件，说明是什么、删了会怎样，确认之后再动手。
//!
//! 安全原则：
//! - 缓存和临时文件只清理明确知道用途的位置，并且放了一段时间没有变化的才算。
//! - 用户自己的文件（重复文件、大文件、安装包、聊天图片）一律进回收站，默认不勾选。
//! - 不进入、不删除任何链接；动手前逐个核对，扫描之后变化过的文件跳过。
//! - 正在使用的跳过，对应软件开着时整项不清理。

use crate::category::extension;
use crate::chat;
use crate::dedup;
use crate::index::{Entry, Id, Index, flag};
use crate::naming::{self, FileDate};
use crate::platform::{self, DirGuard, is_reparse, is_within, real_path};
use crate::scan::Progress;
use crate::software::{self, Environment};
use anyhow::Result;
use chrono::{DateTime, Local, TimeZone};
use parking_lot::RwLock;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, Metadata};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, SystemTime};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Hash)]
pub enum Group {
    System,
    App,
    Chat,
    Personal,
    Tools,
}

impl Group {
    pub fn label(self) -> &'static str {
        match self {
            Group::System => "系统垃圾",
            Group::App => "软件缓存",
            Group::Chat => "聊天软件",
            Group::Personal => "个人文件",
            Group::Tools => "开发工具",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Way {
    /// 直接删除。只用于会自动重新生成的缓存和临时文件。
    Delete,
    Trash,
    /// 空文件夹，里面有东西时系统会拒绝删除。
    RemoveDir,
    EmptyRecycleBin,
    /// 应当由 Windows 自己清理，这里只给出入口。
    Official(&'static str),
}

/// 可以清理的位置。路径用 `/` 分隔，第一段是环境变量名，`*` 匹配一层文件夹名。
enum Place {
    /// 文件夹里的全部内容，文件夹本身保留。
    Inside(&'static str),
    /// 只取文件夹里直接存放的、名字匹配的文件。
    Files(&'static str, &'static str),
}
use Place::{Files, Inside};

struct Def {
    id: &'static str,
    group: Group,
    name: &'static str,
    note: &'static str,
    /// 放心清理，默认勾选。
    safe: bool,
    admin: bool,
    /// 至少这么多天没有变化。
    days: u32,
    /// 这些程序运行时不清理。
    apps: &'static [&'static str],
    at: &'static [Place],
}

const DEFS: &[Def] = &[
    Def {
        id: "temp",
        group: Group::System,
        name: "临时文件",
        note: "软件用完没有删掉的临时文件，只清理一天以上没有变化的。",
        safe: true,
        admin: false,
        days: 1,
        apps: &[],
        at: &[Inside("TEMP"), Inside("LOCALAPPDATA/Temp")],
    },
    Def {
        id: "windows-temp",
        group: Group::System,
        name: "Windows 临时文件",
        note: "系统和安装程序留下的临时文件，只清理一天以上没有变化的。",
        safe: true,
        admin: true,
        days: 1,
        apps: &[],
        at: &[Inside("SystemRoot/Temp")],
    },
    Def {
        id: "windows-update",
        group: Group::System,
        name: "Windows 更新下载",
        note: "已经装完的更新安装包，需要时 Windows 会重新下载。只清理 10 天以前的。",
        safe: true,
        admin: true,
        days: 10,
        apps: &[],
        at: &[Inside("SystemRoot/SoftwareDistribution/Download")],
    },
    Def {
        id: "reports",
        group: Group::System,
        name: "错误报告",
        note: "软件出错时留下的报告，只对开发者有用。",
        safe: true,
        admin: false,
        days: 1,
        apps: &[],
        at: &[
            Inside("LOCALAPPDATA/Microsoft/Windows/WER/ReportArchive"),
            Inside("LOCALAPPDATA/Microsoft/Windows/WER/ReportQueue"),
            Inside("LOCALAPPDATA/CrashDumps"),
        ],
    },
    Def {
        id: "dumps",
        group: Group::System,
        name: "系统错误报告和崩溃转储",
        note: "蓝屏和系统出错时的记录。如果正在请人排查蓝屏，先不要清理。",
        safe: false,
        admin: true,
        days: 1,
        apps: &[],
        at: &[
            Inside("ProgramData/Microsoft/Windows/WER/ReportArchive"),
            Inside("ProgramData/Microsoft/Windows/WER/ReportQueue"),
            Inside("SystemRoot/Minidump"),
            Inside("SystemRoot/LiveKernelReports"),
            Files("SystemRoot", "MEMORY.DMP"),
        ],
    },
    Def {
        id: "logs",
        group: Group::System,
        name: "Windows 安装日志",
        note: "安装更新和修复系统时的日志，只清理 10 天以前的。",
        safe: true,
        admin: true,
        days: 10,
        apps: &[],
        at: &[
            Files("SystemRoot/Logs/CBS", "*.log"),
            Files("SystemRoot/Logs/CBS", "*.cab"),
            Files("SystemRoot/Logs/DISM", "*.log"),
        ],
    },
    Def {
        id: "thumbnails",
        group: Group::System,
        name: "缩略图缓存",
        note: "文件夹里图片的小预览。清理后第一次打开图片文件夹会慢一些。",
        safe: false,
        admin: false,
        days: 0,
        apps: &[],
        at: &[
            Files("LOCALAPPDATA/Microsoft/Windows/Explorer", "thumbcache_*.db"),
            Files("LOCALAPPDATA/Microsoft/Windows/Explorer", "iconcache_*.db"),
        ],
    },
    Def {
        id: "shaders",
        group: Group::System,
        name: "显卡着色器缓存",
        note: "清理后游戏第一次运行可能短暂卡顿，之后会重新生成。",
        safe: false,
        admin: false,
        days: 7,
        apps: &[],
        at: &[
            Inside("LOCALAPPDATA/D3DSCache"),
            Inside("LOCALAPPDATA/NVIDIA/DXCache"),
            Inside("LOCALAPPDATA/NVIDIA/GLCache"),
            Inside("LOCALAPPDATA/AMD/DxCache"),
            Inside("LOCALAPPDATA/AMD/DxcCache"),
            Inside("LOCALAPPDATA/AMD/VkCache"),
            Inside("LOCALAPPDATA/AMD/GLCache"),
            Inside("LOCALAPPDATA/Intel/ShaderCache"),
        ],
    },
    chromium(
        "chrome",
        "Chrome 网页缓存",
        &["chrome.exe"],
        &[
            Inside("LOCALAPPDATA/Google/Chrome/User Data/*/Cache"),
            Inside("LOCALAPPDATA/Google/Chrome/User Data/*/Code Cache"),
            Inside("LOCALAPPDATA/Google/Chrome/User Data/*/GPUCache"),
        ],
    ),
    chromium(
        "edge",
        "Edge 网页缓存",
        &["msedge.exe"],
        &[
            Inside("LOCALAPPDATA/Microsoft/Edge/User Data/*/Cache"),
            Inside("LOCALAPPDATA/Microsoft/Edge/User Data/*/Code Cache"),
            Inside("LOCALAPPDATA/Microsoft/Edge/User Data/*/GPUCache"),
        ],
    ),
    chromium(
        "firefox",
        "Firefox 网页缓存",
        &["firefox.exe"],
        &[Inside("LOCALAPPDATA/Mozilla/Firefox/Profiles/*/cache2")],
    ),
    chromium(
        "360",
        "360 浏览器网页缓存",
        &["360chromex.exe", "360chrome.exe", "360se.exe"],
        &[
            Inside("LOCALAPPDATA/360ChromeX/Chrome/User Data/*/Cache"),
            Inside("LOCALAPPDATA/360ChromeX/Chrome/User Data/*/Code Cache"),
            Inside("LOCALAPPDATA/360Chrome/Chrome/User Data/*/Cache"),
            Inside("APPDATA/360se6/User Data/*/Cache"),
        ],
    ),
    chromium(
        "qqbrowser",
        "QQ 浏览器网页缓存",
        &["qqbrowser.exe"],
        &[
            Inside("LOCALAPPDATA/Tencent/QQBrowser/User Data/*/Cache"),
            Inside("LOCALAPPDATA/Tencent/QQBrowser/User Data/*/Code Cache"),
        ],
    ),
    chromium(
        "brave",
        "Brave 网页缓存",
        &["brave.exe"],
        &[
            Inside("LOCALAPPDATA/BraveSoftware/Brave-Browser/User Data/*/Cache"),
            Inside("LOCALAPPDATA/BraveSoftware/Brave-Browser/User Data/*/Code Cache"),
        ],
    ),
    Def {
        id: "music",
        group: Group::App,
        name: "网易云音乐缓存",
        note: "在线听过的歌留下的缓存，不影响已下载的歌曲。",
        safe: false,
        admin: false,
        days: 1,
        apps: &["cloudmusic.exe"],
        at: &[Inside("LOCALAPPDATA/NetEase/CloudMusic/Cache")],
    },
    Def {
        id: "steam",
        group: Group::App,
        name: "Steam 网页缓存",
        note: "Steam 商店页面的缓存，不影响游戏和存档。",
        safe: true,
        admin: false,
        days: 1,
        apps: &["steam.exe"],
        at: &[Inside("LOCALAPPDATA/Steam/htmlcache/Cache")],
    },
    Def {
        id: "packages",
        group: Group::Tools,
        name: "开发工具的下载缓存",
        note: "npm、pip、Yarn、NuGet、Go、Cargo 下载过的安装包，需要时会重新下载。",
        safe: false,
        admin: false,
        days: 7,
        apps: &[],
        at: &[
            Inside("LOCALAPPDATA/npm-cache/_cacache"),
            Inside("LOCALAPPDATA/pip/Cache"),
            Inside("LOCALAPPDATA/Yarn/Cache"),
            Inside("LOCALAPPDATA/NuGet/v3-cache"),
            Inside("LOCALAPPDATA/go-build"),
            Inside("USERPROFILE/.cargo/registry/cache"),
        ],
    },
];

const fn chromium(
    id: &'static str,
    name: &'static str,
    apps: &'static [&'static str],
    at: &'static [Place],
) -> Def {
    Def {
        id,
        group: Group::App,
        name,
        note: "看过的网页留下的缓存。不影响书签、密码和登录状态。",
        safe: true,
        admin: false,
        days: 0,
        apps,
        at,
    }
}

/// 扫描到的一个文件或文件夹。
#[derive(Clone, Debug)]
pub struct Found {
    pub path: PathBuf,
    pub size: u64,
    /// 创建和修改时间中较晚的一个。刚解压出来的文件修改时间可能很旧，创建时间却是新的。
    pub stamp: SystemTime,
    pub dir: bool,
    pub on: bool,
    /// 直接删除的项目里是所属位置的编号，重复文件里是组号。
    pub tag: u32,
}

#[derive(Clone, Debug)]
pub struct Item {
    pub id: &'static str,
    pub group: Group,
    pub name: String,
    pub note: String,
    pub way: Way,
    pub safe: bool,
    /// 暂时不能清理的原因。
    pub blocked: Option<String>,
    /// 需要管理员权限才能清理。
    pub admin: bool,
    pub found: Vec<Found>,
    bases: Vec<PathBuf>,
    /// 没有逐个列出文件的项目（回收站、旧系统）的 (项数, 字节数)。
    lump: (u64, u64),
    lump_on: bool,
}

pub const DUPLICATES: &str = "duplicates";

impl Item {
    fn new(id: &'static str, group: Group, name: &str, note: &str, way: Way) -> Item {
        Item {
            id,
            group,
            name: name.into(),
            note: note.into(),
            way,
            safe: false,
            blocked: None,
            admin: false,
            found: Vec::new(),
            bases: Vec::new(),
            lump: (0, 0),
            lump_on: false,
        }
    }

    /// (项数, 字节数)
    pub fn total(&self) -> (u64, u64) {
        self.found.iter().fold(self.lump, |(n, b), f| {
            (n + !(f.dir && self.way == Way::Delete) as u64, b + f.size)
        })
    }

    pub fn chosen(&self) -> (u64, u64) {
        if self.blocked.is_some() || matches!(self.way, Way::Official(_)) {
            return (0, 0);
        }
        let lump = if self.lump_on { self.lump } else { (0, 0) };
        self.found.iter().filter(|f| f.on).fold(lump, |(n, b), f| {
            (n + !(f.dir && self.way == Way::Delete) as u64, b + f.size)
        })
    }

    /// 全选或全不选。重复文件“全选”时每组保留第一个。
    pub fn set(&mut self, on: bool) {
        self.lump_on = on;
        let twins = self.id == DUPLICATES;
        let mut last = None;
        for f in &mut self.found {
            let first = last.replace(f.tag) != Some(f.tag);
            f.on = on && !(twins && first);
        }
    }

    /// `Some(true)` 全部勾选，`Some(false)` 都没勾选，`None` 部分勾选。
    pub fn state(&self) -> Option<bool> {
        if self.found.is_empty() {
            return Some(self.lump_on);
        }
        let on = self.found.iter().filter(|f| f.on).count();
        let most = if self.id == DUPLICATES {
            let groups: HashSet<u32> = self.found.iter().map(|f| f.tag).collect();
            self.found.len() - groups.len()
        } else {
            self.found.len()
        };
        match on {
            0 => Some(false),
            n if n >= most => Some(true),
            _ => None,
        }
    }
}

/// 扫描所需的环境信息，测试时可以替换。
pub struct Context {
    pub vars: HashMap<String, PathBuf>,
    pub running: HashSet<String>,
    pub elevated: bool,
    pub now: SystemTime,
    /// 用户要求始终保留的位置。
    pub keep: Vec<PathBuf>,
    pub update_pending: bool,
    pub recycle_bin: Option<(u64, u64)>,
    /// 个人文件夹，不能被当作缓存整个清空。
    pub personal: Vec<PathBuf>,
}

impl Context {
    pub fn current(keep: Vec<PathBuf>) -> Context {
        const VARS: [&str; 9] = [
            "TEMP",
            "LOCALAPPDATA",
            "APPDATA",
            "ProgramData",
            "ProgramFiles",
            "ProgramFiles(x86)",
            "SystemRoot",
            "USERPROFILE",
            "SystemDrive",
        ];
        Context {
            vars: VARS
                .iter()
                .filter_map(|v| Some((v.to_string(), PathBuf::from(std::env::var_os(v)?))))
                .filter(|(_, p)| p.is_absolute())
                .collect(),
            running: platform::running(),
            elevated: platform::is_elevated(),
            now: SystemTime::now(),
            keep,
            update_pending: platform::update_pending(),
            recycle_bin: platform::recycle_bin(),
            personal: [
                dirs::home_dir(),
                dirs::document_dir(),
                dirs::desktop_dir(),
                dirs::download_dir(),
                dirs::picture_dir(),
                dirs::video_dir(),
                dirs::audio_dir(),
            ]
            .into_iter()
            .flatten()
            .collect(),
        }
    }

    fn kept(&self, path: &Path) -> bool {
        self.keep.iter().any(|k| is_within(path, k))
    }

    fn old_enough(&self, stamp: SystemTime, days: u32) -> bool {
        let need = Duration::from_secs(days as u64 * 86_400);
        // 时间在未来的一律视为刚刚变化过。
        self.now.duration_since(stamp).is_ok_and(|age| age >= need)
    }

    /// 展开成真实存在的文件夹。
    fn expand(&self, pattern: &str) -> Vec<PathBuf> {
        let mut parts = pattern.split('/');
        let Some(start) = parts.next().and_then(|v| self.vars.get(v)) else {
            return Vec::new();
        };
        let mut dirs = vec![start.clone()];
        for part in parts {
            dirs = if part.contains('*') {
                dirs.iter()
                    .flat_map(|d| fs::read_dir(d).into_iter().flatten().flatten())
                    .filter(|e| e.metadata().is_ok_and(|m| m.is_dir() && !is_reparse(&m)))
                    .filter(|e| glob(part, &e.file_name().to_string_lossy()))
                    .map(|e| e.path())
                    .collect()
            } else {
                dirs.into_iter().map(|d| d.join(part)).collect()
            };
        }
        // 临时文件夹的位置可以由用户指定，名字不像临时文件夹的不清理。
        if pattern == "TEMP" {
            dirs.retain(|d| {
                let text = d.to_string_lossy().to_lowercase();
                text.contains("temp") || text.contains("tmp")
            });
        }
        dirs.retain(|d| d.is_dir());
        dirs.iter().filter_map(|d| self.vet(d)).collect()
    }

    /// 确认一个位置可以整个清空，返回它的真实路径。环境变量可能被改成奇怪的值；文件夹也可能被
    /// 换成指向别处的链接，以管理员身份删除时会误伤别人的文件，所以路径里有任何链接都不清理。
    fn vet(&self, dir: &Path) -> Option<PathBuf> {
        let linked = |d: &Path| fs::symlink_metadata(d).map_or(true, |m| is_reparse(&m));
        if dir.ancestors().any(linked) {
            return None;
        }
        // 这一步只会还原短文件名和大小写。
        let real = real_path(dir)?;
        real.parent()?;
        let resolved = |p: &PathBuf| real_path(p).unwrap_or_else(|| p.clone());
        // 重要文件夹本身或它的上级，绝不能清空。
        let vital = self.vars.iter().filter(|(k, _)| *k != "TEMP").map(|v| v.1);
        let vital = vital.chain(&self.personal);
        (!vital.map(resolved).any(|v| is_within(&v, &real))).then_some(real)
    }
}

fn glob(pattern: &str, name: &str) -> bool {
    let (pattern, name) = (pattern.to_lowercase(), name.to_lowercase());
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or("");
    let Some(mut rest) = name.strip_prefix(first) else {
        return false;
    };
    let mut tail = None;
    for p in parts {
        if let Some(prev) = tail.replace(p) {
            let Some(i) = rest.find(prev) else {
                return false;
            };
            rest = &rest[i + prev.len()..];
        }
    }
    tail.map_or(rest.is_empty(), |t| rest.ends_with(t))
}

fn stamp(meta: &Metadata) -> SystemTime {
    let m = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    meta.created().map_or(m, |c| m.max(c))
}

/// 列出文件夹里的全部内容，不进入链接。
fn walk(
    ctx: &Context,
    base: &Path,
    tag: u32,
    keep: &dyn Fn(&Path, SystemTime) -> bool,
    out: &mut Vec<Found>,
    progress: &Progress,
) {
    let mut stack = vec![base.to_owned()];
    while let Some(dir) = stack.pop() {
        if progress.cancel.load(Relaxed) {
            return;
        }
        for e in fs::read_dir(&dir).into_iter().flatten().flatten() {
            let Ok(meta) = e.metadata() else { continue };
            let path = e.path();
            if is_reparse(&meta) || ctx.kept(&path) {
                continue;
            }
            let stamp = stamp(&meta);
            let dir = meta.is_dir();
            if dir {
                stack.push(path.clone());
            }
            if keep(&path, stamp) {
                progress.items.fetch_add(1, Relaxed);
                out.push(Found {
                    path,
                    size: if dir { 0 } else { meta.len() },
                    stamp,
                    dir,
                    on: false,
                    tag,
                });
            }
        }
    }
}

fn scan_def(ctx: &Context, def: &Def, progress: &Progress) -> Option<Item> {
    let mut item = Item::new(def.id, def.group, def.name, def.note, Way::Delete);
    item.safe = def.safe;
    item.admin = def.admin;
    let own = std::env::current_exe().ok().and_then(|p| real_path(&p));
    for place in def.at {
        let (pattern, name) = match place {
            Inside(p) => (*p, None),
            Files(p, n) => (*p, Some(*n)),
        };
        // 只取指定文件时文件夹不会被清空，不必按“整个清空”来审核。
        let dirs = match name {
            None => ctx.expand(pattern),
            Some(_) => {
                let mut parts = pattern.split('/');
                let start = parts.next().and_then(|v| ctx.vars.get(v));
                let dir = start.map(|s| parts.fold(s.clone(), |d, p| d.join(p)));
                dir.and_then(|d| real_path(&d)).into_iter().collect()
            }
        };
        for base in dirs {
            if item.bases.contains(&base) && name.is_none() {
                continue;
            }
            let tag = item.bases.len() as u32;
            let old =
                |p: &Path, s: SystemTime| own.as_deref() != Some(p) && ctx.old_enough(s, def.days);
            match name {
                None => walk(ctx, &base, tag, &old, &mut item.found, progress),
                Some(pattern) => {
                    for e in fs::read_dir(&base).into_iter().flatten().flatten() {
                        let Ok(meta) = e.metadata() else { continue };
                        let (path, stamp) = (e.path(), stamp(&meta));
                        if meta.is_file()
                            && !is_reparse(&meta)
                            && glob(pattern, &e.file_name().to_string_lossy())
                            && old(&path, stamp)
                            && !ctx.kept(&path)
                        {
                            item.found.push(Found {
                                path,
                                size: meta.len(),
                                stamp,
                                dir: false,
                                on: false,
                                tag,
                            });
                        }
                    }
                }
            }
            item.bases.push(base);
        }
    }
    if item.bases.is_empty() {
        return None;
    }
    if def.admin && !ctx.elevated {
        item.blocked = Some("需要管理员权限".into());
        return Some(item);
    }
    if item.total() == (0, 0) {
        return None;
    }
    if def.apps.iter().any(|a| ctx.running.contains(*a)) {
        item.blocked = Some("软件正在运行，完全退出（包括右下角的托盘图标）后再清理".into());
    }
    if def.id == "windows-update" && ctx.update_pending {
        item.blocked = Some("有更新正等待重启，重启电脑后再清理".into());
    }
    Some(item)
}

/// 用网页技术做的软件（Discord、VS Code、Slack 等）都把网页缓存放在固定的位置，
/// 按结构识别，不需要逐个登记。
fn scan_electron(ctx: &Context, progress: &Progress) -> Option<Item> {
    let mut item = Item::new(
        "electron",
        Group::App,
        "其他软件的网页缓存",
        "Discord、VS Code、Slack 等软件的界面缓存，会自动重新生成。不影响账号和聊天记录。",
        Way::Delete,
    );
    item.safe = true;
    let mut busy = Vec::new();
    for app in ctx.expand("APPDATA/*") {
        if !app.join("Local Storage").is_dir() {
            continue;
        }
        let caches: Vec<PathBuf> = ["Cache/Cache_Data", "Code Cache", "GPUCache"]
            .iter()
            .map(|s| s.split('/').fold(app.clone(), |d, p| d.join(p)))
            .filter(|d| d.is_dir())
            .filter_map(|d| ctx.vet(&d))
            .collect();
        if caches.iter().any(|c| cache_open(c)) {
            busy.extend(app.file_name().map(|n| n.to_string_lossy().into_owned()));
            continue;
        }
        for base in caches {
            let tag = item.bases.len() as u32;
            walk(ctx, &base, tag, &|_, _| true, &mut item.found, progress);
            item.bases.push(base);
        }
    }
    if !busy.is_empty() {
        busy.sort();
        item.note
            .push_str(&format!("正在运行、已跳过：{}。", busy.join("、")));
    }
    (item.total() != (0, 0)).then_some(item)
}

/// 聊天图片和视频超过这么多个月才列出。
const CHAT_MONTHS: i32 = 6;

fn scan_chat(ctx: &Context, bases: &[PathBuf], progress: &Progress) -> Vec<Item> {
    let running = chat::PROGRAMS.iter().any(|p| ctx.running.contains(*p));
    let blocked = running.then(|| "请先完全退出微信、企业微信和 QQ".to_owned());
    // 聊天数据库无论如何都不能动。
    let database = |p: &Path| {
        let ext = p
            .extension()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase();
        ["db", "db-wal", "db-shm", "sqlite", "ldb"].contains(&ext.as_str())
            || p.components()
                .any(|c| c.as_os_str().eq_ignore_ascii_case("db_storage"))
    };

    let mut cache = Item::new(
        "chat-cache",
        Group::Chat,
        "微信缓存",
        "微信自己存放临时数据的文件夹，不含聊天记录和收到的文件。清理后旧图片的预览可能要重新加载。",
        Way::Trash,
    );
    for base in chat::caches(bases) {
        let Some(base) = ctx.vet(&base) else { continue };
        let ok = |p: &Path, s: SystemTime| !database(p) && ctx.old_enough(s, 1);
        walk(ctx, &base, 0, &ok, &mut cache.found, progress);
    }
    cache.found.retain(|f| !f.dir);

    let mut media = Item::new(
        "chat-media",
        Group::Chat,
        "半年前的聊天图片和视频",
        "清理后，在微信里点开这些旧图片和视频会显示已过期。文档不在其中。需要的请先整理出来。",
        Way::Trash,
    );
    let limit = {
        let t: DateTime<Local> = ctx.now.into();
        let d = FileDate::from_mtime(t.timestamp() as u32).expect("当前时间有效");
        d.year * 12 + d.month as i32 - CHAT_MONTHS
    };
    for account in chat::accounts(bases) {
        for dir in &account.dirs {
            // 收到的文件多半是文档，不在这里清理。
            let name = dir
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_lowercase();
            if matches!(name.as_str(), "file" | "filerecv") {
                continue;
            }
            let Some(base) = ctx.vet(dir) else { continue };
            let ok = |p: &Path, s: SystemTime| {
                let ext = p
                    .extension()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_lowercase();
                let picture = matches!(
                    ext.as_str(),
                    "dat" | "jpg" | "jpeg" | "png" | "gif" | "webp" | "mp4" | "mov"
                );
                let secs = s
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs());
                picture
                    && ctx.old_enough(s, 1)
                    && chat::received(p, secs as u32)
                        .is_some_and(|d| d.year * 12 + d.month as i32 <= limit)
            };
            walk(ctx, &base, 0, &ok, &mut media.found, progress);
        }
    }
    media.found.retain(|f| !f.dir);

    [cache, media]
        .into_iter()
        .filter(|i| !i.found.is_empty())
        .map(|mut i| {
            i.found.sort_by_key(|f| std::cmp::Reverse(f.size));
            i.blocked = blocked.clone();
            i
        })
        .collect()
}

const LARGE: u64 = 500 << 20;

fn is_partial(name: &str) -> bool {
    let ext = extension(name).unwrap_or("").to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "crdownload" | "part" | "partial" | "opdownload" | "downloading" | "aria2" | "xltd" | "td"
    )
}

/// 从索引里挑出个人文件中值得清理的。
fn scan_personal(ctx: &Context, ix: &Index, env: &Environment) -> Vec<Item> {
    let mut partial = Item::new(
        "partial",
        Group::Personal,
        "没下载完的文件",
        "超过 7 天没有进展的下载。如果还想继续下载，不要勾选。",
        Way::Trash,
    );
    let mut installers = Item::new(
        "installers",
        Group::Personal,
        "下载过的安装包",
        "“下载”和桌面上超过 30 天的安装程序。软件装好之后就用不到了，需要时可以重新下载。",
        Way::Trash,
    );
    let mut leftovers = Item::new(
        "leftovers",
        Group::Personal,
        "残留的隐藏小文件",
        "Office 异常退出留下的 ~$ 文件，以及 Thumbs.db、.DS_Store。",
        Way::Trash,
    );
    let mut large = Item::new(
        "large",
        Group::Personal,
        "超过 500 MB 的大文件",
        "按大小排列，由你判断哪些不再需要。",
        Way::Trash,
    );
    let mut empty = Item::new(
        "empty-dirs",
        Group::Personal,
        "空文件夹",
        "里面什么都没有的文件夹。",
        Way::RemoveDir,
    );

    let inbox: Vec<PathBuf> = [dirs::download_dir(), dirs::desktop_dir()]
        .into_iter()
        .flatten()
        .chain(ctx.vars.get("DOWNLOADS").cloned())
        .collect();
    let dirs = software::user_dirs(ix, env);
    let known: HashSet<Id> = dirs.iter().map(|d| d.0).collect();
    let mut hollow: HashSet<Id> = HashSet::new();
    // 父文件夹在前，倒序处理时子文件夹已经有结论。
    for (id, path) in dirs.iter().rev() {
        if ctx.kept(path) {
            continue;
        }
        let in_inbox = inbox.iter().any(|d| is_within(path, d));
        let mut only_hollow = true;
        for c in ix.children(*id) {
            let e = ix.get(c);
            if e.is_dir() {
                only_hollow &= known.contains(&c) && hollow.contains(&c);
                continue;
            }
            only_hollow = false;
            let name = ix.name(c);
            let hidden = e.flags & (flag::HIDDEN | flag::SYSTEM) != 0;
            // 链接、以及仅在云端的文件，不占本机空间。
            if e.flags & (flag::LINK | flag::NOSPACE) != 0 {
                continue;
            }
            let stamp = SystemTime::UNIX_EPOCH + Duration::from_secs(e.mtime as u64);
            let add = |item: &mut Item, days: u32| {
                let ok = ctx.old_enough(stamp, days);
                if ok {
                    item.found.push(indexed(path.join(name), e));
                }
                ok
            };
            let leftover = name.starts_with("~$")
                || name.eq_ignore_ascii_case("thumbs.db")
                || name == ".DS_Store";
            if leftover {
                add(&mut leftovers, 1);
            } else if hidden {
                continue;
            } else if is_partial(name) {
                add(&mut partial, 7);
            } else if in_inbox && naming::subtype(e.category(), name, e.size) == "安装包" {
                add(&mut installers, 30);
            } else if e.size >= LARGE {
                add(&mut large, 0);
            }
        }
        let shallow =
            ix.get(*id).flags & flag::ROOT != 0 || ctx.personal.iter().any(|p| is_within(p, path));
        if only_hollow && !shallow {
            hollow.insert(*id);
        }
    }
    // 只列出最外层的空文件夹，里面的跟着一起删除。
    for (id, path) in &dirs {
        if hollow.contains(id) && !hollow.contains(&ix.get(*id).parent) {
            empty.found.push(indexed(path.clone(), ix.get(*id)));
        }
    }
    empty.found.sort_by(|a, b| a.path.cmp(&b.path));
    [partial, installers, leftovers, large, empty]
        .into_iter()
        .filter(|i| !i.found.is_empty())
        .map(|mut i| {
            i.found.sort_by_key(|f| std::cmp::Reverse(f.size));
            i
        })
        .collect()
}

fn indexed(path: PathBuf, e: &Entry) -> Found {
    Found {
        path,
        size: if e.is_dir() { 0 } else { e.size },
        stamp: SystemTime::UNIX_EPOCH,
        dir: e.is_dir(),
        on: false,
        tag: 0,
    }
}

/// 从索引得到的条目补上准确的时间，已经不存在的去掉。
fn refresh(item: &mut Item) {
    item.found = std::mem::take(&mut item.found)
        .into_par_iter()
        .filter_map(|mut f| {
            let meta = fs::symlink_metadata(&f.path).ok()?;
            if is_reparse(&meta) || meta.is_dir() != f.dir {
                return None;
            }
            f.stamp = stamp(&meta);
            if !f.dir {
                f.size = meta.len();
            }
            Some(f)
        })
        .collect();
}

/// 找出全部可以清理的内容，不改动任何文件。重复文件需要读取内容，另由 [`duplicates`] 查找。
pub fn scan(
    ctx: &Context,
    index: &RwLock<Index>,
    env: &Environment,
    progress: &Progress,
) -> Vec<Item> {
    let mut items: Vec<Item> = DEFS
        .par_iter()
        .filter_map(|d| scan_def(ctx, d, progress))
        .collect();
    items.extend(scan_electron(ctx, progress));
    let (bases, personal, old_windows) = {
        let ix = index.read();
        (
            chat::all_bases(&ix),
            scan_personal(ctx, &ix, env),
            old_windows(ctx, &ix),
        )
    };
    items.extend(scan_chat(ctx, &bases, progress));
    items.extend(personal.into_iter().map(|mut i| {
        refresh(&mut i);
        i
    }));
    items.extend(old_windows);
    if let Some((n, size)) = ctx.recycle_bin.filter(|b| b.0 > 0) {
        let mut bin = Item::new(
            "recycle-bin",
            Group::System,
            "回收站",
            "清空后不能再还原。清理前先看一眼里面有没有误删的文件。",
            Way::EmptyRecycleBin,
        );
        bin.lump = (n, size);
        items.push(bin);
    }
    for i in &mut items {
        if i.safe {
            i.set(true);
        }
    }
    items.sort_by(|a, b| {
        (a.group, !a.safe, b.total().1, a.id).cmp(&(b.group, !b.safe, a.total().1, b.id))
    });
    items
}

fn old_windows(ctx: &Context, ix: &Index) -> Option<Item> {
    let drive = ctx.vars.get("SystemDrive")?;
    let root = PathBuf::from(format!("{}\\", drive.display()));
    let size: u64 = ["Windows.old", "$WINDOWS.~BT"]
        .iter()
        .filter_map(|n| ix.lookup(&root.join(n)))
        .map(|id| ix.get(id).size)
        .sum();
    (size > 0).then(|| {
        let mut i = Item::new(
            "windows-old",
            Group::System,
            "旧版本的 Windows",
            "升级系统时留下的备份，删除后不能退回旧版本。请在 Windows 的“临时文件”设置里清理，那里能处理好权限。",
            Way::Official("ms-settings:storagesense"),
        );
        i.lump = (1, size);
        i
    })
}

/// 查找内容相同的个人文件。只比较 `min` 字节以上的，太小的清理了也腾不出空间。
pub fn duplicates(
    ctx: &Context,
    index: &RwLock<Index>,
    env: &Environment,
    min: u64,
    progress: &Progress,
) -> Item {
    let mut files: Vec<(PathBuf, u64)> = Vec::new();
    {
        let ix = index.read();
        for (id, path) in software::user_dirs(&ix, env) {
            if ctx.kept(&path) {
                continue;
            }
            for c in ix.children(id) {
                let e = ix.get(c);
                let skip = flag::LINK | flag::NOSPACE | flag::HIDDEN | flag::SYSTEM;
                if !e.is_dir() && e.flags & skip == 0 && e.size >= min.max(1) {
                    files.push((path.join(ix.name(c)), e.size));
                }
            }
        }
    }
    let mut item = Item::new(
        DUPLICATES,
        Group::Personal,
        "内容相同的重复文件",
        "逐字节内容一致。每组至少保留一份，排在最前面的是建议保留的。",
        Way::Trash,
    );
    let inbox: Vec<PathBuf> = [dirs::download_dir(), dirs::desktop_dir()]
        .into_iter()
        .flatten()
        .collect();
    let mut groups: Vec<Vec<usize>> = dedup::groups(&files, progress);
    groups.sort_by_key(|g| std::cmp::Reverse(files[g[0]].1 * (g.len() as u64 - 1)));
    for (n, mut g) in groups.into_iter().enumerate() {
        // 名字正常、已经归好类、路径简短的那份最像“原件”。
        g.sort_by_cached_key(|&i| {
            let p = &files[i].0;
            let name = p
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            let stem = extension(&name).map_or(&name[..], |x| &name[..name.len() - x.len() - 1]);
            let cat = crate::category::Category::of_name(&name);
            (
                naming::is_random(stem),
                naming::clean_stem(stem, cat, None) != stem,
                inbox.iter().any(|d| is_within(p, d)),
                p.components().count(),
                p.clone(),
            )
        });
        item.found.extend(g.into_iter().map(|i| Found {
            path: files[i].0.clone(),
            size: files[i].1,
            stamp: SystemTime::UNIX_EPOCH,
            dir: false,
            on: false,
            tag: n as u32,
        }));
    }
    refresh(&mut item);
    // 期间被删掉一份的，剩下的不再是重复。
    let mut count: HashMap<u32, usize> = HashMap::new();
    for f in &item.found {
        *count.entry(f.tag).or_default() += 1;
    }
    item.found.retain(|f| count[&f.tag] > 1);
    item
}

// ---- 执行 ----

#[derive(Default, Debug, Clone)]
pub struct Outcome {
    pub deleted: u64,
    pub deleted_bytes: u64,
    pub trashed: u64,
    pub trashed_bytes: u64,
    /// 正在使用或没有权限。
    pub busy: u64,
    /// 扫描之后变化过，为安全起见没有动。
    pub changed: u64,
    pub failed: Vec<(PathBuf, String)>,
    pub cancelled: bool,
}

/// 文件还和扫描时一样。
fn unchanged(f: &Found) -> bool {
    fs::symlink_metadata(&f.path).is_ok_and(|m| {
        !is_reparse(&m)
            && m.is_dir() == f.dir
            && (f.dir || (m.len() == f.size && stamp(&m) == f.stamp))
    })
}

/// 从盘根到当前文件夹，逐层打开并占住，保证路径不会在中途被换成链接。
#[derive(Default)]
pub struct Chain(Vec<(PathBuf, DirGuard)>);

impl Chain {
    pub fn enter(&mut self, dir: &Path) -> io::Result<()> {
        while self.0.last().is_some_and(|(p, _)| !dir.starts_with(p)) {
            self.0.pop();
        }
        let held = self.0.last().map(|(p, _)| p.clone());
        let todo: Vec<&Path> = dir
            .ancestors()
            .take_while(|d| held.as_deref() != Some(*d))
            .collect();
        for d in todo.into_iter().rev() {
            self.0.push((d.to_owned(), DirGuard::open(d)?));
        }
        Ok(())
    }
}

fn note_error(out: &mut Outcome, path: &Path, e: &io::Error) {
    match (e.kind(), e.raw_os_error()) {
        (io::ErrorKind::NotFound, _) => {}
        (io::ErrorKind::PermissionDenied, _) => out.busy += 1,
        (_, Some(32 | 33)) if cfg!(windows) => out.busy += 1,
        _ => out.failed.push((path.to_owned(), e.to_string())),
    }
}

fn delete(item: &Item, progress: &Progress, out: &mut Outcome) {
    let mut chosen: Vec<&Found> = item.found.iter().filter(|f| f.on).collect();
    chosen.sort_by(|a, b| a.path.cmp(&b.path));
    let mut chain = Chain::default();
    let (dirs, files): (Vec<&Found>, Vec<&Found>) = chosen.into_iter().partition(|f| f.dir);
    let mut bad = None;
    for f in files {
        if progress.cancel.load(Relaxed) {
            out.cancelled = true;
            return;
        }
        progress.items.fetch_add(1, Relaxed);
        let Some(dir) = f.path.parent() else { continue };
        // 只删除扫描时审核过的位置里面的文件。
        if !item.bases.iter().any(|b| dir.starts_with(b)) {
            continue;
        }
        if bad.as_deref() == Some(dir) {
            continue;
        }
        if let Err(e) = chain.enter(dir) {
            note_error(out, dir, &e);
            bad = Some(dir.to_owned());
            continue;
        }
        if !unchanged(f) {
            out.changed += f.path.symlink_metadata().is_ok() as u64;
            continue;
        }
        let mut r = fs::remove_file(&f.path);
        if cfg!(windows)
            && r.as_ref()
                .is_err_and(|e| e.kind() == io::ErrorKind::PermissionDenied)
        {
            // 只读文件要先去掉只读属性。
            if let Ok(mut perm) = fs::metadata(&f.path).map(|m| m.permissions())
                && perm.readonly()
            {
                #[allow(clippy::permissions_set_readonly_false)]
                perm.set_readonly(false);
                r = fs::set_permissions(&f.path, perm).and_then(|_| fs::remove_file(&f.path));
            }
        }
        match r {
            Ok(()) => {
                out.deleted += 1;
                out.deleted_bytes += f.size;
            }
            Err(e) => note_error(out, &f.path, &e),
        }
    }
    // 由深到浅删除空出来的文件夹。里面还有东西时系统会拒绝，正合适。
    for f in dirs.into_iter().rev() {
        if let Some(dir) = f.path.parent()
            && chain.enter(dir).is_ok()
        {
            let _ = fs::remove_dir(&f.path);
        }
    }
}

/// 逐个核对后移到回收站。
fn trash(files: &[&Found], progress: &Progress, out: &mut Outcome) {
    for batch in files.chunks(64) {
        if progress.cancel.load(Relaxed) {
            out.cancelled = true;
            return;
        }
        let ready: Vec<&Found> = batch.iter().copied().filter(|f| unchanged(f)).collect();
        out.changed += batch
            .iter()
            .filter(|f| f.path.symlink_metadata().is_ok())
            .count() as u64
            - ready.len() as u64;
        let paths: Vec<PathBuf> = ready.iter().map(|f| f.path.clone()).collect();
        let mut why = platform::move_to_trash(&paths).err();
        if why.is_some() {
            // 一批里有一个失败会让其余的也停下，改为逐个处理。
            for p in &paths {
                if p.symlink_metadata().is_ok() {
                    why = platform::move_to_trash(std::slice::from_ref(p))
                        .err()
                        .or(why);
                }
            }
        }
        for f in ready {
            if f.path.symlink_metadata().is_err() {
                out.trashed += 1;
                out.trashed_bytes += f.size;
            } else {
                let why = why.clone().unwrap_or_else(|| "没有移动成功".into());
                out.failed.push((f.path.clone(), why));
            }
        }
        progress.items.fetch_add(batch.len() as u64, Relaxed);
    }
}

/// 重复文件：每组必须还有一份没被选中、并且原样还在，才处理其余的。
fn spare_twins<'a>(item: &'a Item, out: &mut Outcome) -> Vec<&'a Found> {
    let mut groups: BTreeMap<u32, Vec<&Found>> = BTreeMap::new();
    for f in &item.found {
        groups.entry(f.tag).or_default().push(f);
    }
    let mut chosen = Vec::new();
    for g in groups.into_values() {
        let (mut go, stay): (Vec<&Found>, Vec<&Found>) = g.into_iter().partition(|f| f.on);
        if stay.is_empty() && !go.is_empty() {
            go.remove(0);
        } else if !stay.iter().any(|f| unchanged(f)) {
            out.changed += go.len() as u64;
            continue;
        }
        chosen.extend(go);
    }
    chosen
}

/// 从扫描到动手之间可能又打开了软件，清理前再确认一次。
pub fn recheck(items: &mut [Item], running: &HashSet<String>) {
    for item in items {
        let apps = match item.group {
            Group::Chat => chat::PROGRAMS,
            _ => DEFS
                .iter()
                .find(|d| d.id == item.id)
                .map_or(&[][..], |d| d.apps),
        };
        if apps.iter().any(|a| running.contains(*a)) {
            item.blocked = Some("软件正在运行".into());
        }
        if item.id == "electron" {
            let open: Vec<bool> = item.bases.iter().map(|b| cache_open(b)).collect();
            for f in &mut item.found {
                f.on &= !open.get(f.tag as usize).copied().unwrap_or(true);
            }
        }
    }
}

/// 软件开着的时候会一直占用缓存里的这两个文件中的一个。
fn cache_open(base: &Path) -> bool {
    ["index", "data_0"]
        .iter()
        .any(|f| platform::in_use(&base.join(f)))
}

/// 清理勾选的内容。
pub fn execute(items: &[Item], progress: &Progress) -> Outcome {
    let mut out = Outcome::default();
    for item in items.iter().filter(|i| i.chosen().0 > 0) {
        if out.cancelled {
            break;
        }
        let chosen = || item.found.iter().filter(|f| f.on).collect::<Vec<_>>();
        match item.way {
            Way::Delete => delete(item, progress, &mut out),
            Way::Trash if item.id == DUPLICATES => {
                let files = spare_twins(item, &mut out);
                trash(&files, progress, &mut out);
            }
            Way::Trash => trash(&chosen(), progress, &mut out),
            Way::RemoveDir => {
                for f in chosen() {
                    if !unchanged(f) {
                        out.changed += f.path.symlink_metadata().is_ok() as u64;
                        continue;
                    }
                    match remove_empty(&f.path) {
                        Ok(true) => out.deleted += 1,
                        Ok(false) => out.changed += 1,
                        Err(e) => note_error(&mut out, &f.path, &e),
                    }
                }
            }
            Way::EmptyRecycleBin => match platform::empty_recycle_bin() {
                Ok(()) => {
                    out.deleted += item.lump.0;
                    out.deleted_bytes += item.lump.1;
                }
                Err(e) => out.failed.push((PathBuf::from("回收站"), e)),
            },
            Way::Official(_) => {}
        }
    }
    out
}

/// 删除一层套一层的空文件夹。发现任何文件就整个保留，返回 false。
fn remove_empty(dir: &Path) -> io::Result<bool> {
    let mut all = vec![dir.to_owned()];
    let mut i = 0;
    while i < all.len() {
        for e in fs::read_dir(&all[i])? {
            let e = e?;
            let meta = e.metadata()?;
            if !meta.is_dir() || is_reparse(&meta) {
                return Ok(false);
            }
            all.push(e.path());
        }
        i += 1;
    }
    for d in all.iter().rev() {
        fs::remove_dir(d)?;
    }
    Ok(true)
}

// ---- 清理记录 ----

#[derive(Serialize, Deserialize)]
struct Record {
    time: i64,
    items: Vec<String>,
    deleted: u64,
    deleted_bytes: u64,
    trashed: u64,
    trashed_bytes: u64,
}

pub fn record(log: &Path, items: &[Item], out: &Outcome) -> Result<()> {
    if out.deleted + out.trashed == 0 {
        return Ok(());
    }
    if let Some(dir) = log.parent() {
        fs::create_dir_all(dir)?;
    }
    let line = serde_json::to_string(&Record {
        time: Local::now().timestamp(),
        items: items
            .iter()
            .filter(|i| i.chosen().0 > 0)
            .map(|i| i.name.clone())
            .collect(),
        deleted: out.deleted,
        deleted_bytes: out.deleted_bytes,
        trashed: out.trashed,
        trashed_bytes: out.trashed_bytes,
    })?;
    let mut f = fs::OpenOptions::new().create(true).append(true).open(log)?;
    writeln!(f, "{line}")?;
    Ok(())
}

/// (上次清理的时间, 累计删除的字节数)
pub fn history(log: &Path) -> Option<(DateTime<Local>, u64)> {
    let file = io::BufReader::new(fs::File::open(log).ok()?);
    let records: Vec<Record> = file
        .lines()
        .map_while(|l| l.ok())
        .filter_map(|l| serde_json::from_str(&l).ok())
        .collect();
    let last = Local.timestamp_opt(records.last()?.time, 0).earliest()?;
    Some((last, records.iter().map(|r| r.deleted_bytes).sum()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::{Options, scan_tree};
    use tempfile::TempDir;

    const DAY: u64 = 86_400;

    fn put(root: &Path, rel: &str, data: &str) -> PathBuf {
        let p = rel.split('/').fold(root.to_owned(), |p, x| p.join(x));
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, data).unwrap();
        p
    }

    /// 新建文件的创建时间总是现在，所以把“现在”往后拨来模拟旧文件。
    fn context(root: &Path, later: u64) -> Context {
        let dir = |n: &str| {
            let d = root.join(n);
            fs::create_dir_all(&d).unwrap();
            d
        };
        let vars = [
            ("TEMP", dir("Temp")),
            ("LOCALAPPDATA", dir("Local")),
            ("APPDATA", dir("Roaming")),
            ("SystemRoot", dir("Windows")),
            ("USERPROFILE", dir("home")),
        ];
        Context {
            vars: vars.map(|(k, v)| (k.to_owned(), v)).into(),
            running: HashSet::new(),
            elevated: false,
            now: SystemTime::now() + Duration::from_secs(later * DAY),
            keep: Vec::new(),
            update_pending: false,
            recycle_bin: None,
            personal: vec![root.join("home")],
        }
    }

    fn index(root: &Path) -> RwLock<Index> {
        let ix = RwLock::new(Index::new());
        let id = ix.write().add_root(root.to_str().unwrap());
        scan_tree(
            &ix,
            id,
            root.to_owned(),
            &Progress::default(),
            &Options::default(),
        );
        ix
    }

    fn run(ctx: &Context, root: &Path) -> Vec<Item> {
        scan(
            ctx,
            &index(root),
            &Environment::default(),
            &Progress::default(),
        )
    }

    fn get<'a>(items: &'a [Item], id: &str) -> Option<&'a Item> {
        items.iter().find(|i| i.id == id)
    }

    #[test]
    fn globs() {
        assert!(glob("*.log", "CBS.LOG") && glob("thumbcache_*.db", "thumbcache_96.db"));
        assert!(glob("*", "x") && glob("a*b*c", "aXbYc") && glob("MEMORY.DMP", "memory.dmp"));
        assert!(!glob("*.log", "a.log.txt") && !glob("a*b*c", "acb") && !glob("abc", "abcd"));
    }

    #[test]
    fn caches_are_removed_and_nothing_else() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        let ctx = context(root, 40);
        put(root, "Temp/a/b/old.tmp", "12345");
        put(root, "Temp/readonly.tmp", "1");
        let chrome = "Local/Google/Chrome/User Data";
        put(
            root,
            &format!("{chrome}/Default/Cache/Cache_Data/f_01"),
            "cache",
        );
        put(root, &format!("{chrome}/Default/Login Data"), "password");
        put(root, &format!("{chrome}/Profile 1/Code Cache/js/x"), "js");
        put(root, "Roaming/SomeChat/Local Storage/x", "account");
        put(root, "Roaming/SomeChat/Cache/Cache_Data/f", "web");
        put(root, "Roaming/NotElectron/Cache/Cache_Data/f", "own data");
        let mut ro = fs::metadata(root.join("Temp/readonly.tmp"))
            .unwrap()
            .permissions();
        ro.set_readonly(true);
        fs::set_permissions(root.join("Temp/readonly.tmp"), ro).unwrap();

        let items = run(&ctx, root);
        assert_eq!(get(&items, "temp").unwrap().chosen(), (2, 6));
        assert_eq!(get(&items, "chrome").unwrap().chosen(), (2, 7));
        assert_eq!(get(&items, "electron").unwrap().chosen(), (1, 3));
        assert_eq!(get(&items, "windows-temp").map(|i| i.chosen()), None);
        let out = execute(&items, &Progress::default());
        assert!(out.failed.is_empty() && out.busy == 0, "{out:?}");
        assert_eq!((out.deleted, out.deleted_bytes), (5, 16));
        // 文件夹本身留下，里面清空；其余原样。
        assert_eq!(fs::read_dir(root.join("Temp")).unwrap().count(), 0);
        assert!(
            root.join("Local/Google/Chrome/User Data/Default/Cache")
                .is_dir()
        );
        assert!(
            root.join("Local/Google/Chrome/User Data/Default/Login Data")
                .is_file()
        );
        assert!(root.join("Roaming/SomeChat/Local Storage/x").is_file());
        assert!(
            root.join("Roaming/NotElectron/Cache/Cache_Data/f")
                .is_file()
        );
    }

    #[test]
    fn recent_kept_and_changed_files_survive() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        put(root, "Temp/new.tmp", "x");
        assert!(get(&run(&context(root, 0), root), "temp").is_none());

        let mut ctx = context(root, 5);
        put(root, "Temp/keep/me", "x");
        let edited = put(root, "Temp/edited", "x");
        ctx.keep = vec![root.join("Temp").join("keep")];
        ctx.keep = ctx.keep.iter().filter_map(|p| real_path(p)).collect();
        let items = run(&ctx, root);
        assert_eq!(get(&items, "temp").unwrap().chosen().0, 2);
        fs::write(&edited, "changed since the scan").unwrap();
        let out = execute(&items, &Progress::default());
        assert_eq!((out.deleted, out.changed), (1, 1));
        assert!(edited.exists() && root.join("Temp/keep/me").exists());
    }

    #[test]
    fn running_programs_and_missing_rights_block() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        put(root, "Local/Google/Chrome/User Data/Default/Cache/x", "x");
        put(root, "Windows/Temp/x", "x");
        let mut ctx = context(root, 5);
        ctx.running.insert("chrome.exe".into());
        let items = run(&ctx, root);
        assert!(get(&items, "chrome").unwrap().blocked.is_some());
        assert!(get(&items, "windows-temp").unwrap().blocked.is_some());
        assert_eq!(execute(&items, &Progress::default()).deleted, 0);
        ctx.elevated = true;
        assert_eq!(get(&run(&ctx, root), "windows-temp").unwrap().chosen().0, 1);
    }

    #[test]
    fn refuses_to_empty_important_places() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        put(root, "home/Documents/thesis.docx", "x");
        put(root, "Windows/System32/a.dll", "x");
        for bad in ["home", "", "Windows", "Local", "home/Documents"] {
            let mut ctx = context(root, 5);
            ctx.vars.insert("TEMP".into(), root.join(bad));
            assert!(ctx.vet(&root.join("Temp")).is_some());
            let refused = ctx.vet(&root.join(bad)).is_none();
            assert_eq!(refused, bad != "home/Documents", "{bad}");
        }
        // 位置本身没有问题，但名字不像临时文件夹。
        let ctx = |temp: &str| {
            let mut c = context(root, 5);
            c.vars.insert("TEMP".into(), PathBuf::from(temp));
            c.expand("TEMP").len()
        };
        let usr = if cfg!(windows) {
            "C:\\Program Files"
        } else {
            "/usr/share"
        };
        assert_eq!(ctx(usr), 0);
    }

    #[cfg(unix)]
    #[test]
    fn links_are_never_followed() {
        use std::os::unix::fs::symlink;
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        let precious = put(root, "home/Documents/thesis.docx", "x");
        let ctx = context(root, 5);
        put(root, "Temp/sub/x", "x");
        symlink(root.join("home/Documents"), root.join("Temp/link")).unwrap();
        // 整个缓存位置被换成指向个人文件夹的链接。
        symlink(root.join("home"), root.join("Local/CrashDumps")).unwrap();
        symlink(root.join("other"), root.join("Local/D3DSCache")).unwrap();
        put(root, "other/project/main.rs", "x");
        put(root, "Windows/System32/a.dll", "x");
        let items = run(&ctx, root);
        assert!(get(&items, "reports").is_none() && get(&items, "shaders").is_none());
        // 扫描之后，中间的文件夹被换成链接。
        fs::rename(root.join("Temp/sub"), root.join("moved")).unwrap();
        symlink(root.join("moved"), root.join("Temp/sub")).unwrap();
        let out = execute(&items, &Progress::default());
        assert_eq!(out.deleted, 0);
        assert!(root.join("moved/x").exists() && precious.exists());
    }

    #[test]
    fn personal_files_are_listed_but_not_chosen() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        put(root, "disk/下载/电影.mkv.crdownload", "x");
        put(root, "disk/下载/~$报告.docx", "x");
        put(root, "disk/资料/空/更空/x", "x");
        fs::remove_file(root.join("disk/资料/空/更空/x")).unwrap();
        put(root, "disk/资料/合同.docx", "x");
        put(root, "disk/工具/app.exe", "x");
        put(root, "disk/工具/core.dll", "x");
        put(root, "disk/工具/data.part", "x");
        fs::create_dir(root.join("disk/工具/plugins")).unwrap();
        let items = run(&context(root, 40), &root.join("disk"));
        let names = |id: &str| -> Vec<String> {
            let list = &get(&items, id).unwrap().found;
            list.iter()
                .map(|f| f.path.file_name().unwrap().to_string_lossy().into_owned())
                .collect()
        };
        assert_eq!(names("partial"), ["电影.mkv.crdownload"]);
        assert_eq!(names("leftovers"), ["~$报告.docx"]);
        assert_eq!(names("empty-dirs"), ["空"]);
        assert!(items.iter().all(|i| i.chosen().0 == 0));

        let mut empty = get(&items, "empty-dirs").unwrap().clone();
        empty.set(true);
        put(root, "disk/资料/空/更空/new.txt", "x");
        let out = execute(std::slice::from_ref(&empty), &Progress::default());
        assert_eq!((out.deleted, out.changed), (0, 1));
        fs::remove_file(root.join("disk/资料/空/更空/new.txt")).unwrap();
        assert_eq!(execute(&[empty], &Progress::default()).deleted, 1);
        assert!(!root.join("disk/资料/空").exists() && root.join("disk/资料/合同.docx").exists());
    }

    fn duplicates_in(root: &Path) -> Item {
        let ctx = context(root, 0);
        let disk = root.join("disk");
        duplicates(
            &ctx,
            &index(&disk),
            &Environment::default(),
            1,
            &Progress::default(),
        )
    }

    #[test]
    fn one_of_each_duplicate_always_stays() {
        let t: TempDir = tempfile::tempdir().unwrap();
        let root = t.path();
        put(root, "disk/a/报告(1).docx", "same content");
        put(root, "disk/a/报告.docx", "same content");
        put(root, "disk/b/c/报告.docx", "same content");
        put(root, "disk/b/other.docx", "unlike text!");
        let mut item = duplicates_in(root);
        assert_eq!(item.found.len(), 3);
        assert!(item.found[0].path.ends_with("a/报告.docx"));
        item.set(true);
        assert_eq!(item.chosen().0, 2);
        assert_eq!(item.state(), Some(true));
        // 即使三份都勾上，也要留一份。
        item.found[0].on = true;
        assert_eq!(spare_twins(&item, &mut Outcome::default()).len(), 2);
        // 打算保留的那份已经变了，就都不动。
        item.found[0].on = false;
        fs::write(&item.found[0].path, "edited").unwrap();
        let mut out = Outcome::default();
        assert!(spare_twins(&item, &mut out).is_empty());
        assert_eq!(out.changed, 2);
    }

    #[test]
    fn chat_media_goes_by_month_and_databases_are_safe() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        let w = "disk/xwechat_files/wxid_a";
        put(root, &format!("{w}/msg/video/2020-01/a.mp4"), "video");
        put(
            root,
            &format!("{w}/msg/attach/9e10/2020-01/Img/b.dat"),
            "img",
        );
        put(
            root,
            &format!("{w}/msg/attach/9e10/2020-01/Rec/x/合同.pdf"),
            "doc",
        );
        put(root, &format!("{w}/msg/video/2099-01/new.mp4"), "video");
        put(root, &format!("{w}/msg/file/2020-01/照片.jpg"), "file");
        put(root, &format!("{w}/cache/2020-01/x.bin"), "cache");
        put(root, &format!("{w}/cache/session.db"), "db");
        put(root, &format!("{w}/db_storage/message/message_0.db"), "db");
        let mut ctx = context(root, 3);
        let mut items = run(&ctx, &root.join("disk"));
        // 本机默认位置里可能有真实的聊天数据，只看测试自己创建的。
        for i in &mut items {
            i.found
                .retain(|f| f.path.starts_with(real_path(root).unwrap()));
        }
        assert_eq!(get(&items, "chat-media").unwrap().total(), (2, 8));
        assert_eq!(get(&items, "chat-cache").unwrap().total(), (1, 5));
        assert!(items.iter().all(|i| i.chosen().0 == 0));
        ctx.running.insert("weixin.exe".into());
        let items = run(&ctx, &root.join("disk"));
        assert!(get(&items, "chat-media").unwrap().blocked.is_some());
    }

    #[test]
    fn history_adds_up() {
        let t = tempfile::tempdir().unwrap();
        let log = t.path().join("x/clean.jsonl");
        assert!(history(&log).is_none());
        for n in [5, 7] {
            let out = Outcome {
                deleted: 1,
                deleted_bytes: n,
                ..Outcome::default()
            };
            record(&log, &[], &out).unwrap();
        }
        assert_eq!(history(&log).unwrap().1, 12);
    }
}
