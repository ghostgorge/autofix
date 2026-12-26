//! 开机启动项：列出来，停用，再恢复。
//!
//! 停用用的是 Windows 自己的开关（和任务管理器的“启动应用”是同一份记录），登记信息原样保留，
//! 所以随时可以恢复，在任务管理器里也能看到同样的状态。

use crate::config;
use crate::platform::{self, About};
use crate::software::{Environment, Origin};
use crate::uninstall::system::{BINARY, Hive, Key, RawValue, START_AUTO, START_MANUAL, System};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const RUN: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Run";
const RUN32: &str = r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Run";
const APPROVED: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved";
const SERVICES: &str = r"SYSTEM\CurrentControlSet\Services";
const STORE: &str = r"SOFTWARE\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppModel\SystemAppData";

/// 在哪里登记的，也决定了怎样停用。
#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    /// 注册表的 Run 项。
    Run(Key, String),
    /// “启动”文件夹里的快捷方式或脚本。
    Folder(Hive, PathBuf),
    Task(String),
    Service {
        name: String,
        delayed: bool,
    },
    /// 商店应用。
    Store(Key),
}

impl Source {
    pub fn label(&self) -> &'static str {
        match self {
            Source::Run(..) => "注册表",
            Source::Folder(..) => "启动文件夹",
            Source::Task(_) => "计划任务",
            Source::Service { .. } => "后台服务",
            Source::Store(_) => "商店应用",
        }
    }

    /// 影响这台电脑上的所有用户，要管理员权限才能改。
    pub fn needs_admin(&self) -> bool {
        match self {
            Source::Run(k, _) => k.hive == Hive::Machine,
            Source::Folder(hive, _) => *hive == Hive::Machine,
            Source::Task(_) | Source::Service { .. } => true,
            Source::Store(_) => false,
        }
    }

    /// 记录是否停用的位置，和任务管理器相同。
    fn switch(&self) -> Option<(Key, String)> {
        let at = |hive, kind| Key::new(hive, format!(r"{APPROVED}\{kind}"));
        match self {
            Source::Run(k, value) => {
                let kind = if k.path == RUN32 { "Run32" } else { "Run" };
                Some((at(k.hive, kind), value.clone()))
            }
            Source::Folder(hive, file) => {
                let name = file.file_name()?.to_string_lossy().into_owned();
                Some((at(*hive, "StartupFolder"), name))
            }
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Advice {
    /// 要运行的程序已经不在了。
    Broken,
    Optional,
    Keep,
}

impl Advice {
    pub fn label(self) -> &'static str {
        match self {
            Advice::Broken => "已失效",
            Advice::Optional => "可以停用",
            Advice::Keep => "建议保留",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub publisher: String,
    pub source: Source,
    /// 完整的命令，商店应用没有。
    pub command: String,
    pub program: Option<PathBuf>,
    pub enabled: bool,
    pub advice: Advice,
    pub why: &'static str,
}

/// 读取启动项需要的环境，测试时可以换成假的。
pub struct Machine<'a> {
    pub sys: &'a dyn System,
    pub env: &'a Environment,
    /// 当前用户和所有用户的“启动”文件夹。
    pub folders: Vec<(Hive, PathBuf)>,
    pub about: &'a dyn Fn(&Path) -> Option<About>,
    /// 停用过的服务原来是怎样启动的。
    pub record: PathBuf,
}

/// 被 autofix 停用的服务，恢复时需要知道原来的方式。
#[derive(Default, Serialize, Deserialize)]
struct Record {
    /// 名称 → 原来是否为“自动（延迟启动）”。
    services: BTreeMap<String, bool>,
}

pub fn folders() -> Vec<(Hive, PathBuf)> {
    let at = |hive, var| {
        let base = PathBuf::from(std::env::var_os(var)?);
        let dir = base.join(r"Microsoft\Windows\Start Menu\Programs\Startup");
        base.is_absolute().then_some((hive, dir))
    };
    let both = [at(Hive::User, "APPDATA"), at(Hive::Machine, "ProgramData")];
    both.into_iter().flatten().collect()
}

pub fn record_file() -> PathBuf {
    let dir = config::data_dir().unwrap_or_else(std::env::temp_dir);
    dir.join("startup.json")
}

/// 系统自带、替别人运行脚本或 DLL 的程序，它的发布者说明不了问题。
const HOSTS: &[&str] = &[
    "rundll32.exe",
    "cmd.exe",
    "powershell.exe",
    "pwsh.exe",
    "wscript.exe",
    "cscript.exe",
    "mshta.exe",
    "regsvr32.exe",
];

const SECURITY: &str = "安全软件，停用后电脑会失去实时保护";
const HARDWARE: &str = "硬件或输入法需要它，停用后部分功能会失灵";
const UPDATER: &str = "只负责检查更新，停用后打开软件时一般仍会自己检查";
const CLOUD: &str = "停用后开机时不会自动同步文件，打开它才会开始";
const CHAT: &str = "停用后开机时不会自动登录，需要时手动打开就行";
const GAMES: &str = "玩游戏时再打开就行";

/// 名称、发布者或程序文件名里出现这些词时给出的建议，先命中的生效。
const KNOWN: &[(&[&str], Advice, &str)] = &[
    (
        &[
            "securityhealth",
            "defender",
            "360safe",
            "360tray",
            "360安全",
            "360杀毒",
            "360sd",
            "zhudongfangyu",
            "huorong",
            "火绒",
            "hipstray",
            "wsctrl",
            "电脑管家",
            "qqpcmgr",
            "qqpctray",
            "qqpcrtp",
            "金山毒霸",
            "kxetray",
            "kaspersky",
            "卡巴斯基",
            "mcafee",
            "norton",
            "symantec",
            "avast",
            "avg",
            "avira",
            "eset",
            "bitdefender",
            "malwarebytes",
            "sophos",
            "trend micro",
            "crowdstrike",
        ],
        Advice::Keep,
        SECURITY,
    ),
    (
        &["update", "updater", "updates", "upgrade", "更新", "升级"],
        Advice::Optional,
        UPDATER,
    ),
    (
        &[
            "realtek",
            "synaptics",
            "elan",
            "intel",
            "nvidia",
            "amd",
            "advanced micro devices",
            "conexant",
            "dolby",
            "waves",
            "touchpad",
            "bluetooth",
            "蓝牙",
            "触控板",
            "wacom",
            "logitech",
            "logi",
            "输入法",
            "拼音",
            "五笔",
            "sogou",
            "搜狗",
            "ctfmon",
            "imetool",
        ],
        Advice::Keep,
        HARDWARE,
    ),
    (
        &[
            "onedrive",
            "dropbox",
            "google drive",
            "googledrivefs",
            "icloud",
            "网盘",
            "云盘",
            "坚果云",
            "nutstore",
            "synology",
            "nextcloud",
        ],
        Advice::Optional,
        CLOUD,
    ),
    (
        &[
            "wechat",
            "weixin",
            "微信",
            "wxwork",
            "tencent qq",
            "qq",
            "tim",
            "dingtalk",
            "钉钉",
            "feishu",
            "lark",
            "飞书",
            "teams",
            "msteams",
            "slack",
            "discord",
            "telegram",
            "whatsapp",
            "skype",
            "zoom",
        ],
        Advice::Optional,
        CHAT,
    ),
    (
        &[
            "steam",
            "epic games",
            "epicgameslauncher",
            "battle.net",
            "ubisoft",
            "ea desktop",
            "eadesktop",
            "gog",
            "wegame",
            "riot",
            "xbox",
        ],
        Advice::Optional,
        GAMES,
    ),
];

/// 按词查找：英文前后不能还连着字母数字，避免 “x360” 当成 “360”、“team” 当成 “tea”。
fn mentions(text: &str, word: &str) -> bool {
    if !word.is_ascii() {
        return text.contains(word);
    }
    let joined = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric());
    text.match_indices(word).any(|(i, _)| {
        !joined(text[..i].chars().next_back()) && !joined(text[i + word.len()..].chars().next())
    })
}

fn advise(e: &Entry, about: Option<&About>, host: bool) -> (Advice, &'static str) {
    if let Some(p) = &e.program
        // 不在的可能只是没插的移动硬盘。
        && !p.exists()
        && p.ancestors().last().is_some_and(Path::exists)
    {
        return (Advice::Broken, "要运行的程序已经不在了，停用没有影响");
    }
    let file = e.program.as_ref().and_then(|p| p.file_stem());
    let file = file.map(|f| f.to_string_lossy()).unwrap_or_default();
    let id = match &e.source {
        Source::Run(_, name) | Source::Task(name) | Source::Service { name, .. } => name,
        Source::Folder(..) | Source::Store(_) => "",
    };
    let description = about.map_or("", |a| &a.description);
    // “CamelCase” 拆成词，GoogleUpdateTask 里才认得出 Update。
    let words = |s: &str| {
        let mut out = String::new();
        let mut before = ' ';
        for c in s.chars() {
            if c.is_uppercase() && before.is_lowercase() {
                out.push(' ');
            }
            out.push(if c == '_' { ' ' } else { c });
            before = c;
        }
        out
    };
    let plain = format!("{}\n{file}\n{id}\n{description}\n{}", e.name, e.publisher);
    let text = format!("{plain}\n{}", words(&plain)).to_lowercase();
    if let Some((_, advice, why)) = KNOWN
        .iter()
        .find(|(keys, ..)| keys.iter().any(|k| mentions(&text, k)))
    {
        return (*advice, why);
    }
    let why = if host {
        "借助系统工具运行脚本，不认识的话建议停用"
    } else if matches!(e.source, Source::Service { .. }) {
        "软件的后台服务。停用后不再随开机运行，软件需要时仍可以启动它"
    } else {
        "停用后不影响使用，需要时手动打开就行"
    };
    (Advice::Optional, why)
}

fn load(record: &Path) -> Record {
    let data = fs::read(record).ok();
    data.and_then(|d| serde_json::from_slice(&d).ok())
        .unwrap_or_default()
}

impl Machine<'_> {
    /// 全部启动项，正在生效的排在前面。
    pub fn list(&self) -> Vec<Entry> {
        let mut out = self.run_keys();
        out.extend(self.folder_items());
        out.extend(self.tasks());
        out.extend(self.services());
        out.extend(self.store_apps());
        out.sort_by_cached_key(|e| (!e.enabled, e.advice, e.name.to_lowercase()));
        out
    }

    /// 补上发布者、名称和建议。
    fn finish(&self, name: &str, source: Source, command: String, enabled: bool) -> Entry {
        let first = command.trim().trim_start_matches('"');
        let first = first.split(['"', ' ']).next().unwrap_or("");
        let program = platform::program_in(&command);
        let file = program.as_deref().and_then(Path::file_name);
        let file = file.map_or(first.into(), |f| f.to_string_lossy());
        let host = HOSTS.iter().any(|h| {
            let h = &h[..h.len() - 4];
            let file = file.to_ascii_lowercase();
            file.strip_suffix(".exe").unwrap_or(&file) == h
        });
        let about = program.as_deref().filter(|_| !host);
        let about = about.and_then(|p| (self.about)(p));
        // 注册表里的名字常常是内部代号，程序自己的说明更好认。
        let named = matches!(source, Source::Run(..));
        let description = about.as_ref().map(|a| a.description.trim());
        let mut e = Entry {
            name: match description {
                Some(d) if named && !d.is_empty() => d.to_owned(),
                _ => name.to_owned(),
            },
            publisher: about.as_ref().map_or("", |a| a.company.trim()).to_owned(),
            source,
            command,
            program,
            enabled,
            advice: Advice::Optional,
            why: "",
        };
        (e.advice, e.why) = advise(&e, about.as_ref(), host);
        e
    }

    /// 没有记录时算启用。第一个字节是奇数表示停用。
    fn approved(&self, source: &Source) -> bool {
        let value = source
            .switch()
            .and_then(|(key, name)| self.sys.value(&key, &name));
        value.is_none_or(|v| v.data.first().is_none_or(|b| b & 1 == 0))
    }

    fn run_keys(&self) -> Vec<Entry> {
        let mut out = Vec::new();
        for key in [
            Key::new(Hive::User, RUN),
            Key::new(Hive::Machine, RUN),
            Key::new(Hive::Machine, RUN32),
        ] {
            for v in self.sys.values(&key).unwrap_or_default() {
                let Some(command) = v.text().filter(|t| !t.trim().is_empty()) else {
                    continue;
                };
                let source = Source::Run(key.clone(), v.name.clone());
                let on = self.approved(&source);
                out.push(self.finish(&v.name, source, command, on));
            }
        }
        out
    }

    fn folder_items(&self) -> Vec<Entry> {
        let mut out = Vec::new();
        for (hive, dir) in &self.folders {
            for f in fs::read_dir(dir).into_iter().flatten().flatten() {
                let path = f.path();
                let hidden = f.file_name().eq_ignore_ascii_case("desktop.ini");
                if hidden || !path.is_file() {
                    continue;
                }
                let links = &self.env.shortcuts;
                let link = links.iter().find(|s| platform::same_path(&s.file, &path));
                let target = link.map_or(path.as_path(), |s| &s.target);
                let command = format!("\"{}\"", target.display());
                let name = path.file_stem().unwrap_or_default().to_string_lossy();
                let source = Source::Folder(*hive, path.clone());
                let on = self.approved(&source);
                out.push(self.finish(&name, source, command, on));
            }
        }
        out
    }

    fn tasks(&self) -> Vec<Entry> {
        let mut out = Vec::new();
        for t in self.sys.tasks().into_iter().filter(|t| t.at_start) {
            let name = t.name.rsplit('\\').next().unwrap_or(&t.name);
            // 有些软件在名称后面带一串编号。
            let name = name.split('{').next().unwrap_or(name);
            let name = name.trim_end_matches(['-', '_', ' ']);
            let name = if name.is_empty() { &t.name } else { name };
            let program = platform::expand(&t.command);
            let command = format!("\"{}\" {}", program.trim_matches('"'), t.args);
            let source = Source::Task(t.name.clone());
            out.push(self.finish(name, source, command.trim().into(), t.enabled));
        }
        out
    }

    /// 自动启动的服务。系统的、驱动的不列出，停用它们可能让电脑无法正常工作。
    fn services(&self) -> Vec<Entry> {
        let base = Key::new(Hive::Machine, SERVICES);
        let stopped = load(&self.record).services;
        let mut out = Vec::new();
        for name in self.sys.keys(&base).unwrap_or_default() {
            let key = base.child(&name);
            let get = |n: &str| self.sys.value(&key, n);
            let start = get("Start").and_then(|v| v.number());
            let enabled = start == Some(START_AUTO);
            if !enabled && !(start == Some(START_MANUAL) && stopped.contains_key(&name)) {
                continue;
            }
            // 0x10 和 0x20 是普通程序，其余是驱动；0x40 和 0x80 是每个用户一份的系统服务。
            let kind = get("Type").and_then(|v| v.number()).unwrap_or(0);
            if kind & 0x30 == 0 || kind & 0xC0 != 0 {
                continue;
            }
            let Some(command) = get("ImagePath").and_then(|v| v.text()) else {
                continue;
            };
            let Some(program) = platform::program_in(&command) else {
                continue;
            };
            let windows = self.env.windows.as_deref();
            if windows.is_some_and(|w| platform::is_within(&program, w)) {
                continue;
            }
            let shown = get("DisplayName").and_then(|v| v.text());
            // “@x.dll,-1”是语言资源，用它自己的名字代替。
            let shown = shown.filter(|s| !s.is_empty() && !s.starts_with('@'));
            let delayed = get("DelayedAutostart").and_then(|v| v.number());
            let source = Source::Service {
                delayed: delayed == Some(1),
                name: name.clone(),
            };
            let shown = shown.as_deref().unwrap_or(&name);
            // 程序不在了就看不到发布者，只能看它所在的文件夹。
            let theirs = |c: &std::ffi::OsStr| c.to_string_lossy().starts_with("Microsoft");
            let missing = !program.exists() && program.iter().any(theirs);
            let e = self.finish(shown, source, command, enabled);
            if !missing && !e.publisher.to_lowercase().contains("microsoft") {
                out.push(e);
            }
        }
        out
    }

    fn store_apps(&self) -> Vec<Entry> {
        let base = Key::new(Hive::User, STORE);
        let mut out = Vec::new();
        for app in &self.env.registered {
            let Origin::Store(full) = &app.origin else {
                continue;
            };
            // 名称_版本_架构_资源_发布者 → 名称_发布者
            let (Some(name), Some(publisher)) = (full.split('_').next(), full.rsplit('_').next())
            else {
                continue;
            };
            let key = base.child(&format!("{name}_{publisher}"));
            for task in self.sys.keys(&key).unwrap_or_default() {
                let key = key.child(&task);
                let state = self.sys.value(&key, "State").and_then(|v| v.number());
                // 0 和 1 是停用，2 是启用，3 和 4 由管理员统一规定。
                if let Some(state @ 0..=2) = state {
                    let mut e =
                        self.finish(&app.name, Source::Store(key), String::new(), state == 2);
                    e.publisher = app.publisher.clone();
                    (e.advice, e.why) = advise(&e, None, false);
                    out.push(e);
                }
            }
        }
        out
    }

    /// 停用或恢复。
    pub fn set(&self, e: &Entry, on: bool) -> Result<(), String> {
        let done = match &e.source {
            Source::Task(name) => self.sys.enable_task(name, on),
            Source::Store(key) => {
                let state = if on { 2 } else { 1 };
                self.sys.set_value(key, &RawValue::dword("State", state))
            }
            Source::Service { name, delayed } => self.set_service(name, *delayed, on),
            source => {
                let (key, name) = source.switch().ok_or("这一项无法停用")?;
                let mut data = vec![if on { 2 } else { 3 }, 0, 0, 0];
                // 停用的时间，从 1601 年起，以 100 纳秒为单位。
                let now = chrono::Utc::now().timestamp() + 11_644_473_600;
                let time = if on { 0 } else { now as u64 * 10_000_000 };
                data.extend(time.to_le_bytes());
                let kind = BINARY;
                self.sys.set_value(&key, &RawValue { name, kind, data })
            }
        };
        done.map_err(|e| match e.kind() {
            io::ErrorKind::PermissionDenied => "没有权限修改这一项，需要管理员权限".into(),
            io::ErrorKind::NotFound => "这一项已经不在了，请重新检查".into(),
            _ => format!("没有修改成功：{e}"),
        })
    }

    fn set_service(&self, name: &str, delayed: bool, on: bool) -> io::Result<()> {
        let mut record = load(&self.record);
        let save = |r: &Record| {
            config::write_atomic(&self.record, |w| Ok(serde_json::to_writer_pretty(w, r)?))
                .map_err(io::Error::other)
        };
        if on {
            let delayed = record.services.remove(name).unwrap_or(delayed);
            self.sys.set_service_start(name, START_AUTO, delayed)?;
            save(&record)
        } else {
            // 先记下原来的方式，再改动。
            record.services.insert(name.to_owned(), delayed);
            save(&record)?;
            self.sys.set_service_start(name, START_MANUAL, false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::software::{Registered, Shortcut};
    use crate::uninstall::Scheduled;
    use crate::uninstall::system::fake::Fake;
    use tempfile::TempDir;

    struct Pc {
        dir: TempDir,
        sys: Fake,
        env: Environment,
    }

    /// 文件内容的两行就是它的说明和发布者。
    fn about(p: &Path) -> Option<About> {
        let text = fs::read_to_string(p).ok()?;
        let (description, company) = text.split_once('\n')?;
        Some(About {
            description: description.into(),
            company: company.into(),
        })
    }

    impl Pc {
        fn new() -> Pc {
            let dir = tempfile::tempdir().unwrap();
            let env = Environment {
                windows: Some(dir.path().join("Windows")),
                ..Default::default()
            };
            let sys = Fake::default();
            Pc { dir, sys, env }
        }

        fn program(&self, path: &str, description: &str, company: &str) -> String {
            let p = self.dir.path().join(path);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, format!("{description}\n{company}")).unwrap();
            p.display().to_string()
        }

        fn machine(&self) -> Machine<'_> {
            Machine {
                sys: &self.sys,
                env: &self.env,
                folders: vec![
                    (Hive::User, self.dir.path().join("Startup")),
                    (Hive::Machine, self.dir.path().join("Common")),
                ],
                about: &about,
                record: self.dir.path().join("data/startup.json"),
            }
        }

        fn show(&self) -> Vec<String> {
            let line = |e: Entry| {
                let on = if e.enabled { "开" } else { "关" };
                let (from, advice) = (e.source.label(), e.advice.label());
                format!("{on} {} {} {from} {advice}", e.name, e.publisher)
            };
            self.machine().list().into_iter().map(line).collect()
        }

        fn toggle(&self, name: &str, on: bool) {
            let m = self.machine();
            let list = m.list();
            let e = list.iter().find(|e| e.name == name).unwrap();
            m.set(e, on).unwrap();
        }
    }

    #[test]
    fn run_entries_use_the_switch_of_task_manager() {
        let pc = Pc::new();
        let chat = pc.program("微信/WeChat.exe", "微信", "Tencent");
        let run = Key::new(Hive::User, RUN);
        let values = [
            RawValue::sz("Wechat", &format!("\"{chat}\" -autorun")),
            RawValue::sz("Script", "powershell -w hidden -c x"),
            RawValue::sz("Empty", " "),
        ];
        pc.sys.put(&run, values.to_vec());
        let gone = pc.dir.path().join("gone.exe");
        let gone = RawValue::sz("Old", &format!("\"{}\"", gone.display()));
        pc.sys.put(&Key::new(Hive::Machine, RUN32), vec![gone]);
        let all = [
            "开 Old  注册表 已失效",
            "开 Script  注册表 可以停用",
            "开 微信 Tencent 注册表 可以停用",
        ];
        assert_eq!(pc.show(), all);
        let list = pc.machine().list();
        assert!(list[1].why.contains("脚本"), "{}", list[1].why);
        assert!(list[0].source.needs_admin() && !list[2].source.needs_admin());

        pc.toggle("微信", false);
        pc.toggle("Old", false);
        assert_eq!(pc.show()[0], all[1]);
        assert!(pc.show()[1..].iter().all(|l| l.starts_with('关')));
        let value = |hive, kind, name| {
            let key = Key::new(hive, format!(r"{APPROVED}\{kind}"));
            pc.sys.value(&key, name).unwrap()
        };
        let v = value(Hive::User, "Run", "Wechat");
        assert_eq!((v.kind, v.data.len(), v.data[0]), (BINARY, 12, 3));
        assert_eq!(value(Hive::Machine, "Run32", "Old").data[0], 3);
        // 登记本身没有动过。
        assert_eq!(pc.sys.values(&run).unwrap(), values);

        pc.toggle("微信", true);
        assert!(pc.show().contains(&all[2].to_owned()));
        assert_eq!(value(Hive::User, "Run", "Wechat").data[..4], [2, 0, 0, 0]);
    }

    #[test]
    fn startup_folders_and_tasks() {
        let mut pc = Pc::new();
        let exe = pc.program("App/app.exe", "Some App", "Acme");
        let link = pc.dir.path().join("Startup/我的程序.lnk");
        for f in [
            "Startup/我的程序.lnk",
            "Startup/desktop.ini",
            "Common/run.bat",
        ] {
            pc.program(f, "x", "");
        }
        pc.env.shortcuts.push(Shortcut {
            name: "我的程序".into(),
            target: exe.clone().into(),
            file: link,
        });
        let task = |name: &str, at_start, enabled| Scheduled {
            name: name.into(),
            command: exe.clone(),
            args: "/a".into(),
            at_start,
            enabled,
        };
        *pc.sys.tasks.lock() = vec![
            task(r"\Acme\AcmeUpdateTask{1234-5678}", true, true),
            task(r"\Daily", false, true),
            task(r"\Off", true, false),
        ];
        assert_eq!(
            pc.show(),
            [
                "开 AcmeUpdateTask Acme 计划任务 可以停用",
                "开 run  启动文件夹 可以停用",
                "开 我的程序 Acme 启动文件夹 可以停用",
                "关 Off Acme 计划任务 可以停用",
            ]
        );
        let list = pc.machine().list();
        assert_eq!(list[0].why, UPDATER);
        assert_eq!(list[0].command, format!("\"{exe}\" /a"));
        assert!(list[1].source.needs_admin() && !list[2].source.needs_admin());
        pc.toggle("AcmeUpdateTask", false);
        pc.toggle("我的程序", false);
        assert_eq!(pc.show().iter().filter(|l| l.starts_with('开')).count(), 1);
        assert!(!pc.sys.tasks.lock()[0].enabled);
        pc.toggle("AcmeUpdateTask", true);
        pc.toggle("我的程序", true);
        assert_eq!(pc.show().iter().filter(|l| l.starts_with('开')).count(), 3);
    }

    #[test]
    fn services_return_to_how_they_were() {
        let pc = Pc::new();
        let service = |name: &str, exe: &str, kind, start, delayed| {
            let mut values = vec![
                RawValue::dword("Type", kind),
                RawValue::dword("Start", start),
                RawValue::sz("ImagePath", &format!("\"{exe}\" --service")),
                RawValue::sz("DisplayName", &format!("{name} 服务")),
            ];
            if delayed {
                values.push(RawValue::dword("DelayedAutostart", 1));
            }
            let key = Key::new(Hive::Machine, SERVICES).child(name);
            pc.sys.put(&key, values);
        };
        let ours = pc.program("Acme/svc.exe", "x", "Acme");
        let edge = pc.program("Edge/up.exe", "x", "Microsoft Corporation");
        let system = pc.program("Windows/System32/svchost.exe", "x", "Other");
        let guard = pc.program("Huorong/wsctrlsvc.exe", "x", "火绒安全");
        service("Acme", &ours, 0x10, 2, true);
        service("Plain", &ours, 0x20, 2, false);
        service("Manual", &ours, 0x10, 3, false);
        service("Driver", &ours, 1, 2, false);
        service("Edge", &edge, 0x10, 2, false);
        let gone = pc.dir.path().join("Microsoft/Update/gone.exe");
        service("Gone", &gone.display().to_string(), 0x10, 2, false);
        service("System", &system, 0x20, 2, false);
        service("Guard", &guard, 0x10, 2, false);
        let all = [
            "开 Acme 服务 Acme 后台服务 可以停用",
            "开 Plain 服务 Acme 后台服务 可以停用",
            "开 Guard 服务 火绒安全 后台服务 建议保留",
        ];
        assert_eq!(pc.show(), all);
        let start = |name: &str| {
            let key = Key::new(Hive::Machine, SERVICES).child(name);
            let n = |v| pc.sys.value(&key, v).and_then(|v| v.number());
            (n("Start"), n("DelayedAutostart"))
        };
        pc.toggle("Acme 服务", false);
        pc.toggle("Plain 服务", false);
        assert_eq!(start("Acme").0, Some(START_MANUAL));
        assert_eq!(pc.show()[1..].len(), 2);
        assert!(pc.show()[1].starts_with("关 Acme"));
        pc.toggle("Acme 服务", true);
        pc.toggle("Plain 服务", true);
        assert_eq!(pc.show(), all);
        assert_eq!(start("Acme"), (Some(START_AUTO), Some(1)));
        assert_eq!(start("Plain"), (Some(START_AUTO), Some(0)));
    }

    #[test]
    fn store_apps() {
        let mut pc = Pc::new();
        pc.env.registered.push(Registered {
            name: "Spotify".into(),
            publisher: "Spotify AB".into(),
            origin: Origin::Store("Spotify.Music_1.2.3.0_x64__zpdnekdrzrea0".into()),
            ..Default::default()
        });
        let app = Key::new(Hive::User, STORE).child("Spotify.Music_zpdnekdrzrea0");
        let state = |n| vec![RawValue::dword("State", n)];
        pc.sys.put(&app.child("Startup"), state(2));
        pc.sys.put(&app.child("Policy"), state(4));
        pc.sys.put(&app.child("HAM"), vec![]);
        let shown = "Spotify Spotify AB 商店应用 可以停用";
        assert_eq!(pc.show(), [format!("开 {shown}")]);
        pc.toggle("Spotify", false);
        assert_eq!(pc.show(), [format!("关 {shown}")]);
        pc.toggle("Spotify", true);
        assert_eq!(pc.show(), [format!("开 {shown}")]);
    }

    #[test]
    fn words_are_matched_whole() {
        assert!(mentions("qq\nx", "qq") && mentions("a 腾讯qq", "qq"));
        assert!(!mentions("qqmusic", "qq") && !mentions("x360ce", "360"));
        assert!(mentions("百度网盘", "网盘"));
    }
}
