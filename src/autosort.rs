//! 新下载的文件自动归类。
//!
//! 不常驻后台：Windows 的计划任务每隔几分钟以普通权限运行一次 `autofix --sort-downloads`，
//! 看一眼“下载”文件夹，有放够时间的新文件就按用户的整理方式归类，然后退出。

use crate::config::{self, Config};
use crate::organize::{self, Job, Outcome, is_partial};
use crate::platform;
use crate::scan::Progress;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const ARG: &str = "--sort-downloads";
/// 每隔几分钟检查一次。
pub const INTERVAL: u32 = 5;

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub on: bool,
    /// 默认是系统的“下载”文件夹。
    pub folder: Option<PathBuf>,
    /// 默认就在来源里分文件夹。
    pub dest: Option<PathBuf>,
    /// 下载完之后放多久再归类，留出时间让用户打开它。
    pub minutes: u32,
    pub notify: bool,
    /// 打开这个功能的时间。之前就有的文件不动。
    pub since: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            on: false,
            folder: None,
            dest: None,
            minutes: 10,
            notify: true,
            since: 0,
        }
    }
}

impl Settings {
    pub fn source(&self) -> Option<PathBuf> {
        self.folder.clone().or_else(dirs::download_dir)
    }

    pub fn target(&self) -> Option<PathBuf> {
        self.dest.clone().or_else(|| self.source())
    }
}

/// 运行情况，由后台和界面共同读写。
#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    pub last_run: u64,
    /// 最近一次有文件归类的时间和数量。
    pub last_sorted: u64,
    pub last_count: usize,
    pub error: Option<String>,
    /// 用户撤销过的，不再自动归类。
    pub skip: Vec<PathBuf>,
    /// 计划任务里登记的程序位置，程序移动后要重新登记。
    pub program: Option<PathBuf>,
}

fn state_file() -> Option<PathBuf> {
    config::data_dir().map(|d| d.join("autosort.json"))
}

impl State {
    pub fn load() -> State {
        Self::load_from(state_file().as_deref())
    }

    fn load_from(path: Option<&Path>) -> State {
        path.and_then(|p| fs::read(p).ok())
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    fn save(&self) -> Result<()> {
        self.save_to(&state_file().context("找不到用户配置目录")?)
    }

    fn save_to(&self, path: &Path) -> Result<()> {
        config::write_atomic(path, |w| Ok(serde_json::to_writer_pretty(w, self)?))
    }
}

pub fn now() -> u64 {
    seconds(SystemTime::now())
}

fn seconds(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// 可以归类的新文件：在 `since` 之后出现，已经下载完，并且放够了 `wait`。
fn due(folder: &Path, since: u64, wait: Duration, skip: &[PathBuf], now: u64) -> Vec<PathBuf> {
    let list: Vec<_> = fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .collect();
    // “x.zip.part” 还在，说明 “x.zip” 只是先占着位置。
    let partial: HashSet<PathBuf> = list
        .iter()
        .map(|e| e.path())
        .filter(|p| p.to_str().is_some_and(is_partial))
        .map(|p| p.with_extension(""))
        .collect();
    let mut out = Vec::new();
    for e in list {
        let path = e.path();
        let Ok(meta) = e.metadata() else { continue };
        if !meta.is_file() || meta.len() == 0 || platform::is_reparse(&meta) {
            continue;
        }
        let modified = meta.modified().map_or(0, seconds);
        let created = meta.created().map_or(modified, seconds);
        // 有些下载工具会把修改时间设成服务器上的，可能在将来。
        let arrived = if modified > now {
            created
        } else {
            created.max(modified)
        };
        let fresh = created >= since && now.saturating_sub(arrived) >= wait.as_secs();
        let busy = path.to_str().is_none_or(is_partial) || partial.contains(&path);
        let undone = skip.iter().any(|s| platform::same_path(s, &path));
        if fresh && !busy && !undone && !platform::in_use(&path) {
            out.push(path);
        }
    }
    out.sort();
    out
}

/// 归类一次。没有需要归类的文件时返回 `None`。
fn sort(
    c: &Config,
    wait: Duration,
    skip: &[PathBuf],
    history: &Path,
    now: u64,
) -> Result<Option<Outcome>> {
    let source = c.auto.source().context("找不到“下载”文件夹")?;
    let dest = c.auto.target().context("找不到“下载”文件夹")?;
    let files = due(&source, c.auto.since, wait, skip, now);
    if files.is_empty() {
        return Ok(None);
    }
    let prefs = &c.organize;
    let filled = |r: &&organize::Rule| !(r.query.trim().is_empty() && r.target.trim().is_empty());
    let job = Job {
        sources: vec![source],
        dest,
        template: (!prefs.rules_only).then(|| prefs.template.clone()),
        rules: c.rules.iter().filter(filled).cloned().collect(),
        naming: prefs.naming,
        icons: prefs.icons,
        content: prefs.content,
        only: Some(files.into_iter().collect()),
        auto: true,
        ..Job::default()
    };
    let progress = Progress::default();
    let plan = organize::plan(&job, &progress)?;
    if plan.moves.is_empty() {
        return Ok(None);
    }
    organize::execute(&plan, &progress, history).map(Some)
}

pub fn history_dir() -> PathBuf {
    config::data_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("history")
}

/// 执行一次并记下结果。`at_once` 表示用户点了“立即归类”，不再等待。
pub fn run(c: &Config, at_once: bool) -> Result<usize> {
    let wait = Duration::from_secs(if at_once {
        0
    } else {
        c.auto.minutes as u64 * 60
    });
    let result = sort(c, wait, &State::load().skip, &history_dir(), now());
    // 归类可能花了一段时间，期间界面也会改写，所以重新读取。
    let mut state = State::load();
    state.skip.retain(|p| p.exists());
    state.last_run = now();
    state.error = None;
    let count = match &result {
        Ok(Some(o)) => {
            if let Some((p, why)) = o.failed.first() {
                state.error = Some(format!("{}：{why}", p.display()));
            }
            o.moved
        }
        Ok(None) => 0,
        Err(e) => {
            state.error = Some(e.to_string());
            0
        }
    };
    if count > 0 {
        state.last_sorted = state.last_run;
        state.last_count = count;
    }
    state.save()?;
    result.map(|_| count)
}

/// 计划任务运行的入口：没有窗口，做完就退出。
pub fn background() {
    let c = Config::load();
    if !c.auto.on {
        return;
    }
    let Ok(n) = run(&c, false) else { return };
    if n > 0
        && c.auto.notify
        && let Some(to) = c.auto.target()
    {
        let text = format!(
            "放进了 {}。点这里查看，可以在 autofix 里撤销。",
            to.display()
        );
        if platform::notify(&format!("归类了 {n} 个新下载的文件"), &text).clicked {
            let _ = platform::open(&to);
        }
    }
}

/// 用户撤销了整理，恢复到原处的这些文件不再自动归类。
pub fn leave_alone(settings: &Settings, paths: &[PathBuf]) {
    let source = settings.source();
    let here = |p: &&PathBuf| p.parent() == source.as_deref();
    let mut state = State::load();
    state.skip.extend(paths.iter().filter(here).cloned());
    let _ = state.save();
}

/// 计划任务的定义：登录期间每隔几分钟运行一次，普通权限，没有窗口。
#[cfg(any(windows, test))]
pub fn task_xml(exe: &Path, user: &str) -> String {
    let escape = |s: &str| {
        let s = s.replace('&', "&amp;");
        s.replace('<', "&lt;").replace('>', "&gt;")
    };
    let (exe, user) = (escape(&exe.to_string_lossy()), escape(user));
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>autofix：把新下载的文件自动归类。在 autofix 的“整理”页可以关闭。</Description>
  </RegistrationInfo>
  <Triggers>
    <TimeTrigger>
      <Repetition>
        <Interval>PT{INTERVAL}M</Interval>
        <StopAtDurationEnd>false</StopAtDurationEnd>
      </Repetition>
      <StartBoundary>2026-01-01T00:00:00</StartBoundary>
      <Enabled>true</Enabled>
    </TimeTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{user}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT2H</ExecutionTimeLimit>
    <Priority>7</Priority>
    <Enabled>true</Enabled>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>"{exe}"</Command>
      <Arguments>{ARG}</Arguments>
    </Exec>
  </Actions>
</Task>"#
    )
}

/// 登记或取消计划任务。
pub fn schedule(on: bool) -> Result<(), String> {
    let program = on.then(std::env::current_exe).transpose();
    let program = program.map_err(|e| e.to_string())?;
    platform::schedule(program.as_deref())?;
    let mut state = State::load();
    state.program = program;
    state.save().map_err(|e| e.to_string())
}

/// 程序移动过位置时重新登记，否则计划任务会找不到它。
pub fn refresh_schedule() {
    let state = State::load();
    if state.program != std::env::current_exe().ok() {
        let _ = schedule(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::organize::Naming;
    use tempfile::TempDir;

    fn put(t: &TempDir, name: &str) -> PathBuf {
        let p = t.path().join("下载").join(name);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, name).unwrap();
        p
    }

    fn config(t: &TempDir) -> Config {
        let mut c = Config::default();
        c.auto.on = true;
        c.auto.folder = Some(t.path().join("下载"));
        c.organize.template = "{类型}".into();
        c.organize.naming = Naming::Keep;
        c
    }

    #[test]
    fn waits_until_downloads_are_finished() {
        let t = tempfile::tempdir().unwrap();
        for f in [
            "a.pdf",
            "b.zip",
            "b.zip.part",
            "未确认 1.crdownload",
            "子/c.pdf",
        ] {
            put(&t, f);
        }
        let empty = put(&t, "empty.pdf");
        fs::write(empty, "").unwrap();
        let dir = t.path().join("下载");
        let names = |since, wait, skip: &[PathBuf], now| -> Vec<String> {
            let list = due(&dir, since, Duration::from_secs(wait), skip, now);
            let name = |p: PathBuf| p.file_name().unwrap().to_string_lossy().into_owned();
            list.into_iter().map(name).collect()
        };
        let now = now();
        assert_eq!(names(0, 0, &[], now + 1), ["a.pdf"]);
        // 还没放够时间。
        assert!(names(0, 600, &[], now + 300).is_empty());
        assert_eq!(names(0, 600, &[], now + 700), ["a.pdf"]);
        // 打开功能之前就有的不动。
        assert!(names(now + 100, 0, &[], now + 200).is_empty());
        assert!(names(0, 0, &[dir.join("a.pdf")], now + 1).is_empty());
        fs::remove_file(dir.join("b.zip.part")).unwrap();
        assert_eq!(names(0, 0, &[], now + 1), ["a.pdf", "b.zip"]);
    }

    #[test]
    fn sorts_new_files_into_one_session_per_day() {
        let t = tempfile::tempdir().unwrap();
        let history = t.path().join("history");
        let c = config(&t);
        let dir = t.path().join("下载");
        let go = |skip: &[PathBuf]| {
            let out = sort(&c, Duration::ZERO, skip, &history, now() + 1).unwrap();
            out.map_or(0, |o| o.moved)
        };
        assert_eq!(go(&[]), 0);
        assert!(!history.exists());
        put(&t, "发票.pdf");
        put(&t, "老文件夹/x.pdf");
        assert_eq!(go(&[]), 1);
        assert!(dir.join("文档/发票票据/发票.pdf").exists() || dir.join("文档/发票.pdf").exists());
        assert!(dir.join("老文件夹/x.pdf").exists());
        put(&t, "a.jpg");
        put(&t, "b.jpg");
        assert_eq!(go(&[]), 2);
        assert_eq!(go(&[]), 0);
        let list = organize::sessions(&history);
        assert_eq!(list.len(), 1, "{list:?}");
        assert!(list[0].auto);
        assert_eq!(list[0].moved, 3);

        // 撤销之后放回原处，并且不会又被归类。
        let u = organize::undo(&list[0].journal).unwrap();
        assert_eq!((u.restored, u.paths.len()), (3, 3));
        assert!(dir.join("a.jpg").exists() && !dir.join("图片").exists());
        assert_eq!(go(&u.paths), 0);
        put(&t, "c.jpg");
        assert_eq!(go(&u.paths), 1);
        assert_eq!(organize::sessions(&history).len(), 1);
    }

    #[test]
    fn the_scheduled_task_can_be_read_back() {
        use crate::uninstall::Scheduled;
        let xml = task_xml(Path::new(r"D:\工具 & 软件\autofix.exe"), r"PC\小明");
        let t = Scheduled::parse("x".into(), xml.as_bytes()).unwrap();
        assert_eq!(t.command, r#""D:\工具 & 软件\autofix.exe""#);
        assert_eq!(t.args, ARG);
        // 不算开机启动项，也没有要求管理员权限。
        assert!(t.enabled && !t.at_start);
        assert!(xml.contains("LeastPrivilege") && xml.contains(r"<UserId>PC\小明</UserId>"));
    }

    #[test]
    fn state_survives_bad_files() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("autosort.json");
        assert_eq!(State::load_from(Some(&p)), State::default());
        let s = State {
            last_count: 3,
            skip: vec!["/x".into()],
            ..State::default()
        };
        s.save_to(&p).unwrap();
        assert_eq!(State::load_from(Some(&p)), s);
        fs::write(&p, "{").unwrap();
        assert_eq!(State::load_from(Some(&p)), State::default());
    }
}
