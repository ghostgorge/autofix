//! 查出是谁打开着一个文件或文件夹，让它不能删除、移动或改名。

use crate::platform::{self, is_reparse};
use crate::scan::Progress;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;

/// 一个文件夹里最多检查这么多项，够用又不会等太久。
const MAX_ITEMS: usize = 200_000;

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    App,
    /// 后台服务的名称。
    Service(Vec<String>),
    /// 资源管理器。结束它会让桌面和任务栏消失。
    Explorer,
    /// 系统进程，结束它可能让电脑蓝屏或失去保护。
    System,
}

#[derive(Clone, Debug)]
pub struct Holder {
    pub id: u32,
    /// 启动时间，用来确认编号没有被别的进程重新使用。
    pub started: u64,
    pub name: String,
    pub publisher: String,
    pub program: Option<PathBuf>,
    pub kind: Kind,
    /// 有可以关闭的窗口。
    pub window: bool,
    /// 它打开着的那些。
    pub files: Vec<PathBuf>,
}

#[derive(Clone, Debug, Default)]
pub struct Report {
    pub holders: Vec<Holder>,
    /// 东西太多，没有全部检查。
    pub partial: bool,
    /// 所在的磁盘不支持查询，例如网络位置。
    pub unsupported: bool,
    /// 要检查的都已经不在了。
    pub gone: bool,
}

/// 查出打开着这些文件或文件夹（包括里面的内容）的程序。
pub fn find(paths: &[PathBuf], progress: &Progress) -> Report {
    let mut out = Report {
        gone: paths.iter().all(|p| p.symlink_metadata().is_err()),
        ..Default::default()
    };
    let mut held: BTreeMap<u32, Vec<PathBuf>> = BTreeMap::new();
    let mut stack: Vec<PathBuf> = paths.to_vec();
    let (mut asked, mut answered) = (0, false);
    while let Some(p) = stack.pop() {
        if progress.cancel.load(Relaxed) {
            break;
        }
        asked += 1;
        if asked > MAX_ITEMS {
            out.partial = true;
            break;
        }
        progress.items.fetch_add(1, Relaxed);
        if let Some(ids) = imp::users(&p) {
            answered = true;
            for id in ids {
                held.entry(id).or_default().push(p.clone());
            }
        }
        let meta = p.symlink_metadata();
        if meta.is_ok_and(|m| m.is_dir() && !is_reparse(&m)) {
            let inside = fs::read_dir(&p).into_iter().flatten().flatten();
            stack.extend(inside.map(|e| e.path()));
        }
    }
    out.unsupported = !answered && !out.gone;
    // 从里面启动、正在运行的程序，有些磁盘不会报告。
    for (id, program) in imp::programs() {
        if let Some(base) = paths.iter().find(|b| platform::is_within(&program, b)) {
            let files = held.entry(id).or_default();
            if !files.iter().any(|f| platform::same_path(f, &program)) {
                files.push(if base.is_dir() { program } else { base.clone() });
            }
        }
    }
    held.remove(&std::process::id());
    out.holders = imp::describe(held);
    // 可以直接关掉的排在前面。
    let order = |k: &Kind| match k {
        Kind::App => 0,
        Kind::Service(_) => 1,
        Kind::Explorer => 2,
        Kind::System => 3,
    };
    out.holders
        .sort_by_cached_key(|h| (order(&h.kind), h.name.to_lowercase(), h.id));
    out
}

/// 请它自己关闭，和点窗口右上角的 × 一样，没保存的内容它会提醒。等它退出，最多几秒。
/// 返回是否已经退出。
pub fn close(h: &Holder) -> Result<bool, String> {
    match &h.kind {
        Kind::App if h.window => imp::close_windows(h),
        Kind::App => Err("它没有窗口可以关闭，只能强制结束".into()),
        Kind::Service(names) => imp::stop_services(h, names),
        Kind::Explorer | Kind::System => Err("系统正在使用，不能在这里关闭".into()),
    }
}

/// 立即结束，没保存的内容会丢失。
pub fn kill(h: &Holder) -> Result<(), String> {
    match h.kind {
        Kind::App | Kind::Service(_) => imp::kill(h),
        Kind::Explorer | Kind::System => Err("系统正在使用，不能在这里结束".into()),
    }
}

/// 是不是不该由用户结束的系统进程。
#[cfg(any(windows, test))]
fn is_system(name: &str) -> bool {
    const NAMES: &[&str] = &[
        "audiodg.exe",
        "conhost.exe",
        "csrss.exe",
        "ctfmon.exe",
        "dwm.exe",
        "fontdrvhost.exe",
        "logonui.exe",
        "lsaiso.exe",
        "lsass.exe",
        "memory compression",
        "msmpeng.exe",
        "ntoskrnl.exe",
        "registry",
        "searchindexer.exe",
        "secure system",
        "services.exe",
        "sihost.exe",
        "smss.exe",
        "svchost.exe",
        "system",
        "taskhostw.exe",
        "trustedinstaller.exe",
        "wininit.exe",
        "winlogon.exe",
    ];
    NAMES.contains(&name)
}

#[cfg(windows)]
mod imp {
    use super::*;
    use crate::platform::{wide, wide_path};
    use std::collections::HashMap;
    use std::io;
    use std::ptr::{null, null_mut};
    use std::time::Duration;
    use windows_sys::Wdk::Storage::FileSystem::{
        FileProcessIdsUsingFileInformation, NtQueryInformationFile,
    };
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_SERVICE_NOT_ACTIVE, FILETIME, HANDLE, HWND,
        INVALID_HANDLE_VALUE, LPARAM, STATUS_INFO_LENGTH_MISMATCH, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
    use windows_sys::Win32::System::Services::{
        CloseServiceHandle, ControlService, ENUM_SERVICE_STATUS_PROCESSW, EnumServicesStatusExW,
        OpenSCManagerW, OpenServiceW, SC_ENUM_PROCESS_INFO, SC_HANDLE, SC_MANAGER_CONNECT,
        SC_MANAGER_ENUMERATE_SERVICE, SERVICE_ACTIVE, SERVICE_CONTROL_STOP, SERVICE_STATUS,
        SERVICE_STOP, SERVICE_WIN32,
    };
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, IsProcessCritical, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GW_OWNER, GetWindow, GetWindowThreadProcessId, IsWindowVisible, PostMessageW,
        WM_CLOSE,
    };
    use windows_sys::core::BOOL;

    struct Handle(HANDLE);

    impl Drop for Handle {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0) };
        }
    }

    struct Service(SC_HANDLE);

    impl Drop for Service {
        fn drop(&mut self) {
            unsafe { CloseServiceHandle(self.0) };
        }
    }

    /// 打开着它的进程编号。打不开或系统不支持时返回 `None`。
    pub fn users(path: &Path) -> Option<Vec<u32>> {
        let name = wide_path(path).ok()?;
        unsafe {
            // 只读属性不受其他程序的共享方式限制，被独占打开的文件也能查。
            let h = CreateFileW(
                name.as_ptr(),
                FILE_READ_ATTRIBUTES,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                null_mut(),
            );
            if h == INVALID_HANDLE_VALUE {
                return None;
            }
            let h = Handle(h);
            // 开头是数量，按 8 字节对齐后是各个编号。
            let mut buf = vec![0usize; 64];
            loop {
                let mut status: IO_STATUS_BLOCK = std::mem::zeroed();
                let result = NtQueryInformationFile(
                    h.0,
                    &mut status,
                    buf.as_mut_ptr().cast(),
                    size_of_val(buf.as_slice()) as u32,
                    FileProcessIdsUsingFileInformation,
                );
                if result == STATUS_INFO_LENGTH_MISMATCH && buf.len() < 1 << 16 {
                    buf.resize(buf.len() * 4, 0);
                    continue;
                }
                if result < 0 {
                    return None;
                }
                let n = buf[0] as u32 as usize;
                return Some(buf[1..].iter().take(n).map(|&id| id as u32).collect());
            }
        }
    }

    /// 正在运行的程序和它们的位置。
    pub fn programs() -> Vec<(u32, PathBuf)> {
        let list = platform::processes().into_iter();
        list.filter_map(|p| Some((p.id, platform::program_of(p.id)?)))
            .collect()
    }

    fn started(h: HANDLE) -> u64 {
        let zero = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut a, mut b, mut c, mut d) = (zero, zero, zero, zero);
        let ok = unsafe { GetProcessTimes(h, &mut a, &mut b, &mut c, &mut d) };
        if ok == 0 {
            return 0;
        }
        (a.dwHighDateTime as u64) << 32 | a.dwLowDateTime as u64
    }

    /// 正在运行的服务：进程编号 → 名称。
    fn services() -> HashMap<u32, Vec<(String, String)>> {
        let mut out: HashMap<u32, Vec<(String, String)>> = HashMap::new();
        unsafe {
            let access = SC_MANAGER_CONNECT | SC_MANAGER_ENUMERATE_SERVICE;
            let manager = OpenSCManagerW(null(), null(), access);
            if manager.is_null() {
                return out;
            }
            let manager = Service(manager);
            // 用 u64 保证对齐。
            let mut buf = vec![0u64; 64 * 1024];
            let (mut need, mut count, mut resume) = (0, 0, 0);
            for _ in 0..4 {
                let ok = EnumServicesStatusExW(
                    manager.0,
                    SC_ENUM_PROCESS_INFO,
                    SERVICE_WIN32,
                    SERVICE_ACTIVE,
                    buf.as_mut_ptr().cast(),
                    size_of_val(buf.as_slice()) as u32,
                    &mut need,
                    &mut count,
                    &mut resume,
                    null(),
                );
                if ok != 0 {
                    break;
                }
                count = 0;
                resume = 0;
                buf.resize(buf.len() + need as usize / 8 + 1024, 0);
            }
            let list = buf.as_ptr().cast::<ENUM_SERVICE_STATUS_PROCESSW>();
            for s in std::slice::from_raw_parts(list, count as usize) {
                let text = |p: *const u16| {
                    let len = (0..).take_while(|&i| *p.add(i) != 0).count();
                    String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
                };
                let names = (text(s.lpServiceName), text(s.lpDisplayName));
                let id = s.ServiceStatusProcess.dwProcessId;
                out.entry(id).or_default().push(names);
            }
        }
        out
    }

    /// 每个进程可以关闭的主窗口。
    fn windows() -> HashMap<u32, Vec<HWND>> {
        unsafe extern "system" fn each(w: HWND, out: LPARAM) -> BOOL {
            unsafe {
                let out = &mut *(out as *mut HashMap<u32, Vec<HWND>>);
                if IsWindowVisible(w) != 0 && GetWindow(w, GW_OWNER).is_null() {
                    let mut id = 0;
                    GetWindowThreadProcessId(w, &mut id);
                    out.entry(id).or_default().push(w);
                }
            }
            1
        }
        let mut out: HashMap<u32, Vec<HWND>> = HashMap::new();
        unsafe { EnumWindows(Some(each), &raw mut out as LPARAM) };
        out
    }

    pub fn describe(held: BTreeMap<u32, Vec<PathBuf>>) -> Vec<Holder> {
        if held.is_empty() {
            return Vec::new();
        }
        let names: HashMap<u32, String> = platform::processes()
            .into_iter()
            .map(|p| (p.id, p.name))
            .collect();
        let (mut services, windows) = (services(), windows());
        let mut out = Vec::new();
        for (id, files) in held {
            // 查完之后已经退出了。
            let Some(file) = names.get(&id) else { continue };
            let (mut time, mut critical) = (0, 0);
            unsafe {
                let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, id);
                if !h.is_null() {
                    let h = Handle(h);
                    time = started(h.0);
                    IsProcessCritical(h.0, &mut critical);
                }
            }
            let program = platform::program_of(id);
            let about = program.as_deref().and_then(platform::about);
            let about = about.unwrap_or_default();
            let mine = services.remove(&id);
            let mut name = if about.description.is_empty() {
                file.clone()
            } else {
                about.description
            };
            let kind = if id <= 4 || critical != 0 || is_system(file) {
                Kind::System
            } else if file == "explorer.exe" {
                Kind::Explorer
            } else if let Some(list) = mine {
                name = list[0].1.clone();
                Kind::Service(list.into_iter().map(|s| s.0).collect())
            } else {
                Kind::App
            };
            out.push(Holder {
                id,
                started: time,
                name,
                publisher: about.company,
                program,
                kind,
                window: windows.contains_key(&id),
                files,
            });
        }
        out
    }

    /// 打开当初查到的那个进程。已经退出时返回 `None`。
    fn open(h: &Holder) -> Result<Option<Handle>, String> {
        let access = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE;
        let p = unsafe { OpenProcess(access, 0, h.id) };
        if p.is_null() {
            let e = io::Error::last_os_error();
            return match e.raw_os_error().map(|c| c as u32) {
                Some(ERROR_ACCESS_DENIED) => Err(denied()),
                _ => Ok(None),
            };
        }
        let p = Handle(p);
        // 编号可能已经给了新的进程，绝不能关错。
        let same = started(p.0) == h.started && !exited(&p, Duration::ZERO);
        Ok(same.then_some(p))
    }

    fn denied() -> String {
        if platform::is_elevated() {
            "它受系统保护，不能从这里关闭".into()
        } else {
            "没有权限关闭它，需要管理员权限".into()
        }
    }

    fn exited(p: &Handle, wait: Duration) -> bool {
        unsafe { WaitForSingleObject(p.0, wait.as_millis() as u32) == WAIT_OBJECT_0 }
    }

    pub fn close_windows(h: &Holder) -> Result<bool, String> {
        let Some(p) = open(h)? else {
            return Ok(true);
        };
        let mut sent = false;
        for w in windows().remove(&h.id).unwrap_or_default() {
            sent |= unsafe { PostMessageW(w, WM_CLOSE, 0, 0) } != 0;
        }
        if !sent {
            return Err(denied());
        }
        Ok(exited(&p, Duration::from_secs(6)))
    }

    pub fn stop_services(h: &Holder, names: &[String]) -> Result<bool, String> {
        let Some(p) = open(h)? else {
            return Ok(true);
        };
        let explain = |e: io::Error| match e.raw_os_error().map(|c| c as u32) {
            Some(ERROR_ACCESS_DENIED) => denied(),
            _ => format!("没能停止服务：{e}"),
        };
        unsafe {
            let manager = OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT);
            if manager.is_null() {
                return Err(explain(io::Error::last_os_error()));
            }
            let manager = Service(manager);
            for name in names {
                let s = OpenServiceW(manager.0, wide(name).as_ptr(), SERVICE_STOP);
                if s.is_null() {
                    return Err(explain(io::Error::last_os_error()));
                }
                let s = Service(s);
                let mut status: SERVICE_STATUS = std::mem::zeroed();
                if ControlService(s.0, SERVICE_CONTROL_STOP, &mut status) == 0 {
                    let e = io::Error::last_os_error();
                    if e.raw_os_error() != Some(ERROR_SERVICE_NOT_ACTIVE as i32) {
                        return Err(explain(e));
                    }
                }
            }
        }
        Ok(exited(&p, Duration::from_secs(10)))
    }

    pub fn kill(h: &Holder) -> Result<(), String> {
        // 先占住它，编号就不会在这期间换成别的进程。
        let Some(p) = open(h)? else {
            return Ok(());
        };
        let ended = unsafe {
            let k = OpenProcess(PROCESS_TERMINATE, 0, h.id);
            !k.is_null() && TerminateProcess(Handle(k).0, 1) != 0
        };
        // 正好自己退出时，结束它会失败，但结果是一样的。
        if exited(&p, Duration::from_secs(if ended { 5 } else { 0 })) {
            // 句柄在进程结束后稍晚一点才全部放开。
            std::thread::sleep(Duration::from_millis(100));
            Ok(())
        } else if ended {
            Err("它还没有完全退出，稍等一会儿再检查".into())
        } else {
            Err(denied())
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;

    pub fn users(_: &Path) -> Option<Vec<u32>> {
        None
    }
    pub fn programs() -> Vec<(u32, PathBuf)> {
        Vec::new()
    }
    pub fn describe(_: BTreeMap<u32, Vec<PathBuf>>) -> Vec<Holder> {
        Vec::new()
    }
    pub fn close_windows(_: &Holder) -> Result<bool, String> {
        Err("只能在 Windows 上使用".into())
    }
    pub fn stop_services(_: &Holder, _: &[String]) -> Result<bool, String> {
        Err("只能在 Windows 上使用".into())
    }
    pub fn kill(_: &Holder) -> Result<(), String> {
        Err("只能在 Windows 上使用".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_programs_are_never_closed() {
        let holder = |kind| Holder {
            id: u32::MAX,
            started: 1,
            name: "x".into(),
            publisher: String::new(),
            program: None,
            kind,
            window: true,
            files: Vec::new(),
        };
        for kind in [Kind::System, Kind::Explorer] {
            assert!(close(&holder(kind.clone())).is_err());
            assert!(kill(&holder(kind)).is_err());
        }
        assert!(is_system("lsass.exe") && !is_system("winword.exe"));
    }

    #[test]
    fn missing_files_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let gone = find(&[dir.path().join("没有这个")], &Progress::default());
        assert!(gone.gone && gone.holders.is_empty());
        let here = find(&[dir.path().to_owned()], &Progress::default());
        assert!(!here.gone);
    }
}
