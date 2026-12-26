//! 运行卸载程序，并判断它什么时候真正结束。

use crate::platform::{self, Process};
use crate::software::{Origin, Registered};
use std::collections::HashSet;

/// 卸载程序和由它启动的全部进程。很多卸载程序会把自己复制到临时文件夹再运行一份，原来那个
/// 立刻退出，只等它就会以为已经卸载完了。
#[derive(Debug)]
pub struct Tree {
    known: HashSet<u32>,
}

/// 卸载结束后打开的网页、重新启动的桌面，不用等它们关闭。
const BYSTANDERS: &[&str] = &[
    "360chrome.exe",
    "360se.exe",
    "brave.exe",
    "chrome.exe",
    "explorer.exe",
    "firefox.exe",
    "iexplore.exe",
    "msedge.exe",
    "opera.exe",
    "qqbrowser.exe",
    "sogouexplorer.exe",
];

impl Tree {
    pub fn new(root: u32) -> Tree {
        Tree {
            known: HashSet::from([root]),
        }
    }

    /// 根据现在的全部进程更新，返回是否还有没结束的。
    pub fn update(&mut self, now: &[Process]) -> bool {
        loop {
            let new: Vec<u32> = now
                .iter()
                .filter(|p| self.known.contains(&p.parent) && !self.known.contains(&p.id))
                .filter(|p| p.id != 0 && !BYSTANDERS.contains(&p.name.as_str()))
                .map(|p| p.id)
                .collect();
            if new.is_empty() {
                break;
            }
            self.known.extend(new);
        }
        // 已经退出的编号以后可能分给别的程序。它启动的进程这一轮都已经找到了，不必再记着。
        let alive: HashSet<u32> = now.iter().map(|p| p.id).collect();
        self.known.retain(|id| alive.contains(id));
        !self.known.is_empty()
    }
}

/// 正在进行的卸载。
pub struct Running {
    tree: Option<Tree>,
    quiet_rounds: u32,
}

impl Running {
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(super) fn watch(root: u32) -> Running {
        Running {
            tree: (root != 0).then(|| Tree::new(root)),
            quiet_rounds: 0,
        }
    }

    /// 每隔一小会儿调用一次，返回是否已经全部结束。
    pub fn finished(&mut self) -> bool {
        let Some(tree) = &mut self.tree else {
            return true;
        };
        if tree.update(&platform::processes()) {
            self.quiet_rounds = 0;
        } else {
            self.quiet_rounds += 1;
        }
        self.quiet_rounds >= 3
    }
}

/// 开始卸载。`quiet` 为真时，能不弹窗的就不弹窗。
pub fn start(app: &Registered, quiet: bool) -> Result<Running, String> {
    match &app.origin {
        Origin::Store(package) => {
            #[cfg(windows)]
            super::windows::remove_store_app(package)?;
            #[cfg(not(windows))]
            let _ = package;
            Ok(Running {
                tree: None,
                quiet_rounds: 0,
            })
        }
        Origin::Folder => Err("它没有自带的卸载程序".into()),
        Origin::Registry(_) => {
            let quiet = app.quiet.as_ref().filter(|_| quiet);
            let command = quiet.or(app.uninstall.as_ref());
            let command = command.ok_or("它没有登记卸载程序，可以用“强制删除”")?;
            #[cfg(windows)]
            return super::windows::launch(command, app.trusted);
            #[cfg(not(windows))]
            Err(format!("只能在 Windows 上运行 {command}"))
        }
    }
}

/// 卸载命令指向的程序还在。不在时只能强制删除。
pub fn is_broken(app: &Registered) -> bool {
    let Origin::Registry(_) = app.origin else {
        return false;
    };
    let Some(command) = &app.uninstall else {
        return true;
    };
    if command.trim().to_ascii_lowercase().starts_with("msiexec") {
        return false;
    }
    platform::split_command(command).is_some_and(|(p, _)| !p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now(list: &[(u32, u32, &str)]) -> Vec<Process> {
        let one = |&(id, parent, name): &(u32, u32, &str)| Process {
            id,
            parent,
            name: name.into(),
        };
        list.iter().map(one).collect()
    }

    #[test]
    fn follows_copies_of_the_uninstaller() {
        let mut t = Tree::new(10);
        assert!(t.update(&now(&[(1, 0, "x"), (10, 1, "uninst.exe")])));
        // 复制出来的一份接着干活，原来的已经退出。
        assert!(t.update(&now(&[(1, 0, "x"), (11, 10, "au_.exe")])));
        assert!(t.update(&now(&[
            (11, 10, "au_.exe"),
            (12, 11, "cmd.exe"),
            (13, 12, "a.exe")
        ])));
        // 最后打开的网页不算；编号 10 被别的程序用了，也不相干。
        let rest = [(20, 13, "chrome.exe"), (10, 1, "qq.exe"), (21, 10, "b.exe")];
        assert!(!t.update(&now(&rest)));
        assert!(!t.update(&now(&rest)));
    }

    #[test]
    fn broken_entries() {
        let t = tempfile::tempdir().unwrap();
        let exe = t.path().join("unins000.exe");
        let app = |command: Option<String>| Registered {
            uninstall: command,
            origin: Origin::Registry(super::super::Key::new(super::super::Hive::User, "x")),
            ..Default::default()
        };
        let command = format!("\"{}\" /S", exe.display());
        assert!(is_broken(&app(Some(command.clone()))));
        std::fs::write(&exe, "").unwrap();
        assert!(!is_broken(&app(Some(command))));
        assert!(is_broken(&app(None)));
        assert!(!is_broken(&app(Some("MsiExec.exe /X{1}".into()))));
        assert!(!is_broken(&Registered::default()));
    }
}
