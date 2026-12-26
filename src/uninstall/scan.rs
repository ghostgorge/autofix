//! 查找软件留下的东西。只读，不改动任何内容。

use super::names;
use super::system::{Hive, Key, RawValue, System};
use crate::category::{Category, extension};
use crate::platform::{self, is_reparse, is_within};
use crate::scan::Progress;
use crate::software::{Environment, Origin, Registered};
use chrono::NaiveDate;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Thing {
    Folder(PathBuf),
    /// 快捷方式。
    File(PathBuf),
    Key(Key),
    Value(Key, String),
    Service(String),
    Task(String),
}

impl Thing {
    pub fn kind(&self) -> &'static str {
        match self {
            Thing::Folder(_) => "文件夹",
            Thing::File(_) => "快捷方式",
            Thing::Key(_) | Thing::Value(..) => "注册表",
            Thing::Service(_) => "系统服务",
            Thing::Task(_) => "计划任务",
        }
    }

    pub fn path(&self) -> Option<&Path> {
        match self {
            Thing::Folder(p) | Thing::File(p) => Some(p),
            _ => None,
        }
    }
}

impl std::fmt::Display for Thing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Thing::Folder(p) | Thing::File(p) => write!(f, "{}", p.display()),
            Thing::Key(k) => write!(f, "{k}"),
            Thing::Value(k, name) => write!(f, "{k} → {name}"),
            Thing::Service(n) | Thing::Task(n) => write!(f, "{n}"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Leftover {
    pub thing: Thing,
    /// 为什么认为它属于这个软件。
    pub why: String,
    /// 有确凿证据，默认勾选。
    pub sure: bool,
    pub on: bool,
    pub size: u64,
    pub files: u64,
}

/// 一个软件和它留下的东西。
#[derive(Clone, Debug)]
pub struct Case {
    pub app: Registered,
    pub found: Vec<Leftover>,
}

impl Case {
    pub fn size_of(&self, thing: &Thing) -> u64 {
        let found = self.found.iter().find(|l| l.thing == *thing);
        found.map_or(0, |l| l.size)
    }
}

const CURRENT: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion";
const CURRENT_WOW: &str = r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion";
const FIREWALL: &str =
    r"SYSTEM\CurrentControlSet\Services\SharedAccess\Parameters\FirewallPolicy\FirewallRules";
pub const SERVICES: &str = r"SYSTEM\CurrentControlSet\Services";

/// `SOFTWARE` 下属于系统的项，不当成某个软件的设置。
const SYSTEM_KEYS: &[&str] = &[
    "classes",
    "clients",
    "microsoft",
    "odbc",
    "partner",
    "policies",
    "registeredapplications",
    "windows",
    "wow6432node",
];

/// 安装目录和数据目录里属于系统或多个软件共用的文件夹。
const SYSTEM_DIRS: &[&str] = &[
    "common files",
    "microsoft",
    "package cache",
    "packages",
    "programs",
    "temp",
    "windows",
    "windowsapps",
];

/// 系统自带的文件类型和协议，绝不删除。
const SYSTEM_CLASSES: &[&str] = &[
    "allfilesystemobjects",
    "applications",
    "batfile",
    "clsid",
    "cmdfile",
    "comfile",
    "directory",
    "drive",
    "exefile",
    "file",
    "folder",
    "ftp",
    "htmlfile",
    "http",
    "https",
    "interface",
    "lnkfile",
    "mailto",
    "typelib",
    "txtfile",
    "unknown",
];

/// 只有这些位置的注册表项才允许删除，其余一律拒绝。
pub fn removable(key: &Key) -> bool {
    let path = key.path.to_lowercase();
    let Some(path) = path.strip_prefix(r"software\") else {
        return false;
    };
    let path = path.strip_prefix(r"wow6432node\").unwrap_or(path);
    let parts: Vec<&str> = path.split('\\').collect();
    if parts.iter().any(|p| p.is_empty()) {
        return false;
    }
    match parts[..] {
        [
            "microsoft",
            "windows",
            "currentversion",
            "uninstall" | "app paths",
            _,
        ] => true,
        ["classes", _, "shell", _] | ["classes", "directory", "background", "shell", _] => true,
        ["classes", "applications", _] => true,
        ["classes", id] => !id.starts_with(['.', '*']) && !SYSTEM_CLASSES.contains(&id),
        [top] | [top, _] => !SYSTEM_KEYS.contains(&top),
        _ => false,
    }
}

fn starts_menu(path: &Path) -> bool {
    let mut names = path.iter().map(|c| c.to_string_lossy().to_lowercase());
    names.any(|n| n == "start menu") && names.next().is_some_and(|n| n == "programs")
}

/// 哪些文件夹可以当成这个软件的。
pub struct Rules<'a> {
    env: &'a Environment,
    /// 其他软件的位置。
    others: Vec<&'a Path>,
    /// 盘根、系统目录、个人文件夹等，它们和它们的上级都不能动。
    vital: Vec<PathBuf>,
}

/// 同一个软件的另一份登记：32 位和 64 位各登记一次，或者安装程序另外登记了一个隐藏的组件。
fn is_same(r: &Registered, app: &Registered) -> bool {
    match (&r.origin, &app.origin) {
        (Origin::Registry(a), Origin::Registry(b)) if a == b => return true,
        (Origin::Store(a), Origin::Store(b)) => return a == b,
        (Origin::Store(_), _) | (_, Origin::Store(_)) => return false,
        _ => {}
    }
    names::core(&r.name) == names::core(&app.name) && r.version == app.version
}

impl<'a> Rules<'a> {
    pub fn new(app: &Registered, env: &'a Environment) -> Rules<'a> {
        let rest = env.registered.iter().filter(|r| !is_same(r, app));
        let personal = platform::common_folders().into_iter().map(|p| p.1);
        let vital = env.windows.iter().chain(&env.install_dirs).cloned();
        let vital = vital
            .chain(personal)
            .chain(dirs::home_dir())
            .chain(std::env::current_exe().ok());
        Rules {
            others: rest.filter_map(|r| r.location.as_deref()).collect(),
            vital: vital.collect(),
            env,
        }
    }

    /// 这个文件夹可以整个移到回收站。
    pub fn allows(&self, path: &Path) -> bool {
        if !path.is_absolute() || path.parent().is_none() || path.iter().any(|c| c == "..") {
            return false;
        }
        let windows = self.env.windows.as_deref();
        if windows.is_some_and(|w| is_within(path, w)) || crate::chat::data_root(path).is_some() {
            return false;
        }
        let vital = self.vital.iter().map(PathBuf::as_path);
        let mut vital = vital.chain(self.others.iter().copied());
        !vital.any(|v| is_within(v, path)) && !self.is_shared(path)
    }

    /// 安装目录里各软件共用的文件夹，以及里面属于系统的部分。
    fn is_shared(&self, path: &Path) -> bool {
        self.env.install_dirs.iter().any(|d| {
            let Some(name) = is_within(path, d)
                .then(|| path.components().nth(d.components().count()))
                .flatten()
            else {
                return false;
            };
            let name = name.as_os_str().to_string_lossy().to_lowercase();
            let direct = path.parent().is_some_and(|p| platform::same_path(p, d));
            name == "windowsapps"
                || name == "package cache"
                || direct && SYSTEM_DIRS.contains(&name.as_str())
        }) || path.iter().any(|c| c.eq_ignore_ascii_case("Start Menu")) && !starts_menu(path)
    }

    /// 普通权限改不了的位置。
    pub fn is_locked_area(&self, path: &Path) -> bool {
        self.env.program_dirs.iter().any(|d| is_within(path, d))
    }

    /// 在软件安装目录、软件数据目录或开始菜单里面。
    pub fn is_app_area(&self, path: &Path) -> bool {
        self.env.install_dirs.iter().any(|d| is_within(path, d))
    }
}

/// 路径里没有任何一层是链接。
pub fn is_plain(path: &Path) -> bool {
    path.ancestors()
        .all(|d| fs::symlink_metadata(d).is_ok_and(|m| !is_reparse(&m)))
}

#[derive(Default)]
struct Measure {
    size: u64,
    files: u64,
    /// 安装之后才出现或改过的文档、照片、数据库等，很可能是用户自己的。
    precious: u64,
}

/// `path` 从所在的软件文件夹算起。
fn is_precious(path: &Path, size: u64) -> bool {
    /// 装着这些名字的文件夹里通常是用户的数据。
    const DATA: &[&str] = &[
        "backup",
        "backups",
        "data",
        "database",
        "databases",
        "db",
        "save",
        "saved",
        "savegames",
        "saves",
        "userdata",
        "users",
        "存档",
        "数据",
        "备份",
    ];
    const FILES: &[&str] = &[
        "accdb", "bak", "db", "heic", "jpeg", "jpg", "kdbx", "ldf", "mdb", "mdf", "ost", "psd",
        "pst", "sav", "sqlite", "sqlite3", "vdi", "vhd", "vhdx", "vmdk",
    ];
    const PLAIN: &[&str] = &[
        "chm", "csv", "htm", "html", "json", "log", "md", "rtf", "txt", "xml",
    ];
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let ext = extension(&name).unwrap_or("").to_lowercase();
    let in_data = || {
        let mut above = path.iter().rev().skip(1).take(4);
        above.any(|c| DATA.contains(&c.to_string_lossy().to_lowercase().as_str()))
    };
    match Category::of_name(&name) {
        Category::Document if !PLAIN.contains(&ext.as_str()) => true,
        Category::Video if size > 1_000_000 => true,
        _ => FILES.contains(&ext.as_str()) || (size > 0 && ext != "log" && in_data()),
    }
}

fn day(time: std::io::Result<std::time::SystemTime>) -> Option<NaiveDate> {
    let time = chrono::DateTime::<chrono::Local>::from(time.ok()?);
    Some(time.date_naive())
}

/// 软件自带的文档在安装时就有，不算用户的。自动更新常常会改写登记的安装日期，
/// 所以和文件夹的创建日期比较，以更早的为准。
fn measure(dir: &Path, installed: Option<NaiveDate>) -> Measure {
    let created = day(fs::metadata(dir).and_then(|m| m.created()));
    let since = [installed, created].into_iter().flatten().min();
    let mut out = Measure::default();
    let mut stack = vec![dir.to_owned()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(d).into_iter().flatten().flatten() {
            let Ok(m) = e.metadata() else { continue };
            if m.is_dir() && !is_reparse(&m) {
                stack.push(e.path());
            } else if m.is_file() {
                out.size += m.len();
                out.files += 1;
                let newer = |t| day(t).is_some_and(|t| since.is_none_or(|s| t > s));
                if newer(m.modified()) || newer(m.created()) {
                    let path = e.path();
                    let inside = path.strip_prefix(dir).unwrap_or(&path);
                    out.precious += u64::from(is_precious(inside, m.len()));
                }
            }
        }
    }
    out
}

struct Scan<'a> {
    sys: &'a dyn System,
    env: &'a Environment,
    rules: Rules<'a>,
    /// 用来比较的名称，不含和其他软件重名的。
    names: Vec<String>,
    maker: String,
    /// 可以当作证据的安装位置。
    base: Option<PathBuf>,
    /// 安装位置确实是这个软件专用的。
    owned: bool,
    installed: Option<NaiveDate>,
    out: Vec<Leftover>,
}

impl Scan<'_> {
    fn inside(&self, path: &Path) -> bool {
        self.base.as_deref().is_some_and(|b| is_within(path, b))
    }

    /// 命令行指向安装位置里的程序。
    fn runs(&self, command: &str) -> bool {
        platform::program_in(command).is_some_and(|p| self.inside(&p))
    }

    /// 一个注册表值是安装位置里的路径。
    fn points(&self, v: &RawValue) -> bool {
        v.text().is_some_and(|t| {
            let t = t.trim().trim_matches('"');
            self.inside(Path::new(t)) || self.runs(t)
        })
    }

    fn matches(&self, name: &str) -> bool {
        self.names.contains(&names::core(name))
    }

    fn is_maker(&self, name: &str) -> bool {
        !self.maker.is_empty() && names::core(name) == self.maker
    }

    fn add(&mut self, thing: Thing, why: &str, sure: bool) {
        let mut why = why.to_owned();
        let (mut sure, mut m) = (sure, Measure::default());
        match &thing {
            Thing::Folder(p) => {
                m = measure(p, self.installed);
                // 只是名字相同的本来就不勾选，原因也已经说明了。
                if m.precious > 0 && sure {
                    sure = false;
                    why = format!(
                        "{why}。里面有 {} 个安装之后才有的文档、照片或数据，先看一眼",
                        m.precious
                    );
                }
            }
            Thing::Key(k) if !removable(k) => return,
            _ => {}
        }
        // 已经列出的文件夹、注册表项，里面的不再重复列。
        if self.out.iter().any(|l| match (&l.thing, &thing) {
            (Thing::Folder(a), Thing::Folder(b)) => is_within(b, a),
            (Thing::Key(a), Thing::Key(b)) => b.is_within(a),
            (a, b) => a == b,
        }) {
            return;
        }
        self.out.push(Leftover {
            thing,
            why,
            sure,
            on: sure,
            size: m.size,
            files: m.files,
        });
    }

    fn folder(&mut self, path: PathBuf, why: &str, sure: bool) {
        if path.is_dir() && self.rules.allows(&path) && is_plain(&path) {
            self.add(Thing::Folder(path), why, sure);
        }
    }

    fn folders(&mut self) {
        if let Some(b) = self.base.clone() {
            let why = if self.owned {
                "安装位置"
            } else {
                "登记的安装位置，但文件夹名字对不上，里面可能还有别的东西"
            };
            self.folder(b, why, self.owned);
        }
        let own = self.env.install_dirs.iter().cloned();
        // 只给当前用户安装的软件在 AppData\Local\Programs 里。
        let programs = self.env.install_dirs.iter().map(|d| d.join("Programs"));
        for root in own.chain(programs) {
            for dir in subdirs(&root) {
                let name = dir.file_name().unwrap_or_default().to_string_lossy();
                if SYSTEM_DIRS.contains(&name.to_lowercase().as_str()) {
                    continue;
                }
                if self.matches(&name) {
                    self.folder(dir, "名字和它相同，可能是你的设置或存档", false);
                } else if self.is_maker(&name) {
                    for sub in subdirs(&dir) {
                        if self.matches(&sub.file_name().unwrap_or_default().to_string_lossy()) {
                            let why = "在同一厂商的文件夹里，可能是你的设置或存档";
                            self.folder(sub, why, false);
                        }
                    }
                }
            }
        }
    }

    fn shortcuts(&mut self) {
        for s in &self.env.shortcuts {
            if self.inside(&s.target) && s.file.is_file() && is_plain(&s.file) {
                self.add(Thing::File(s.file.clone()), "指向它的快捷方式", self.owned);
            }
        }
    }

    fn keys(&self, key: &Key) -> Vec<Key> {
        let names = self.sys.keys(key).unwrap_or_default();
        names.iter().map(|n| key.child(n)).collect()
    }

    fn values(&self, key: &Key) -> Vec<RawValue> {
        self.sys.values(key).unwrap_or_default()
    }

    /// 这一项的默认值是安装位置里的程序。
    fn launches(&self, key: &Key) -> bool {
        let main = self.sys.value(key, "").and_then(|v| v.text());
        main.is_some_and(|t| self.runs(&t))
    }

    /// 这一项或它的直接下级里，有值指向安装位置。
    fn mentions(&self, key: &Key) -> bool {
        let any = |k: &Key| self.values(k).iter().any(|v| self.points(v));
        any(key) || self.keys(key).iter().any(any)
    }

    fn settings(&mut self) {
        for (hive, path) in [
            (Hive::Machine, r"SOFTWARE"),
            (Hive::Machine, r"SOFTWARE\WOW6432Node"),
            (Hive::User, r"SOFTWARE"),
            (Hive::User, r"SOFTWARE\WOW6432Node"),
        ] {
            for key in self.keys(&Key::new(hive, path)) {
                if SYSTEM_KEYS.contains(&key.name().to_lowercase().as_str()) {
                    continue;
                }
                if self.matches(key.name()) {
                    let sure = self.owned && self.mentions(&key);
                    let why = if sure {
                        "它的设置，里面记着安装位置"
                    } else {
                        "名字和它相同，可能是它的设置"
                    };
                    self.add(Thing::Key(key), why, sure);
                } else if self.is_maker(key.name()) {
                    for sub in self.keys(&key) {
                        if self.matches(sub.name()) {
                            self.add(Thing::Key(sub), "它的设置，在同一厂商名下", true);
                        }
                    }
                }
            }
        }
    }

    /// 系统里登记了安装位置的地方。
    fn registrations(&mut self) {
        let sure = self.owned;
        for (hive, at) in [
            (Hive::Machine, CURRENT),
            (Hive::Machine, CURRENT_WOW),
            (Hive::User, CURRENT),
        ] {
            for key in self.keys(&Key::new(hive, format!(r"{at}\App Paths"))) {
                // 64 位系统里这一项由 32 位和 64 位共用，两处看到的是同一份。
                let twin = Key::new(hive, format!(r"{CURRENT}\App Paths")).child(key.name());
                if at == CURRENT_WOW && self.sys.exists(&twin) {
                    continue;
                }
                if self.launches(&key) {
                    self.add(Thing::Key(key), "程序位置登记", sure);
                }
            }
            for run in ["Run", "RunOnce"] {
                let key = Key::new(hive, format!(r"{at}\{run}"));
                for v in self.values(&key) {
                    if v.text().is_some_and(|t| self.runs(&t)) {
                        self.add(Thing::Value(key.clone(), v.name), "开机自动启动", sure);
                    }
                }
            }
        }
        for hive in [Hive::Machine, Hive::User] {
            self.classes(&Key::new(hive, r"SOFTWARE\Classes"), sure);
        }
        let firewall = Key::new(Hive::Machine, FIREWALL);
        for v in self.values(&firewall) {
            let Some(rule) = v.raw_text() else { continue };
            let app = rule.split('|').find_map(|p| p.strip_prefix("App="));
            if app.is_some_and(|a| self.inside(Path::new(&platform::expand(a)))) {
                self.add(Thing::Value(firewall.clone(), v.name), "防火墙规则", sure);
            }
        }
        for key in self.keys(&Key::new(Hive::Machine, SERVICES)) {
            let image = self.sys.value(&key, "ImagePath").and_then(|v| v.text());
            if image.is_some_and(|t| self.runs(&t)) {
                self.add(
                    Thing::Service(key.name().to_owned()),
                    "它安装的后台服务",
                    sure,
                );
            }
        }
        for t in self.sys.tasks() {
            if self.runs(&t.command) {
                self.add(Thing::Task(t.name), "它创建的计划任务", sure);
            }
        }
    }

    /// 右键菜单和文件关联。
    fn classes(&mut self, classes: &Key, sure: bool) {
        for class in [
            "*",
            "AllFilesystemObjects",
            "Directory",
            r"Directory\Background",
            "Drive",
            "Folder",
        ] {
            for key in self.keys(&classes.child(class).child("shell")) {
                if self.launches(&key.child("command")) {
                    self.add(Thing::Key(key), "右键菜单", sure);
                }
            }
        }
        const OPEN: &str = r"shell\open\command";
        for key in self.keys(&classes.child("Applications")) {
            if self.launches(&key.child(OPEN)) {
                self.add(Thing::Key(key), "“打开方式”里的登记", sure);
            }
        }
        for key in self.keys(classes) {
            let id = key.name().split('.').next().unwrap_or("");
            // 名字和打开它的程序都对得上，才是它自己的文件类型。
            if self.matches(id) && self.launches(&key.child(OPEN)) {
                self.add(Thing::Key(key), "文件关联", sure);
            }
        }
    }
}

fn subdirs(dir: &Path) -> Vec<PathBuf> {
    let list = fs::read_dir(dir).into_iter().flatten().flatten();
    list.filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect()
}

/// 登记的位置是“Foo\bin”时，整个 Foo 才是它的文件夹。“Foo\17”这样的版本号不往上找，
/// 旁边可能是另一个版本，或者用户的数据。
fn whole_folder(location: PathBuf, known: &[String]) -> PathBuf {
    let own = names::folder_core(&location);
    let part = names::is_generic(&own) && !names::is_version(&own);
    match location.parent() {
        Some(p) if part && known.contains(&names::folder_core(p)) => p.to_owned(),
        _ => location,
    }
}

/// 找出一个软件留下的东西。`env` 应当是卸载之后重新收集的。
fn leftovers(app: &Registered, env: &Environment, sys: &dyn System) -> Vec<Leftover> {
    let rules = Rules::new(app, env);
    let (mine, rest): (Vec<&Registered>, Vec<_>) =
        env.registered.iter().partition(|r| is_same(r, app));
    let taken: HashSet<String> = rest
        .iter()
        .flat_map(|r| {
            let folder = r.location.as_deref().map(names::folder_core);
            names::of(r).into_iter().chain(folder)
        })
        .collect();
    let known = names::of(app);
    let maker = names::publisher(&app.publisher);
    let programs = |p: &Path| env.program_dirs.iter().any(|d| is_within(p, d));
    let base = app
        .location
        .clone()
        // 当前用户的登记项任何程序都能改写，不能凭它动公用的安装目录。
        .filter(|l| app.trusted || !programs(l))
        .map(|l| whole_folder(l, &known))
        .filter(|l| rules.allows(l));
    let owned = base.as_deref().is_some_and(|l| {
        let own = names::folder_core(l);
        let above = l.parent().map(names::folder_core).unwrap_or_default();
        let alike = |n: &String| own.len() > 3 && (n.contains(&own) || own.contains(n.as_str()));
        app.origin == Origin::Folder
            || known.contains(&own)
            // “Foo\17”
            || names::is_version(&own) && known.contains(&above)
            || own != maker
                && !names::is_generic(&own)
                // `D:\Games` 这样的公用文件夹不算。安装目录里的每个文件夹都是某个软件专用的。
                && (programs(l) || above == maker || known.contains(&above) || known.iter().any(alike))
    });
    let mut names = known;
    if owned && let Some(b) = &base {
        names.push(names::folder_core(b));
    }
    names.retain(|n| !names::is_generic(n) && !taken.contains(n));
    let mut s = Scan {
        sys,
        env,
        rules,
        names,
        maker,
        base,
        owned,
        installed: app.installed,
        out: Vec::new(),
    };
    let own = std::iter::once(app).chain(mine);
    for key in own.filter_map(|r| r.key()) {
        if sys.exists(key) {
            s.add(Thing::Key(key.clone()), "“已安装的应用”里的登记", true);
        }
    }
    s.folders();
    s.shortcuts();
    s.registrations();
    s.settings();
    s.out.sort_by_key(|l| !l.sure);
    s.out
}

/// 逐个查找。几个软件共用的东西只列一次。
pub fn scan(
    apps: Vec<Registered>,
    env: &Environment,
    sys: &dyn System,
    progress: &Progress,
) -> Vec<Case> {
    let mut out: Vec<Case> = Vec::new();
    for app in apps {
        if progress.cancel.load(Relaxed) {
            break;
        }
        let mut found = leftovers(&app, env, sys);
        let listed = |t: &Thing| out.iter().flat_map(|c| &c.found).any(|l| l.thing == *t);
        found.retain(|l| !listed(&l.thing));
        out.push(Case { app, found });
        progress.items.fetch_add(1, Relaxed);
    }
    out
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::system::fake::Fake;
    use super::super::system::{EXPAND_SZ, Scheduled};
    use super::*;
    use crate::software::Shortcut;
    use std::cell::Cell;

    /// 一台假的电脑：临时文件夹加上假的注册表。
    pub struct Pc {
        pub dir: tempfile::TempDir,
        pub sys: Fake,
        pub env: Environment,
        next: Cell<u32>,
    }

    impl Pc {
        pub fn new() -> Pc {
            let dir = tempfile::tempdir().unwrap();
            // Windows 的临时文件夹可能是短文件名，macOS 的带链接。
            let base = platform::real_path(dir.path()).unwrap();
            let at = |n: &str| {
                let p = base.join(n);
                fs::create_dir_all(&p).unwrap();
                p
            };
            let env = Environment {
                windows: Some(at("Windows")),
                install_dirs: vec![
                    at("Program Files"),
                    at("ProgramData"),
                    at("Roaming"),
                    at("Local"),
                ],
                program_dirs: vec![at("Program Files")],
                ..Default::default()
            };
            Pc {
                dir,
                sys: Fake::default(),
                env,
                next: Cell::new(1),
            }
        }

        pub fn at(&self, path: &str) -> PathBuf {
            platform::real_path(self.dir.path()).unwrap().join(path)
        }

        pub fn file(&self, path: &str) -> PathBuf {
            let p = self.at(path);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, "12345").unwrap();
            p
        }

        pub fn app(&mut self, name: &str, publisher: &str, location: &str) -> Registered {
            let n = self.next.replace(self.next.get() + 1);
            let key = Key::new(Hive::Machine, format!(r"{CURRENT}\Uninstall\{{{n}}}"));
            self.sys.put(&key, vec![RawValue::sz("DisplayName", name)]);
            let app = Registered {
                name: name.into(),
                publisher: publisher.into(),
                location: (!location.is_empty()).then(|| self.at(location)),
                trusted: true,
                origin: Origin::Registry(key),
                ..Default::default()
            };
            self.env.registered.push(app.clone());
            app
        }

        /// 查找残留，每项一行：`* 种类 位置`，星号表示默认勾选。
        pub fn scan(&self, app: &Registered) -> Vec<String> {
            let base = self.at("").to_string_lossy().into_owned();
            let line = |l: Leftover| {
                let mark = if l.sure { '*' } else { ' ' };
                let at = l.thing.to_string().replace(&base, "").replace('\\', "/");
                format!(
                    "{mark} {} {}",
                    l.thing.kind(),
                    at.replace("HKEY_", "").replace("SOFTWARE/", "")
                )
            };
            let mut out: Vec<_> = leftovers(app, &self.env, &self.sys)
                .into_iter()
                .map(line)
                .collect();
            out.sort();
            out
        }
    }

    const UN: &str = "Microsoft/Windows/CurrentVersion/Uninstall";

    #[test]
    fn finds_what_belongs_to_it() {
        let mut pc = Pc::new();
        let app = pc.app(
            "Foo Player 2.1 (x64)",
            "Acme Inc.",
            "Program Files/Acme/Foo Player",
        );
        let exe = pc.file("Program Files/Acme/Foo Player/foo.exe");
        let exe = exe.display();
        pc.file("Program Files/Acme/Bar/bar.exe");
        pc.file("Roaming/Foo Player/config.json");
        pc.file("Local/Acme/fooplayer/cache.bin");
        pc.file("Local/Acme/Other/x");
        pc.file("Local/Programs/Foo Player/x");
        pc.file("Roaming/Foo Player Pro/x");
        let link = pc.file("Roaming/Start Menu/Programs/Foo.lnk");
        let link = |target: PathBuf| Shortcut {
            name: "Foo".into(),
            target,
            file: link.clone(),
        };
        pc.env.shortcuts = vec![link(pc.at("Program Files/Acme/Foo Player/foo.exe"))];
        let key = |h, p: &str| Key::new(h, format!(r"SOFTWARE\{p}"));
        let put = |k: Key, name: &str, text: &str| pc.sys.put(&k, vec![RawValue::sz(name, text)]);
        put(key(Hive::User, r"Acme\Foo Player"), "x", "1");
        put(key(Hive::User, r"Acme\Bar"), "x", "1");
        put(key(Hive::User, "Foo Player"), "x", "1");
        put(
            key(Hive::Machine, r"WOW6432Node\FooPlayer"),
            "Dir",
            &exe.to_string(),
        );
        let current = r"Microsoft\Windows\CurrentVersion";
        put(
            key(Hive::Machine, &format!(r"{current}\App Paths\foo.exe")),
            "",
            &exe.to_string(),
        );
        put(
            key(Hive::Machine, &format!(r"{current}\App Paths\bar.exe")),
            "",
            "/bar.exe",
        );
        let run = vec![
            RawValue::sz("Foo", &format!("\"{exe}\" -min")),
            RawValue::sz("Bar", "\"/other/bar.exe\""),
        ];
        pc.sys
            .put(&key(Hive::User, &format!(r"{current}\Run")), run);
        put(
            key(Hive::Machine, r"Classes\*\shell\PlayFoo\command"),
            "",
            &format!("\"{exe}\" \"%1\""),
        );
        put(
            key(Hive::Machine, r"Classes\FooPlayer.mp3\shell\open\command"),
            "",
            &format!("\"{exe}\" \"%1\""),
        );
        // 名字对不上的文件类型只是借它打开，不能删。
        put(
            key(Hive::Machine, r"Classes\http\shell\open\command"),
            "",
            &format!("\"{exe}\" \"%1\""),
        );
        put(
            key(
                Hive::User,
                r"Classes\Applications\foo.exe\shell\open\command",
            ),
            "",
            &format!("\"{exe}\" \"%1\""),
        );
        let services = Key::new(Hive::Machine, SERVICES);
        let image = |t: &str| RawValue {
            kind: EXPAND_SZ,
            ..RawValue::sz("ImagePath", t)
        };
        pc.sys.put(
            &services.child("FooSvc"),
            vec![image(&format!("\"{exe}\" -svc"))],
        );
        pc.sys
            .put(&services.child("Other"), vec![image("/x/other.exe")]);
        let firewall = Key::new(Hive::Machine, FIREWALL);
        let rules = [("a", exe.to_string()), ("b", "/x.exe".into())];
        let rules =
            rules.map(|(n, p)| RawValue::sz(n, &format!("v2.10|Action=Allow|App={p}|Name=x|")));
        pc.sys.put(&firewall, rules.to_vec());
        *pc.sys.tasks.lock() = vec![
            Scheduled {
                name: r"\Foo".into(),
                command: exe.to_string(),
                ..Default::default()
            },
            Scheduled {
                name: r"\Bar".into(),
                command: "/x.exe".into(),
                ..Default::default()
            },
        ];
        let got = pc.scan(&app);
        let firewall = FIREWALL.replace('\\', "/");
        let mut want = [
            "* 文件夹 Program Files/Acme/Foo Player".to_owned(),
            "* 快捷方式 Roaming/Start Menu/Programs/Foo.lnk".into(),
            "* 注册表 CURRENT_USER/Acme/Foo Player".into(),
            "* 注册表 CURRENT_USER/Classes/Applications/foo.exe".into(),
            "* 注册表 CURRENT_USER/Microsoft/Windows/CurrentVersion/Run → Foo".into(),
            "* 注册表 LOCAL_MACHINE/Classes/*/shell/PlayFoo".into(),
            "* 注册表 LOCAL_MACHINE/Classes/FooPlayer.mp3".into(),
            "* 注册表 LOCAL_MACHINE/Microsoft/Windows/CurrentVersion/App Paths/foo.exe".into(),
            format!("* 注册表 LOCAL_MACHINE/{UN}/{{1}}"),
            "* 注册表 LOCAL_MACHINE/WOW6432Node/FooPlayer".into(),
            format!("* 注册表 LOCAL_MACHINE/{firewall} → a"),
            "* 系统服务 FooSvc".into(),
            "* 计划任务 /Foo".into(),
            "  文件夹 Local/Acme/fooplayer".into(),
            "  文件夹 Local/Programs/Foo Player".into(),
            "  文件夹 Roaming/Foo Player".into(),
            "  注册表 CURRENT_USER/Foo Player".into(),
        ];
        want.sort();
        assert_eq!(got, want);
    }

    #[test]
    fn leaves_other_software_alone() {
        let mut pc = Pc::new();
        // 登记的位置是厂商共用的文件夹，里面还有别的软件。
        let suite = pc.app("Acme Suite", "Acme", "Program Files/Acme");
        pc.app("Acme Bar", "Acme", "Program Files/Acme/Bar");
        pc.file("Program Files/Acme/Bar/bar.exe");
        assert_eq!(
            pc.scan(&suite),
            [format!("* 注册表 LOCAL_MACHINE/{UN}/{{1}}")]
        );
        // 同名的另一个软件还在用这个数据文件夹。
        let old = pc.app("Zed 1.0", "", "Program Files/Zed1");
        pc.app("Zed 2.0", "", "Program Files/Zed2").version = "2.0".into();
        pc.env.registered.last_mut().unwrap().version = "2.0".into();
        pc.file("Roaming/Zed/settings.json");
        pc.sys.put(&Key::new(Hive::User, r"SOFTWARE\Zed"), vec![]);
        assert_eq!(
            pc.scan(&old),
            [format!("* 注册表 LOCAL_MACHINE/{UN}/{{3}}")]
        );
    }

    #[test]
    fn never_touches_shared_or_system_folders() {
        let mut pc = Pc::new();
        pc.file("Windows/System32/x.exe");
        pc.file("Program Files/Common Files/x.dll");
        pc.file("Local/Microsoft/Windows/x");
        pc.file("Games/a.exe");
        pc.file("Games/other/b.exe");
        for (name, publisher, location) in [
            ("Windows", "Microsoft", "Windows"),
            ("Windows", "Microsoft", "Windows/System32"),
            ("Program Files", "", "Program Files"),
            ("Common Files", "Common Files", "Program Files/Common Files"),
            ("Microsoft Foo", "Microsoft Corporation", "Local/Microsoft"),
            ("Everything", "", ""),
            ("Disk", "", "Games/.."),
        ] {
            let app = pc.app(name, publisher, location);
            let n = pc.next.get() - 1;
            assert_eq!(
                pc.scan(&app),
                [format!("* 注册表 LOCAL_MACHINE/{UN}/{{{n}}}")],
                "{name}"
            );
            pc.env.registered.clear();
        }
        // 装在公用文件夹里：列出来，但不勾选，由用户判断。
        let app = pc.app("Foo", "", "Games");
        assert!(pc.scan(&app).contains(&"  文件夹 Games".to_owned()));
    }

    #[test]
    fn user_entries_are_not_trusted_with_shared_places() {
        let mut pc = Pc::new();
        pc.file("Program Files/Foo App/x.exe");
        let mut app = pc.app("Bar", "", "Program Files/Foo App");
        app.trusted = false;
        assert_eq!(
            pc.scan(&app),
            [format!("* 注册表 LOCAL_MACHINE/{UN}/{{1}}")]
        );
    }

    #[test]
    fn user_data_is_left_for_the_user_to_decide() {
        let sure = |file: &str, installed: Option<&str>| {
            let mut pc = Pc::new();
            let mut app = pc.app("Foo App", "", "Program Files/Foo App");
            app.installed = installed.map(|d| d.parse().unwrap());
            pc.file("Program Files/Foo App/x.exe");
            pc.file(&format!("Program Files/Foo App/{file}"));
            let got = pc.scan(&app);
            got.contains(&"* 文件夹 Program Files/Foo App".to_owned())
        };
        let old = Some("2020-01-01");
        assert!(sure("readme.txt", old) && sure("doc/index.html", old));
        assert!(!sure("我的合同.docx", old));
        assert!(!sure("17/data/base/1249", old));
        assert!(!sure("saves/slot1.bin", old) && !sure("x.sqlite", old));
        // 和软件同一天出现的，是它自带的。
        assert!(sure("手册.pdf", None) && sure("data/pack.bin", None));
    }

    #[test]
    fn updates_do_not_hide_user_data() {
        let mut pc = Pc::new();
        let mut app = pc.app("Foo App", "", "Program Files/Foo App");
        pc.file("Program Files/Foo App/x.exe");
        let doc = pc.file("Program Files/Foo App/我的合同.docx");
        // 文件夹是今天创建的，文档在三天后修改，之后软件更新又改写了登记的安装日期。
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(3 * 86_400);
        let doc = fs::File::options().write(true).open(doc).unwrap();
        doc.set_modified(later).unwrap();
        app.installed = Some("2999-01-01".parse().unwrap());
        let got = pc.scan(&app);
        assert!(
            got.contains(&"  文件夹 Program Files/Foo App".to_owned()),
            "{got:?}"
        );
    }

    #[test]
    fn version_folders_are_not_widened() {
        let mut pc = Pc::new();
        let app = pc.app("Foo App 17", "", "Program Files/Foo App/17");
        pc.file("Program Files/Foo App/17/x.exe");
        pc.file("Program Files/Foo App/16/x.exe");
        let got = pc.scan(&app);
        assert!(
            got.contains(&"* 文件夹 Program Files/Foo App/17".to_owned()),
            "{got:?}"
        );
    }

    #[test]
    fn whole_program_folder_and_duplicate_entries() {
        let mut pc = Pc::new();
        let app = pc.app("Foo App", "", "Program Files/Foo App/bin");
        // 安装程序另外登记的隐藏组件，和它是同一个软件。
        pc.app("Foo App", "", "Program Files/Foo App/bin");
        pc.env.registered.last_mut().unwrap().hidden = true;
        pc.file("Program Files/Foo App/bin/x.exe");
        let got = pc.scan(&app);
        assert!(
            got.contains(&"* 文件夹 Program Files/Foo App".to_owned()),
            "{got:?}"
        );
        assert_eq!(got.len(), 3, "{got:?}");
    }

    #[test]
    fn portable_software() {
        let pc = Pc::new();
        pc.file("Tools/snip/snip.exe");
        pc.file("Roaming/snip/s.ini");
        let app = Registered {
            name: "snip".into(),
            location: Some(pc.at("Tools/snip")),
            trusted: true,
            ..Default::default()
        };
        assert_eq!(
            pc.scan(&app),
            ["  文件夹 Roaming/snip", "* 文件夹 Tools/snip"]
        );
    }

    #[test]
    #[cfg(unix)]
    fn links_are_not_followed() {
        let mut pc = Pc::new();
        pc.file("Precious/x");
        std::os::unix::fs::symlink(pc.at("Precious"), pc.at("Program Files/Foo App")).unwrap();
        let app = pc.app("Foo App", "", "Program Files/Foo App");
        assert_eq!(
            pc.scan(&app),
            [format!("* 注册表 LOCAL_MACHINE/{UN}/{{1}}")]
        );
    }

    #[test]
    fn only_known_registry_places_can_be_removed() {
        for good in [
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\{1}",
            r"software\wow6432node\microsoft\windows\currentversion\app paths\a.exe",
            r"SOFTWARE\Foo",
            r"SOFTWARE\Acme\Foo",
            r"SOFTWARE\WOW6432Node\Acme\Foo",
            r"SOFTWARE\Classes\*\shell\Foo",
            r"SOFTWARE\Classes\Directory\Background\shell\Foo",
            r"SOFTWARE\Classes\Foo.mp3",
            r"SOFTWARE\Classes\Applications\foo.exe",
        ] {
            assert!(removable(&Key::new(Hive::Machine, good)), "{good}");
        }
        for bad in [
            "",
            "SOFTWARE",
            r"SOFTWARE\",
            r"SOFTWARE\Microsoft",
            r"SOFTWARE\Microsoft\Windows",
            r"SOFTWARE\WOW6432Node",
            r"SOFTWARE\WOW6432Node\Microsoft",
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall",
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\",
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\Run",
            r"SOFTWARE\Classes",
            r"SOFTWARE\Classes\*",
            r"SOFTWARE\Classes\.mp3",
            r"SOFTWARE\Classes\CLSID",
            r"SOFTWARE\Classes\Directory",
            r"SOFTWARE\Classes\Directory\shell",
            r"SOFTWARE\Classes\Applications",
            r"SOFTWARE\Classes\exefile",
            r"SOFTWARE\Policies\Foo",
            r"SOFTWARE\Acme\Foo\Deep",
            r"SYSTEM\CurrentControlSet\Services\Foo",
        ] {
            assert!(!removable(&Key::new(Hive::Machine, bad)), "{bad}");
        }
    }
}
