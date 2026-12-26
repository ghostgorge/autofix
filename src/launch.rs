//! 启动参数。右键菜单、提升权限和更换显卡驱动重启时，用它把要做的事带给新的进程。

use std::path::PathBuf;

/// 已经尝试过提升权限，不再重复。
pub const ELEVATED: &str = "--elevated";
/// 没有可用的 OpenGL，改用 DirectX。
pub const DIRECTX: &str = "--directx";

#[derive(Clone, Debug, PartialEq)]
pub enum Task {
    Organize(PathBuf),
    Space(PathBuf),
    Software,
    Startup,
    /// 查看被谁占用。
    Who(PathBuf),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Launch {
    pub task: Option<Task>,
    pub elevated: bool,
    pub directx: bool,
}

impl Launch {
    pub fn parse(args: impl IntoIterator<Item = String>) -> Launch {
        let mut out = Launch::default();
        let mut args = args.into_iter();
        while let Some(a) = args.next() {
            match a.as_str() {
                ELEVATED => out.elevated = true,
                DIRECTX => out.directx = true,
                "--organize" => out.task = args.next().and_then(folder).map(Task::Organize),
                "--space" => out.task = args.next().and_then(folder).map(Task::Space),
                "--software" => out.task = Some(Task::Software),
                "--startup" => out.task = Some(Task::Startup),
                "--who" => out.task = args.next().and_then(folder).map(Task::Who),
                _ => {}
            }
        }
        out
    }

    pub fn args(&self) -> Vec<String> {
        let mut out = Vec::new();
        match &self.task {
            Some(Task::Organize(p)) => {
                out.extend(["--organize".into(), p.to_string_lossy().into_owned()]);
            }
            Some(Task::Space(p)) => {
                out.extend(["--space".into(), p.to_string_lossy().into_owned()]);
            }
            Some(Task::Software) => out.push("--software".into()),
            Some(Task::Startup) => out.push("--startup".into()),
            Some(Task::Who(p)) => {
                out.extend(["--who".into(), p.to_string_lossy().into_owned()]);
            }
            None => {}
        }
        if self.elevated {
            out.push(ELEVATED.into());
        }
        if self.directx {
            out.push(DIRECTX.into());
        }
        out
    }

    /// 拼成一整行。末尾的反斜杠要写两遍，否则会把后面的引号变成普通字符。
    pub fn command_line(&self) -> String {
        let quoted = |a: &String| {
            let tail = a.len() - a.trim_end_matches('\\').len();
            format!("\"{a}{}\"", "\\".repeat(tail))
        };
        self.args().iter().map(quoted).collect::<Vec<_>>().join(" ")
    }
}

fn folder(text: String) -> Option<PathBuf> {
    // 资源管理器传来的 "C:\" 会被解析成 C:"，这里还原。
    let text = match text.strip_suffix('"') {
        Some(t) => format!("{t}\\"),
        None => text,
    };
    let p = PathBuf::from(text);
    p.is_absolute().then_some(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Launch {
        Launch::parse(args.iter().map(|a| a.to_string()))
    }

    #[test]
    fn round_trip() {
        let dir = if cfg!(windows) {
            "C:\\我的 文件\\"
        } else {
            "/我的 文件\\"
        };
        let l = parse(&["--organize", dir, "--elevated"]);
        assert_eq!(l.task, Some(Task::Organize(dir.into())));
        assert!(l.elevated && !l.directx);
        assert_eq!(Launch::parse(l.args()), l);
        assert_eq!(
            l.command_line(),
            format!("\"--organize\" \"{dir}\\\" \"--elevated\"")
        );
        assert_eq!(parse(&["--space"]).task, None);
        assert_eq!(parse(&["--space", "relative"]).task, None);
    }

    #[cfg(windows)]
    #[test]
    fn drive_root_from_explorer() {
        assert_eq!(
            parse(&["--space", "D:\""]).task,
            Some(Task::Space("D:\\".into()))
        );
    }
}
