//! 从软件名称、厂商、文件夹名里取出可以互相比较的核心名称。

use crate::software::{Origin, Registered};
use std::path::Path;

/// 太常见的名字，不能单凭它认定一个文件夹属于某个软件。
const GENERIC: &[&str] = &[
    "app",
    "application",
    "applications",
    "apps",
    "assets",
    "bin",
    "cache",
    "client",
    "common",
    "commonfiles",
    "config",
    "data",
    "desktop",
    "driver",
    "drivers",
    "game",
    "games",
    "help",
    "install",
    "installer",
    "launcher",
    "lib",
    "logs",
    "microsoft",
    "packages",
    "plugins",
    "program",
    "programfiles",
    "programs",
    "resources",
    "setup",
    "software",
    "system",
    "temp",
    "tmp",
    "tool",
    "tools",
    "uninstall",
    "update",
    "updater",
    "user",
    "users",
    "windows",
    "程序",
    "工具",
    "软件",
    "游戏",
];

const NOISE: &[&str] = &[
    "x64",
    "x86",
    "64-bit",
    "32-bit",
    "64bit",
    "32bit",
    "win64",
    "win32",
    "amd64",
    "arm64",
    "64位",
    "32位",
    "version",
    "ver",
    "版本",
    "正式版",
    "官方版",
    "beta",
    "release",
    "edition",
    "user",
];

const COMPANY: &[&str] = &[
    "co",
    "company",
    "corp",
    "corporation",
    "foundation",
    "gmbh",
    "inc",
    "incorporated",
    "limited",
    "llc",
    "ltd",
    "sa",
    "software",
    "technologies",
    "technology",
    "the",
];

/// 去掉括号和里面的内容。
fn without_brackets(s: &str) -> String {
    let (mut out, mut depth) = (String::new(), 0);
    for c in s.chars() {
        match c {
            '(' | '（' | '[' | '【' | '{' => depth += 1,
            ')' | '）' | ']' | '】' | '}' => depth = (depth - 1i32).max(0),
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out
}

pub fn is_version(word: &str) -> bool {
    let w = word.trim_start_matches(['v', 'V']);
    w.starts_with(|c: char| c.is_ascii_digit())
        && w.chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '.' | '-' | '_' | ','))
}

fn squeeze(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, '+' | '#'))
        .collect()
}

/// `Notepad++ (64-bit x64)`、`notepad++` 都得到 `notepad++`；`Blender 4.5` 得到 `blender`。
pub fn core(name: &str) -> String {
    let lower = without_brackets(name).to_lowercase();
    let words = lower.split(|c: char| c.is_whitespace() || c == '_');
    let words = words.filter(|w| !w.is_empty()).enumerate();
    let kept = words.filter(|(i, w)| *i == 0 || !(is_version(w) || NOISE.contains(w)));
    squeeze(&kept.map(|(_, w)| w).collect::<String>())
}

/// `Tencent Technology(Shenzhen) Company Limited` 得到 `tencent`。
pub fn publisher(name: &str) -> String {
    let lower = without_brackets(name).to_lowercase();
    let words = lower.split(|c: char| c.is_whitespace() || matches!(c, ',' | '.'));
    let kept: String = words.filter(|w| !COMPANY.contains(w)).collect();
    let mut kept = squeeze(&kept);
    for tail in ["有限责任公司", "股份有限公司", "有限公司", "公司"] {
        if let Some(s) = kept.strip_suffix(tail) {
            kept = s.to_owned();
        }
    }
    kept
}

/// 名称足够特别，可以拿来比较。
fn telling(core: &str) -> bool {
    let long = if core.is_ascii() { 3 } else { 2 };
    core.chars().count() >= long
        && !GENERIC.contains(&core)
        && !core.chars().all(|c| c.is_ascii_digit())
}

pub fn is_generic(core: &str) -> bool {
    !telling(core)
}

pub fn folder_core(path: &Path) -> String {
    core(&path.file_name().unwrap_or_default().to_string_lossy())
}

/// 这个软件可能使用的全部名称。
pub fn of(app: &Registered) -> Vec<String> {
    let maker = publisher(&app.publisher);
    let full = core(&app.name);
    let mut out = vec![full.clone()];
    // “Mozilla Firefox”常用“Firefox”作文件夹名。
    if let Some(rest) = full.strip_prefix(&maker).filter(|_| !maker.is_empty()) {
        out.push(rest.to_owned());
    }
    if let Origin::Registry(k) = &app.origin
        && !k.name().starts_with('{')
    {
        out.push(core(k.name().trim_end_matches("_is1")));
    }
    // 厂商名不是软件名，除非软件就叫这个名字。
    out.retain(|n| telling(n) && (*n == full || *n != maker));
    out.sort();
    out.dedup();
    out
}

/// 很多软件共用的运行库、驱动，卸载后别的软件可能打不开。
pub fn is_shared_component(name: &str) -> bool {
    const PARTS: &[&str] = &[
        "visual c++",
        "redistributable",
        "webview2",
        "runtime",
        "directx",
        ".net framework",
        "asp.net",
        "driver",
        "windows sdk",
        "运行库",
        "运行时",
        "驱动程序",
    ];
    let name = name.to_lowercase();
    PARTS.iter().any(|p| name.contains(p))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::uninstall::{Hive, Key};

    #[test]
    fn cores() {
        for (name, want) in [
            ("Notepad++ (64-bit x64)", "notepad++"),
            ("notepad++", "notepad++"),
            ("Blender 4.5", "blender"),
            ("7-Zip 25.01 (x64)", "7zip"),
            ("7-Zip", "7zip"),
            ("360安全浏览器", "360安全浏览器"),
            ("360 驱动大师", "360驱动大师"),
            (
                "Microsoft Visual Studio Code (User)",
                "microsoftvisualstudiocode",
            ),
            ("Node.js", "nodejs"),
            ("微信 版本 4.0.1", "微信"),
            ("Python 3.13.1 (64-bit)", "python"),
        ] {
            assert_eq!(core(name), want, "{name}");
        }
        assert_eq!(
            publisher("Tencent Technology(Shenzhen) Company Limited"),
            "tencent"
        );
        assert_eq!(publisher("Google LLC"), "google");
        assert_eq!(publisher("北京字跳网络技术有限公司"), "北京字跳网络技术");
    }

    #[test]
    fn shared_components() {
        for yes in [
            "Microsoft Visual C++ v14 Redistributable (x64) - 14.52.37029",
            "Microsoft Edge WebView2 Runtime",
            "NVIDIA 图形驱动程序 566.14",
        ] {
            assert!(is_shared_component(yes), "{yes}");
        }
        assert!(!is_shared_component("360驱动大师") && !is_shared_component("微信"));
    }

    #[test]
    fn app_names() {
        let app = |name: &str, publisher: &str, key: &str| Registered {
            name: name.into(),
            publisher: publisher.into(),
            origin: Origin::Registry(Key::new(Hive::Machine, format!(r"SOFTWARE\{key}"))),
            ..Default::default()
        };
        let go = |a, b, c| of(&app(a, b, c)).join(" ");
        assert_eq!(
            go("Mozilla Firefox (x64 zh-CN)", "Mozilla", "{1-2}"),
            "firefox mozillafirefox"
        );
        assert_eq!(
            go("微信", "腾讯科技(深圳)有限公司", "Weixin"),
            "weixin 微信"
        );
        assert_eq!(go("Zoom", "Zoom", "ZoomUMX"), "zoom zoomumx");
        assert_eq!(go("Foo 2.1", "", "Foo_is1"), "foo");
        // 厂商名、常见词和太短的名字都不能代表它。
        assert_eq!(go("Adobe AIR", "Adobe", "Adobe"), "adobeair air");
        assert_eq!(go("Go", "", "Setup"), "");
    }
}
