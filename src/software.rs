//! 软件盘点：哪些可以移动、哪些不能，以及为什么。
//!
//! 判断依据是系统里有没有东西“记住”了软件的位置：注册表安装记录、系统服务、开机启动项、
//! 快捷方式。没有任何地方记录它，才能放心地整个搬走。

use crate::category::extension;
use crate::index::{Id, Index, NONE, NewEntry, flag};
use crate::naming;
use crate::platform::is_within;
use crate::uninstall::Key;
use chrono::NaiveDate;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Hash)]
pub enum Verdict {
    Movable,
    Careful,
    Fixed,
}

impl Verdict {
    pub fn label(self) -> &'static str {
        match self {
            Verdict::Movable => "可以移动",
            Verdict::Careful => "谨慎移动",
            Verdict::Fixed => "不可移动",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Advice {
    pub verdict: Verdict,
    /// 为什么这样判断。
    pub reason: String,
    /// 建议怎么做。
    pub tip: String,
}

/// 从哪里得知装了这个软件。
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Origin {
    /// 没有登记，只是一个放着程序的文件夹，也就是绿色软件。
    #[default]
    Folder,
    /// 注册表“卸载”列表里的一项。
    Registry(Key),
    /// 微软应用商店的应用，记录包的全名。
    Store(String),
}

/// 一个安装好的软件。
#[derive(Clone, Debug, Default)]
pub struct Registered {
    pub name: String,
    pub version: String,
    pub publisher: String,
    pub location: Option<PathBuf>,
    pub size: u64,
    /// 软件自带的卸载命令。
    pub uninstall: Option<String>,
    /// 不需要一步步点击的卸载命令。
    pub quiet: Option<String>,
    /// 要管理员权限才能改写它的登记。当前用户的登记任何程序都能改写，其中的命令不能以管理员身份
    /// 运行，位置也不能尽信。
    pub trusted: bool,
    /// 系统组件，不出现在“已安装的应用”里，只用来判断哪些文件夹还有人在用。
    pub hidden: bool,
    pub installed: Option<NaiveDate>,
    pub website: Option<String>,
    /// 图标所在的文件和序号，例如 `C:\\x\\a.exe,0`。
    pub icon: Option<String>,
    pub origin: Origin,
}

impl Registered {
    pub fn key(&self) -> Option<&Key> {
        match &self.origin {
            Origin::Registry(k) => Some(k),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Holder {
    Service,
    Startup,
}

#[derive(Clone, Debug)]
pub struct Shortcut {
    pub name: String,
    pub target: PathBuf,
    /// 快捷方式文件自己的位置。
    pub file: PathBuf,
}

/// 从系统收集到的、记录了软件位置的信息。
#[derive(Default, Debug)]
pub struct Environment {
    pub registered: Vec<Registered>,
    pub holders: Vec<(PathBuf, Holder)>,
    pub shortcuts: Vec<Shortcut>,
    pub windows: Option<PathBuf>,
    /// Program Files、ProgramData、AppData 等。
    pub install_dirs: Vec<PathBuf>,
    /// 其中只放程序的，也就是 Program Files。
    pub program_dirs: Vec<PathBuf>,
}

fn has_component(path: &Path, name: &str) -> bool {
    path.iter().any(|c| c.eq_ignore_ascii_case(name))
}

/// 判断一个软件文件夹或程序文件能不能移动。
pub fn judge(path: &Path, env: &Environment) -> Advice {
    let advice = |verdict, reason: String, tip: &str| Advice {
        verdict,
        reason,
        tip: tip.into(),
    };
    if env.windows.as_deref().is_some_and(|w| is_within(path, w)) {
        return advice(
            Verdict::Fixed,
            "Windows 系统文件".into(),
            "不要移动或删除。",
        );
    }
    if has_component(path, "WindowsApps") {
        return advice(
            Verdict::Fixed,
            "来自微软应用商店".into(),
            "在“设置 → 应用 → 已安装的应用”里选中它，点“移动”可以换到其他磁盘。",
        );
    }
    if has_component(path, "steamapps") {
        return advice(
            Verdict::Careful,
            "由 Steam 管理的游戏".into(),
            "在 Steam 里右键游戏 → 属性 → 已安装文件 → 移动安装文件夹，不要直接搬。",
        );
    }
    if let Some(r) = env.registered.iter().find(|r| {
        r.location
            .as_deref()
            .is_some_and(|l| is_within(path, l) || is_within(l, path))
    }) {
        return advice(
            Verdict::Fixed,
            format!("已安装的软件“{}”，系统记录了它的位置", r.name),
            "想换位置：先卸载，再重新安装到新的磁盘。",
        );
    }
    if env.install_dirs.iter().any(|d| is_within(path, d)) {
        return advice(
            Verdict::Fixed,
            "位于软件安装目录或软件数据目录".into(),
            "想换位置：先卸载，再重新安装到新的磁盘。",
        );
    }
    let holder = |kind| {
        env.holders
            .iter()
            .any(|(p, h)| *h == kind && is_within(p, path))
    };
    if holder(Holder::Service) {
        return advice(
            Verdict::Fixed,
            "有系统服务从这里启动".into(),
            "移动后服务会启动失败。先在软件自己的设置里卸载服务，再移动。",
        );
    }
    if holder(Holder::Startup) {
        return advice(
            Verdict::Careful,
            "设置了开机自动启动".into(),
            "先在软件里关闭开机启动并退出，移动后再重新打开这个选项。",
        );
    }
    let links: Vec<&str> = env
        .shortcuts
        .iter()
        .filter(|s| is_within(&s.target, path))
        .map(|s| s.name.as_str())
        .collect();
    if let Some(first) = links.first() {
        return advice(
            Verdict::Careful,
            match links.len() {
                1 => format!("快捷方式“{first}”指向这里"),
                n => format!("“{first}”等 {n} 个快捷方式指向这里"),
            },
            "可以整个移动，但移动后旧的快捷方式会失效，需要删掉并重新创建。",
        );
    }
    advice(
        Verdict::Movable,
        "没有安装记录，也没有其他地方引用它".into(),
        "如果是文件夹，请整个移动，不要拆开里面的文件。",
    )
}

/// 文件夹直接包含程序运行所需的组件，拆开就不能用了。
pub fn is_app_folder(entries: &[NewEntry]) -> bool {
    app_folder(
        entries
            .iter()
            .map(|e| (e.name.as_str(), e.flags & flag::DIR != 0)),
    )
}

fn app_folder<'a>(entries: impl Iterator<Item = (&'a str, bool)>) -> bool {
    let (mut exe, mut part) = (false, false);
    for (name, is_dir) in entries {
        let name = name.to_ascii_lowercase();
        if is_dir {
            part |= matches!(
                name.as_str(),
                "resources" | "locales" | "plugins" | "lib" | "bin" | "jre" | "_internal" | "data"
            );
            continue;
        }
        match extension(&name) {
            Some("exe") => {
                // 有卸载程序说明是装上去的软件。
                part |= name.starts_with("unins");
                exe = true;
            }
            Some("dll" | "pak" | "pyd" | "asar" | "ocx" | "jar") => part = true,
            _ => {}
        }
    }
    exe && part
}

/// 代码项目，移动其中的单个文件会破坏它。
pub fn is_project(entries: &[NewEntry]) -> bool {
    entries.iter().any(|e| is_project_marker(&e.name))
}

fn is_project_marker(name: &str) -> bool {
    const MARKERS: &[&str] = &[
        ".git",
        ".svn",
        ".hg",
        ".idea",
        ".vscode",
        "node_modules",
        "package.json",
        "cargo.toml",
        "go.mod",
        "pom.xml",
        "build.gradle",
        "cmakelists.txt",
        "makefile",
        "pyproject.toml",
        "setup.py",
        "pyvenv.cfg",
    ];
    let name = name.to_ascii_lowercase();
    MARKERS.contains(&name.as_str())
        || matches!(
            extension(&name),
            Some("sln" | "vcxproj" | "csproj" | "xcodeproj")
        )
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Installed,
    Store,
    Portable,
    Installer,
    SingleFile,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::Installed => "已安装",
            Kind::Store => "商店应用",
            Kind::Portable => "绿色软件",
            Kind::Installer => "安装包",
            Kind::SingleFile => "单文件程序",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Item {
    pub name: String,
    pub detail: String,
    pub path: Option<PathBuf>,
    pub size: u64,
    pub kind: Kind,
    pub advice: Advice,
    /// 卸载要用到的信息。安装包和单文件程序没有。
    pub app: Option<Registered>,
}

/// 不进入查找的位置：系统、软件自己的目录、隐藏目录、代码项目。
fn skip_dir(ix: &Index, id: Id, path_known: Option<&Path>, env: &Environment) -> bool {
    let e = ix.get(id);
    if e.flags & flag::ROOT != 0 {
        return false;
    }
    if e.flags & (flag::HIDDEN | flag::SYSTEM | flag::LINK) != 0 {
        return true;
    }
    let name = ix.name(id);
    if name.starts_with(['.', '$']) || name.eq_ignore_ascii_case("Windows.old") {
        return true;
    }
    if ix.children(id).any(|c| is_project_marker(ix.name(c))) {
        return true;
    }
    path_known.is_some_and(|p| {
        crate::chat::data_root(p).is_some()
            || env
                .windows
                .iter()
                .chain(&env.install_dirs)
                .any(|d| is_within(p, d))
    })
}

/// 没有登记图标时，用快捷方式指向的主程序的图标。
fn shortcut_icon(r: &Registered, env: &Environment) -> Option<String> {
    let at = r.location.as_deref()?;
    let mut links = env.shortcuts.iter().filter(|s| is_within(&s.target, at));
    Some(links.next()?.target.to_string_lossy().into_owned())
}

/// 绿色软件的主程序：名字和文件夹相同的，没有就取最大的。
fn main_program(ix: &Index, dir: Id) -> Option<&str> {
    let folder = ix.name(dir).to_lowercase();
    let exe = ix.children(dir).filter(|&c| {
        !ix.get(c).is_dir() && extension(ix.name(c)).is_some_and(|x| x.eq_ignore_ascii_case("exe"))
    });
    let best = exe.max_by_key(|&c| {
        let name = ix.name(c).to_lowercase();
        (
            folder.contains(name.trim_end_matches(".exe")),
            ix.get(c).size,
        )
    });
    best.map(|c| ix.name(c))
}

/// 盘点电脑上的软件：注册表里已安装的，加上索引中找到的绿色软件和安装包。
pub fn survey(ix: &Index, env: &Environment) -> Vec<Item> {
    let shared = crate::platform::common_folders();
    let mut items = Vec::new();
    let mut seen = HashSet::new();
    for r in &env.registered {
        // 32 位和 64 位注册表里可能各有一份。
        if r.hidden || !seen.insert((r.name.to_lowercase(), r.version.clone())) {
            continue;
        }
        let measured = r
            .location
            .as_deref()
            .and_then(|l| ix.lookup(l))
            .map(|id| ix.get(id).size);
        let advice = match &r.location {
            Some(l) => judge(l, env),
            None => Advice {
                verdict: Verdict::Fixed,
                reason: format!("已安装的软件“{}”", r.name),
                tip: "想换位置：先卸载，再重新安装到新的磁盘。".into(),
            },
        };
        let detail = [r.version.as_str(), r.publisher.as_str()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" · ");
        items.push(Item {
            name: r.name.clone(),
            detail,
            path: r.location.clone(),
            size: measured.filter(|s| *s > 0).unwrap_or(r.size),
            kind: match r.origin {
                Origin::Store(_) => Kind::Store,
                _ => Kind::Installed,
            },
            advice,
            app: Some(Registered {
                icon: r.icon.clone().or_else(|| shortcut_icon(r, env)),
                ..r.clone()
            }),
        });
    }

    let mut stack: Vec<(Id, PathBuf)> = ix
        .roots()
        .iter()
        .map(|&r| (r, PathBuf::from(ix.name(r))))
        .collect();
    while let Some((dir, path)) = stack.pop() {
        let children: Vec<Id> = ix.children(dir).collect();
        let is_root = ix.get(dir).parent == NONE;
        let listed = children.iter().map(|&c| (ix.name(c), ix.get(c).is_dir()));
        if !is_root && app_folder(listed) && !is_shared_folder(&shared, &path) {
            let installed = env
                .registered
                .iter()
                .any(|r| r.location.as_deref().is_some_and(|l| is_within(&path, l)));
            if !installed {
                let name = ix.name(dir).to_owned();
                items.push(Item {
                    detail: String::new(),
                    size: ix.get(dir).size,
                    kind: Kind::Portable,
                    advice: judge(&path, env),
                    app: Some(Registered {
                        name: name.clone(),
                        location: Some(path.clone()),
                        size: ix.get(dir).size,
                        trusted: true,
                        icon: main_program(ix, dir)
                            .map(|n| path.join(n).to_string_lossy().into_owned()),
                        ..Default::default()
                    }),
                    name,
                    path: Some(path),
                });
            }
            continue;
        }
        for c in children {
            let e = ix.get(c);
            let child = path.join(ix.name(c));
            if e.is_dir() {
                if !skip_dir(ix, c, Some(&child), env) {
                    stack.push((c, child));
                }
                continue;
            }
            let ext = extension(ix.name(c)).unwrap_or("").to_ascii_lowercase();
            if !matches!(ext.as_str(), "exe" | "msi" | "msix" | "appx")
                || e.flags & (flag::HIDDEN | flag::SYSTEM) != 0
            {
                continue;
            }
            let installer = naming::subtype(e.category(), ix.name(c), e.size) == "安装包";
            let mut advice = judge(&child, env);
            if installer && advice.verdict == Verdict::Movable {
                advice.reason = "安装包，只在安装时用到".into();
                advice.tip = "软件已经装好的话也可以删除，需要时再重新下载。".into();
            }
            items.push(Item {
                name: ix.name(c).to_owned(),
                detail: String::new(),
                path: Some(child),
                size: e.size,
                kind: if installer {
                    Kind::Installer
                } else {
                    Kind::SingleFile
                },
                advice,
                app: None,
            });
        }
    }
    items.sort_by(|a, b| b.size.cmp(&a.size).then_with(|| a.name.cmp(&b.name)));
    items
}

/// 用户自己的文件夹，父文件夹在前。不含系统、软件、游戏、代码项目、聊天数据和隐藏的位置，
/// 这些地方的文件由各自的程序管理，不能当成个人文件来清理。
pub fn user_dirs(ix: &Index, env: &Environment) -> Vec<(Id, PathBuf)> {
    const MANAGED: &[&str] = &["steamapps", "xboxgames", "windowsapps", "perflogs"];
    let key = |p: &Path| {
        let text = p.to_string_lossy();
        text.trim_end_matches(['/', '\\']).to_lowercase()
    };
    let installs = env.registered.iter().filter_map(|r| r.location.as_deref());
    let installs: HashSet<String> = installs.map(key).collect();
    let shared = crate::platform::common_folders();
    let mut out = Vec::new();
    let mut stack: Vec<(Id, PathBuf)> = ix
        .roots()
        .iter()
        .map(|&r| (r, PathBuf::from(ix.name(r))))
        .collect();
    while let Some((dir, path)) = stack.pop() {
        let is_root = ix.get(dir).parent == NONE;
        let listed = ix.children(dir).map(|c| (ix.name(c), ix.get(c).is_dir()));
        // 从盘根逐层往下走，安装位置的上级都经过了，所以只需比较是否正好相同。
        let installed = installs.contains(&key(&path));
        if !is_root && (installed || app_folder(listed)) && !is_shared_folder(&shared, &path) {
            continue;
        }
        for c in ix.children(dir) {
            let managed = MANAGED.contains(&ix.name(c).to_ascii_lowercase().as_str());
            if ix.get(c).is_dir() && !managed {
                let child = path.join(ix.name(c));
                if !skip_dir(ix, c, Some(&child), env) {
                    stack.push((c, child));
                }
            }
        }
        out.push((dir, path));
    }
    out
}

/// 桌面、下载等公共文件夹里即使混有 dll 也不是一个软件。
fn is_shared_folder(shared: &[(&str, PathBuf)], path: &Path) -> bool {
    let same = |p: &PathBuf| crate::platform::same_path(p, path);
    shared.iter().any(|(_, p)| same(p))
}

/// 从快捷方式（.lnk）内容里取出目标路径。`ansi` 用来解码旧式的本地编码。
pub fn link_target(data: &[u8], ansi: impl Fn(&[u8]) -> String) -> Option<PathBuf> {
    let u16_at = |o: usize| Some(u16::from_le_bytes(data.get(o..o + 2)?.try_into().ok()?) as usize);
    let u32_at = |o: usize| Some(u32::from_le_bytes(data.get(o..o + 4)?.try_into().ok()?) as usize);
    if u32_at(0)? != 0x4C {
        return None;
    }
    let flags = u32_at(0x14)?;
    let mut p = 0x4C;
    if flags & 1 != 0 {
        p += 2 + u16_at(p)?;
    }
    if flags & 2 == 0 {
        return None;
    }
    let info = data.get(p..p.checked_add(u32_at(p)?)?)?;
    let field = |o: usize| Some(u32::from_le_bytes(info.get(o..o + 4)?.try_into().ok()?) as usize);
    // 只处理本地磁盘上的目标，网络位置没有 LocalBasePath。
    if field(8)? & 1 == 0 {
        return None;
    }
    let text = if field(4)? >= 0x24 {
        let units: Vec<u16> = info
            .get(field(0x1C)?..)?
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|&c| c != 0)
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        let raw = info.get(field(0x10)?..)?;
        ansi(&raw[..raw.iter().position(|&b| b == 0)?])
    };
    (!text.is_empty()).then(|| PathBuf::from(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> PathBuf {
        if cfg!(windows) {
            PathBuf::from(format!("C:{}", s.replace('/', "\\")))
        } else {
            s.into()
        }
    }

    fn env() -> Environment {
        Environment {
            registered: vec![Registered {
                name: "WPS Office".into(),
                location: Some(p("/Tools/WPS")),
                size: 5,
                ..Default::default()
            }],
            holders: vec![
                (p("/Apps/srv/agent.exe"), Holder::Service),
                (p("/Apps/tray/tray.exe"), Holder::Startup),
            ],
            shortcuts: vec![Shortcut {
                name: "画图工具".into(),
                target: p("/Apps/paint/paint.exe"),
                file: p("/Desktop/画图工具.lnk"),
            }],
            windows: Some(p("/Windows")),
            install_dirs: vec![p("/Program Files")],
            program_dirs: vec![p("/Program Files")],
        }
    }

    #[test]
    fn verdicts() {
        let env = env();
        for (path, want) in [
            ("/Windows/System32", Verdict::Fixed),
            ("/Program Files/7-Zip", Verdict::Fixed),
            ("/Tools/WPS", Verdict::Fixed),
            ("/Tools/WPS/bin", Verdict::Fixed),
            ("/Tools", Verdict::Fixed),
            ("/Apps/srv", Verdict::Fixed),
            ("/Apps/tray", Verdict::Careful),
            ("/Apps/paint", Verdict::Careful),
            ("/Games/steamapps/common/X", Verdict::Careful),
            ("/Apps/free", Verdict::Movable),
            ("/Program Files Backup/x", Verdict::Movable),
        ] {
            let a = judge(&p(path), &env);
            assert_eq!(a.verdict, want, "{path}: {a:?}");
            assert!(!a.reason.is_empty() && !a.tip.is_empty());
        }
    }

    #[test]
    fn surveys_the_index() {
        let mut ix = Index::new();
        let root = ix.add_root(if cfg!(windows) { "C:\\" } else { "/" });
        let mut add = |path: &str, size: u64| {
            let mut cur = root;
            let parts: Vec<&str> = path.split('/').collect();
            for (i, part) in parts.iter().enumerate() {
                let last = i + 1 == parts.len();
                cur = ix.find_child(cur, part).unwrap_or_else(|| {
                    let flags = if last { 0 } else { flag::DIR };
                    ix.add_children(
                        cur,
                        &[NewEntry {
                            name: (*part).into(),
                            size,
                            mtime: 1,
                            flags,
                        }],
                    )
                });
            }
        };
        add("Windows/System32/cmd.exe", 1);
        add("Program Files/7-Zip/7z.exe", 1);
        add("Tools/WPS/wps.exe", 100);
        add("Tools/WPS/wps.dll", 100);
        add("Apps/free/free.exe", 30);
        add("Apps/free/core.dll", 40);
        add("Apps/free/sub/helper.exe", 1);
        add("Files/WeChatSetup.exe", 20);
        add("Files/tiny.exe", 2);
        add("code/.git/config", 1);
        add("code/out/app.exe", 1);
        let items = survey(&ix, &env());
        let got: Vec<_> = items
            .iter()
            .map(|i| (i.name.as_str(), i.kind, i.advice.verdict, i.size))
            .collect();
        assert_eq!(
            got,
            [
                ("WPS Office", Kind::Installed, Verdict::Fixed, 200),
                ("free", Kind::Portable, Verdict::Movable, 71),
                ("WeChatSetup.exe", Kind::Installer, Verdict::Movable, 20),
                ("tiny.exe", Kind::SingleFile, Verdict::Movable, 2),
            ]
        );
    }

    #[test]
    fn reads_shortcut_targets() {
        let mut lnk = vec![0u8; 0x4C];
        lnk[0] = 0x4C;
        lnk[0x14] = 0b11;
        lnk.extend([4, 0, 9, 9, 9, 9]); // 占位的 IDList
        let path = b"D:\\Apps\\x.exe\0";
        let mut info = vec![0u8; 0x1C];
        info[4] = 0x1C;
        info[8] = 1;
        info[0x10] = 0x1C;
        info.extend(path);
        info[0] = info.len() as u8;
        lnk.extend(&info);
        let ansi = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        assert_eq!(
            link_target(&lnk, ansi),
            Some(PathBuf::from("D:\\Apps\\x.exe"))
        );
        for n in 0..lnk.len() {
            let _ = link_target(&lnk[..n], ansi);
        }
        assert_eq!(link_target(b"garbage", ansi), None);
    }
}
