//! 卸载功能用到的 Windows 接口。

use super::run::Running;
use super::system::{Hive, Key, RawValue, START_AUTO, Scheduled, System};
use crate::platform::{self, wide, wide_path};
use crate::software::{Origin, Registered};
use std::fs;
use std::io;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr::{null, null_mut};
use windows::ApplicationModel::{Package, PackageSignatureKind};
use windows::Management::Deployment::PackageManager;
use windows::core::HSTRING;
use windows_registry::{CURRENT_USER, LOCAL_MACHINE};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_CANCELLED, ERROR_ELEVATION_REQUIRED, ERROR_SERVICE_DOES_NOT_EXIST,
    ERROR_SERVICE_MARKED_FOR_DELETE, HANDLE,
};
use windows_sys::Win32::Security::{
    DuplicateTokenEx, SecurityImpersonation, TOKEN_ADJUST_DEFAULT, TOKEN_ADJUST_SESSIONID,
    TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE, TOKEN_QUERY, TokenPrimary,
};
use windows_sys::Win32::System::Services::{
    ChangeServiceConfig2W, ChangeServiceConfigW, CloseServiceHandle, ControlService, DeleteService,
    OpenSCManagerW, OpenServiceW, SC_HANDLE, SC_MANAGER_CONNECT, SERVICE_CHANGE_CONFIG,
    SERVICE_CONFIG_DELAYED_AUTO_START_INFO, SERVICE_CONTROL_STOP, SERVICE_DELAYED_AUTO_START_INFO,
    SERVICE_NO_CHANGE, SERVICE_STATUS, SERVICE_STOP,
};
use windows_sys::Win32::System::Threading::{
    CreateProcessWithTokenW, GetProcessId, LOGON_WITH_PROFILE, OpenProcess, OpenProcessToken,
    PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, STARTUPINFOW,
};
use windows_sys::Win32::UI::Shell::{
    SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetShellWindow, GetWindowThreadProcessId, SW_SHOWNORMAL,
};

const NO_WINDOW: u32 = 0x0800_0000;
const DELETE: u32 = 0x0001_0000;

fn root(hive: Hive) -> &'static windows_registry::Key {
    match hive {
        Hive::Machine => LOCAL_MACHINE,
        Hive::User => CURRENT_USER,
    }
}

fn plain(e: impl Into<io::Error>) -> io::Error {
    // 0x8007xxxx 的低 16 位才是系统错误码。
    let e = e.into();
    match e.raw_os_error() {
        Some(code) => io::Error::from_raw_os_error(code & 0xFFFF),
        None => e,
    }
}

/// 真实的系统。
pub struct Windows;

impl System for Windows {
    fn keys(&self, key: &Key) -> io::Result<Vec<String>> {
        let k = root(key.hive).open(&key.path).map_err(plain)?;
        Ok(k.keys().map_err(plain)?.collect())
    }

    fn values(&self, key: &Key) -> io::Result<Vec<RawValue>> {
        let k = root(key.hive).open(&key.path).map_err(plain)?;
        let values = k.values().map_err(plain)?;
        Ok(values
            .map(|(name, v)| RawValue {
                name,
                kind: v.ty().into(),
                data: v.to_vec(),
            })
            .collect())
    }

    fn value(&self, key: &Key, name: &str) -> Option<RawValue> {
        let v = root(key.hive).open(&key.path).ok()?.get_value(name).ok()?;
        Some(RawValue {
            name: name.to_owned(),
            kind: v.ty().into(),
            data: v.to_vec(),
        })
    }

    fn tasks(&self) -> Vec<Scheduled> {
        let Some(root) = tasks_dir() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut stack = vec![root.clone()];
        while let Some(dir) = stack.pop() {
            for e in fs::read_dir(&dir).into_iter().flatten().flatten() {
                let path = e.path();
                let Ok(name) = path.strip_prefix(&root) else {
                    continue;
                };
                if e.file_type().is_ok_and(|t| t.is_dir()) {
                    if name != Path::new("Microsoft") {
                        stack.push(path);
                    }
                } else if let Ok(xml) = fs::read(&path)
                    && let Some(task) = Scheduled::parse(format!(r"\{}", name.display()), &xml)
                {
                    out.push(task);
                }
            }
        }
        out
    }

    fn task_xml(&self, name: &str) -> io::Result<Vec<u8>> {
        let dir = tasks_dir().ok_or(io::ErrorKind::NotFound)?;
        fs::read(dir.join(name.trim_start_matches('\\')))
    }

    fn delete_key(&self, key: &Key) -> io::Result<()> {
        let (parent, name) = key.split().ok_or(io::ErrorKind::InvalidInput)?;
        let parent = root(key.hive)
            .options()
            .read()
            .write()
            .open(&parent.path)
            .map_err(plain)?;
        parent.remove_tree(name).map_err(plain)
    }

    fn delete_value(&self, key: &Key, name: &str) -> io::Result<()> {
        let k = root(key.hive)
            .options()
            .read()
            .write()
            .open(&key.path)
            .map_err(plain)?;
        k.remove_value(name).map_err(plain)
    }

    fn delete_service(&self, name: &str) -> io::Result<()> {
        let result = unsafe {
            let manager = OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT);
            if manager.is_null() {
                return Err(io::Error::last_os_error());
            }
            let service = OpenServiceW(manager, wide(name).as_ptr(), SERVICE_STOP | DELETE);
            let mut result = Ok(());
            if service.is_null() {
                result = Err(io::Error::last_os_error());
            } else {
                let mut status: SERVICE_STATUS = std::mem::zeroed();
                // 没有在运行时会失败，不影响删除。
                ControlService(service, SERVICE_CONTROL_STOP, &mut status);
                if DeleteService(service) == 0 {
                    let e = io::Error::last_os_error();
                    if e.raw_os_error() != Some(ERROR_SERVICE_MARKED_FOR_DELETE as i32) {
                        result = Err(e);
                    }
                }
                CloseServiceHandle(service);
            }
            CloseServiceHandle(manager);
            result
        };
        match result {
            // 从备份恢复后还没重启时，注册表里有登记，但系统还不认识这个服务。
            Err(e) if e.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST as i32) => self
                .delete_key(&Key::new(
                    Hive::Machine,
                    format!(r"SYSTEM\CurrentControlSet\Services\{name}"),
                )),
            result => result,
        }
    }

    fn delete_task(&self, name: &str) -> io::Result<()> {
        schtasks(&["/Delete", "/F", "/TN", name])
    }

    fn set_value(&self, key: &Key, value: &RawValue) -> io::Result<()> {
        let k = root(key.hive).create(&key.path).map_err(plain)?;
        k.set_bytes(&value.name, value.kind.into(), &value.data)
            .map_err(plain)
    }

    fn enable_task(&self, name: &str, on: bool) -> io::Result<()> {
        schtasks(&[
            "/Change",
            "/TN",
            name,
            if on { "/ENABLE" } else { "/DISABLE" },
        ])
    }

    fn set_service_start(&self, name: &str, start: u32, delayed: bool) -> io::Result<()> {
        let same = SERVICE_NO_CHANGE;
        let check = |ok: i32| match ok {
            0 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        };
        unsafe {
            let manager = OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT);
            check(!manager.is_null() as i32)?;
            let manager = Service(manager);
            let service = OpenServiceW(manager.0, wide(name).as_ptr(), SERVICE_CHANGE_CONFIG);
            check(!service.is_null() as i32)?;
            let service = Service(service);
            check(ChangeServiceConfigW(
                service.0,
                same,
                start,
                same,
                null(),
                null(),
                null_mut(),
                null(),
                null(),
                null(),
                null(),
            ))?;
            if start == START_AUTO {
                let info = SERVICE_DELAYED_AUTO_START_INFO {
                    fDelayedAutostart: delayed as i32,
                };
                let kind = SERVICE_CONFIG_DELAYED_AUTO_START_INFO;
                check(ChangeServiceConfig2W(
                    service.0,
                    kind,
                    (&raw const info).cast(),
                ))?;
            }
        }
        Ok(())
    }
}

struct Service(SC_HANDLE);

impl Drop for Service {
    fn drop(&mut self) {
        unsafe { CloseServiceHandle(self.0) };
    }
}

pub(crate) fn schtasks(args: &[&str]) -> io::Result<()> {
    let out = Command::new(system32("schtasks.exe")?)
        .args(args)
        .creation_flags(NO_WINDOW)
        .output()?;
    if out.status.success() {
        Ok(())
    } else {
        Err(io::ErrorKind::PermissionDenied.into())
    }
}

fn system32(name: &str) -> io::Result<PathBuf> {
    let windows = std::env::var_os("SystemRoot").ok_or(io::ErrorKind::NotFound)?;
    Ok(Path::new(&windows).join("System32").join(name))
}

fn tasks_dir() -> Option<PathBuf> {
    system32("Tasks").ok()
}

/// 运行卸载程序。`trusted` 为假时，它的命令可能被别的程序改过，不能带着管理员权限运行。
pub(super) fn launch(command: &str, trusted: bool) -> Result<Running, String> {
    let (program, args) = platform::uninstall_command(command).ok_or("卸载命令无法识别")?;
    if !program.is_file() {
        return Err(format!(
            "它的卸载程序已经不在了（{}），可以用“强制删除”",
            program.display()
        ));
    }
    let id = if platform::is_elevated() && !trusted {
        run_as_user(&program, &args)
    } else {
        run(&program, &args)
    };
    let explain = |e: io::Error| {
        match e.raw_os_error().map(|c| c as u32) {
        Some(ERROR_CANCELLED) => "没有获得管理员权限，已取消".to_owned(),
        Some(ERROR_ELEVATION_REQUIRED) => {
            "它只登记在当前用户名下，autofix 不会替它授予管理员权限。请在系统设置的“已安装的应用”里卸载"
                .to_owned()
        }
        _ => format!("无法启动卸载程序：{e}"),
    }
    };
    Ok(Running::watch(id.map_err(explain)?))
}

/// 返回进程编号，得不到时为 0。
fn run(program: &Path, args: &str) -> io::Result<u32> {
    let (file, args) = (wide_path(program)?, wide(args));
    let dir = wide_path(program.parent().unwrap_or(program))?;
    unsafe {
        let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
        info.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
        info.lpFile = file.as_ptr();
        info.lpParameters = args.as_ptr();
        info.lpDirectory = dir.as_ptr();
        info.nShow = SW_SHOWNORMAL;
        if ShellExecuteExW(&mut info) == 0 {
            return Err(io::Error::last_os_error());
        }
        if info.hProcess.is_null() {
            return Ok(0);
        }
        let id = GetProcessId(info.hProcess);
        CloseHandle(info.hProcess);
        Ok(id)
    }
}

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

/// 借用桌面（资源管理器）的身份运行，也就是普通权限。
fn run_as_user(program: &Path, args: &str) -> io::Result<u32> {
    let check = |ok: i32| match ok {
        0 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    };
    unsafe {
        let mut shell = 0;
        GetWindowThreadProcessId(GetShellWindow(), &mut shell);
        if shell == 0 {
            return Err(io::Error::other("没有找到桌面"));
        }
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, shell);
        check(!process.is_null() as i32)?;
        let process = Handle(process);
        let mut token = null_mut();
        check(OpenProcessToken(process.0, TOKEN_DUPLICATE, &mut token))?;
        let token = Handle(token);
        let access = TOKEN_QUERY
            | TOKEN_DUPLICATE
            | TOKEN_ASSIGN_PRIMARY
            | TOKEN_ADJUST_DEFAULT
            | TOKEN_ADJUST_SESSIONID;
        let mut primary = null_mut();
        check(DuplicateTokenEx(
            token.0,
            access,
            null(),
            SecurityImpersonation,
            TokenPrimary,
            &mut primary,
        ))?;
        let primary = Handle(primary);
        let file = wide_path(program)?;
        let mut line = wide(&format!("\"{}\" {args}", program.display()));
        let mut start: STARTUPINFOW = std::mem::zeroed();
        start.cb = size_of::<STARTUPINFOW>() as u32;
        let mut info: PROCESS_INFORMATION = std::mem::zeroed();
        check(CreateProcessWithTokenW(
            primary.0,
            LOGON_WITH_PROFILE,
            file.as_ptr(),
            line.as_mut_ptr(),
            0,
            null(),
            null(),
            &start,
            &mut info,
        ))?;
        CloseHandle(info.hThread);
        CloseHandle(info.hProcess);
        Ok(info.dwProcessId)
    }
}

/// 在注册表编辑器里打开这一项。编辑器启动时会回到上次看的位置，所以先改掉那个记录。
pub fn open_regedit(key: &Key) -> Result<(), String> {
    let applet = r"Software\Microsoft\Windows\CurrentVersion\Applets\Regedit";
    let set = |k: windows_registry::Key| k.set_string("LastKey", key.to_string());
    let open = || {
        CURRENT_USER.create(applet).and_then(set).map_err(plain)?;
        let windows = std::env::var_os("SystemRoot").ok_or(io::ErrorKind::NotFound)?;
        // /m 允许同时开几个，否则已经打开的窗口不会跳过去。
        run(&Path::new(&windows).join("regedit.exe"), "/m")
    };
    open()
        .map(|_| ())
        .map_err(|e| format!("无法打开注册表编辑器：{e}"))
}

/// 微软商店的应用，不含系统自带的组件。
pub fn store_apps() -> Vec<Registered> {
    let list = || -> windows::core::Result<Vec<Registered>> {
        let packages = PackageManager::new()?.FindPackagesByUserSecurityId(&HSTRING::new())?;
        Ok(packages.into_iter().filter_map(|p| store_app(&p)).collect())
    };
    list().unwrap_or_default()
}

/// 由商店更新、但属于系统的部分，卸载会影响 Windows 本身。
const SYSTEM_PACKAGES: &[&str] = &[
    "Microsoft.DesktopAppInstaller",
    "Microsoft.MicrosoftEdge",
    "Microsoft.SecHealthUI",
    "Microsoft.StorePurchaseApp",
    "Microsoft.WindowsStore",
    "MicrosoftWindows.",
];

fn store_app(p: &Package) -> Option<Registered> {
    if p.IsFramework().ok()?
        || p.IsResourcePackage().unwrap_or(false)
        || p.SignatureKind().ok()? == PackageSignatureKind::System
    {
        return None;
    }
    let id = p.Id().ok()?;
    let family = id.Name().ok()?.to_string();
    if SYSTEM_PACKAGES.iter().any(|s| family.starts_with(s)) {
        return None;
    }
    let v = id.Version().ok()?;
    let shown = |s: windows::core::Result<HSTRING>| {
        let s = s.ok()?.to_string();
        // 语言资源缺失时得到的是占位文字。
        (!s.is_empty() && !s.starts_with("ms-resource:")).then_some(s)
    };
    let path = p.InstalledPath().map(|p| PathBuf::from(p.to_string()));
    Some(Registered {
        name: shown(p.DisplayName()).unwrap_or(family),
        version: format!("{}.{}.{}.{}", v.Major, v.Minor, v.Build, v.Revision),
        publisher: shown(p.PublisherDisplayName()).unwrap_or_default(),
        location: path.ok().filter(|p| p.is_absolute()),
        installed: p.InstalledDate().ok().and_then(|t| {
            // 从 1601 年起，以 100 纳秒为单位。
            let secs = t.UniversalTime / 10_000_000 - 11_644_473_600;
            let time = chrono::DateTime::from_timestamp(secs, 0)?;
            Some(time.with_timezone(&chrono::Local).date_naive())
        }),
        trusted: true,
        origin: Origin::Store(id.FullName().ok()?.to_string()),
        ..Default::default()
    })
}

pub(super) fn remove_store_app(package: &str) -> Result<(), String> {
    let go = || -> windows::core::Result<Option<String>> {
        let done = PackageManager::new()?
            .RemovePackageAsync(&HSTRING::from(package))?
            .join()?;
        let failed = done.ExtendedErrorCode()?.is_err();
        Ok(failed.then(|| done.ErrorText().unwrap_or_default().to_string()))
    };
    match go() {
        Ok(None) => Ok(()),
        Ok(Some(e)) => Err(format!("商店应用卸载失败：{}", e.trim())),
        Err(e) => Err(format!("商店应用卸载失败：{}", e.message().trim())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 在真实的注册表里写入、备份、删除，再用系统自带的工具还原，前后必须一字不差。
    #[test]
    fn registry_backups_restore_exactly() {
        use crate::scan::Progress;
        use crate::software::Environment;
        use crate::uninstall::{Case, Leftover, Thing, remove};
        let name = format!("autofix 测试 {}", std::process::id());
        let key = Key::new(Hive::User, format!(r"SOFTWARE\{name}"));
        let k = CURRENT_USER.create(&key.path).unwrap();
        k.set_string("", r#"默认 "值" C:\x\"#).unwrap();
        k.set_string(r#"带"引号\的名称"#, "第一行\r\n第二行")
            .unwrap();
        k.set_u32("数字", 0x1234_abcd).unwrap();
        k.set_u64("大数", u64::MAX - 1).unwrap();
        k.set_expand_string("展开", r"%SystemRoot%\x").unwrap();
        k.set_multi_string("多行", &["a", "二"]).unwrap();
        let bytes: Vec<u8> = (0..=255).collect();
        k.set_bytes("字节", windows_registry::Type::Bytes, &bytes)
            .unwrap();
        k.set_bytes("空", windows_registry::Type::Bytes, &bytes[..0])
            .unwrap();
        k.create(r"下级\更下级").unwrap().set_u32("x", 1).unwrap();
        fn dump(key: &Key) -> Vec<(String, Vec<RawValue>)> {
            let mut values = Windows.values(key).unwrap();
            values.sort_by(|a, b| a.name.cmp(&b.name));
            let mut out = vec![(key.to_string(), values)];
            for n in Windows.keys(key).unwrap() {
                out.extend(dump(&key.child(&n)));
            }
            out
        }
        let before = dump(&key);
        assert_eq!(before.len(), 3);

        let t = tempfile::tempdir().unwrap();
        let case = Case {
            app: Registered {
                name: "测试/软件".into(),
                ..Default::default()
            },
            found: vec![Leftover {
                thing: Thing::Key(key.clone()),
                why: String::new(),
                sure: true,
                on: true,
                size: 0,
                files: 0,
            }],
        };
        let env = Environment::default();
        let out = remove(&[case], &env, &Windows, t.path(), &Progress::default());
        assert_eq!((out.entries, out.failed.len()), (1, 0), "{out:?}");
        assert!(!Windows.exists(&key));

        let file = fs::read_dir(t.path()).unwrap().next().unwrap().unwrap();
        let reg = system32("reg.exe").unwrap();
        let run = Command::new(reg).arg("import").arg(file.path()).output();
        assert!(run.unwrap().status.success());
        assert_eq!(dump(&key), before);
        Windows.delete_key(&key).unwrap();
    }
}
