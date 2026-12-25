//! 与操作系统打交道的部分：磁盘、权限、打开文件、回收站、移动、文件夹图标、软件安装记录。

use std::io;
use std::path::{Component, Path, PathBuf};

#[derive(Clone, Debug, Default)]
pub struct Drive {
    /// 例如 `C:\`。
    pub root: String,
    pub label: String,
    pub fs: String,
    pub total: u64,
    pub free: u64,
    pub fixed: bool,
}

pub fn default_roots() -> Vec<String> {
    drives()
        .into_iter()
        .filter(|d| d.fixed)
        .map(|d| d.root)
        .collect()
}

fn same_component(a: Component<'_>, b: Component<'_>) -> bool {
    if cfg!(windows) {
        a.as_os_str().to_string_lossy().to_lowercase()
            == b.as_os_str().to_string_lossy().to_lowercase()
    } else {
        a == b
    }
}

/// `path` 等于 `base` 或在它下面。Windows 上不区分大小写。
pub fn is_within(path: &Path, base: &Path) -> bool {
    let mut p = path.components();
    base.components()
        .all(|b| p.next().is_some_and(|c| same_component(c, b)))
}

pub fn same_path(a: &Path, b: &Path) -> bool {
    is_within(a, b) && is_within(b, a)
}

/// 整理功能不允许触碰的位置，返回原因。
pub fn protected_reason(path: &Path) -> Option<&'static str> {
    if path.parent().is_none() {
        return Some("不能直接整理整个磁盘，请选择其中的文件夹");
    }
    if dirs::home_dir().is_some_and(|h| is_within(&h, path)) {
        return Some(
            "这是用户主目录或其上级，里面有系统和软件的数据，请选择其中的“下载”“桌面”等文件夹",
        );
    }
    let system: &[&str] = if cfg!(windows) {
        &[
            "SystemRoot",
            "ProgramFiles",
            "ProgramFiles(x86)",
            "ProgramData",
            "APPDATA",
            "LOCALAPPDATA",
        ]
    } else {
        &[]
    };
    let inside_system = system
        .iter()
        .filter_map(std::env::var_os)
        .any(|dir| !dir.is_empty() && is_within(path, Path::new(&dir)));
    let unix_system = cfg!(unix)
        && [
            "/usr", "/etc", "/bin", "/lib", "/var/lib", "/proc", "/sys", "/dev", "/boot",
        ]
        .iter()
        .any(|d| is_within(path, Path::new(d)));
    if inside_system || unix_system {
        return Some("这是系统或软件目录，移动其中的文件会导致程序无法运行");
    }
    None
}

/// 整理页的快捷位置。
pub fn common_folders() -> Vec<(&'static str, PathBuf)> {
    [
        ("下载", dirs::download_dir()),
        ("桌面", dirs::desktop_dir()),
        ("文档", dirs::document_dir()),
        ("图片", dirs::picture_dir()),
    ]
    .into_iter()
    .filter_map(|(n, p)| Some((n, p?)))
    .filter(|(_, p)| p.is_dir())
    .collect()
}

pub fn open(path: &Path) -> Result<(), String> {
    // 以管理员身份运行时直接打开会让目标程序也获得管理员权限，
    // 交给已经在运行的资源管理器去打开，就仍是普通权限。
    #[cfg(windows)]
    if is_elevated() {
        let windir = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        return std::process::Command::new(Path::new(&windir).join("explorer.exe"))
            .arg(path)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("打开失败：{e}"));
    }
    opener::open(path).map_err(|e| format!("打开失败：{e}"))
}

pub fn reveal(path: &Path) -> Result<(), String> {
    opener::reveal(path).map_err(|e| format!("无法在资源管理器中显示：{e}"))
}

pub fn move_to_trash(paths: &[PathBuf]) -> Result<(), String> {
    trash::delete_all(paths).map_err(|e| format!("移到回收站失败：{e}"))
}

pub fn pick_folder(start: Option<&Path>) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let mut dialog = rfd::FileDialog::new().set_title("选择文件夹");
        if let Some(p) = start {
            dialog = dialog.set_directory(p);
        }
        dialog.pick_folder()
    }
    #[cfg(not(windows))]
    {
        let _ = start;
        None
    }
}

/// 移动文件，目标已存在时返回 `AlreadyExists` 而不是覆盖。
pub fn move_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    imp::move_no_replace(from, to)
}

pub use imp::{
    drives, environment, is_elevated, open_volume, prepare_process, restart_elevated,
    set_folder_icon,
};

const ICON_NOTE: &str = "由 autofix 整理";

/// 撤销 [`set_folder_icon`]，只删除由本程序写入的设置。
pub fn clear_folder_icon(dir: &Path) {
    let ini = dir.join("desktop.ini");
    let ours = std::fs::read(&ini).is_ok_and(|b| {
        let units: Vec<u16> = b
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&units).contains(ICON_NOTE)
    });
    if ours && std::fs::remove_file(&ini).is_ok() {
        imp::unmark_folder(dir);
    }
}

/// 从命令行里取出程序路径，例如 `"C:\\x\\a.exe" -run` 或 `C:\\x\\a.exe,0`。
#[cfg_attr(not(windows), allow(dead_code))]
fn program_in(command: &str) -> Option<PathBuf> {
    let c = command.trim().trim_start_matches(r"\??\");
    let c = match c.strip_prefix('"') {
        Some(rest) => rest.split('"').next()?,
        None => {
            let end = c.to_ascii_lowercase().find(".exe")? + 4;
            c.get(..end)?
        }
    };
    // `%ProgramFiles%\...` 这类写法先展开环境变量。
    let c = match c.strip_prefix('%').and_then(|r| r.split_once('%')) {
        Some((var, rest)) => format!("{}{rest}", std::env::var(var).ok()?),
        None => c.to_owned(),
    };
    let p = PathBuf::from(c);
    p.is_absolute().then_some(p)
}

#[cfg(windows)]
mod imp {
    use super::*;
    use crate::category::Category;
    use crate::software::{self, Environment, Holder, Registered};
    use std::fs::{self, File};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::ptr::{null, null_mut};
    use windows_registry::{CURRENT_USER, Key, LOCAL_MACHINE};
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Globalization::{CP_ACP, MultiByteToWideChar};
    use windows_sys::Win32::Security::{
        GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_SYSTEM, GetDiskFreeSpaceExW,
        GetDriveTypeW, GetFileAttributesW, GetLogicalDrives, GetVolumeInformationW,
        INVALID_FILE_ATTRIBUTES, MOVEFILE_COPY_ALLOWED, MOVEFILE_WRITE_THROUGH, MoveFileExW,
        SetFileAttributesW,
    };
    use windows_sys::Win32::System::Diagnostics::Debug::{SEM_FAILCRITICALERRORS, SetErrorMode};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_FIXED: u32 = 3;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    /// 超过 260 个字符的路径需要 `\\?\` 前缀才能传给 Win32 API。
    fn wide_path(path: &Path) -> io::Result<Vec<u16>> {
        let abs = std::path::absolute(path)?;
        let mut w: Vec<u16> = abs.as_os_str().encode_wide().collect();
        let starts = |p: &str| w.iter().copied().take(p.len()).eq(p.encode_utf16());
        if w.len() >= 240 && !starts(r"\\?\") {
            let (prefix, skip) = if starts(r"\\") {
                (r"\\?\UNC\", 2)
            } else {
                (r"\\?\", 0)
            };
            w = prefix
                .encode_utf16()
                .chain(w[skip..].iter().copied())
                .collect();
        }
        w.push(0);
        Ok(w)
    }

    fn from_wide(buf: &[u16]) -> String {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..end])
    }

    /// 读卡器没有插卡时，让系统返回错误而不是弹出“请插入磁盘”。
    pub fn prepare_process() {
        unsafe { SetErrorMode(SEM_FAILCRITICALERRORS) };
    }

    pub fn drives() -> Vec<Drive> {
        let mask = unsafe { GetLogicalDrives() };
        (0..26u8)
            .filter(|i| mask & (1 << i) != 0)
            .filter_map(|i| {
                let root = format!("{}:\\", (b'A' + i) as char);
                let w = wide(&root);
                let kind = unsafe { GetDriveTypeW(w.as_ptr()) };
                if kind != DRIVE_FIXED && kind != DRIVE_REMOVABLE {
                    return None;
                }
                let (mut label, mut fs) = ([0u16; 64], [0u16; 32]);
                let ok = unsafe {
                    GetVolumeInformationW(
                        w.as_ptr(),
                        label.as_mut_ptr(),
                        label.len() as u32,
                        null_mut(),
                        null_mut(),
                        null_mut(),
                        fs.as_mut_ptr(),
                        fs.len() as u32,
                    )
                };
                if ok == 0 {
                    return None;
                }
                let (mut total, mut free) = (0u64, 0u64);
                unsafe { GetDiskFreeSpaceExW(w.as_ptr(), null_mut(), &mut total, &mut free) };
                Some(Drive {
                    root,
                    label: from_wide(&label),
                    fs: from_wide(&fs),
                    total,
                    free,
                    fixed: kind == DRIVE_FIXED,
                })
            })
            .collect()
    }

    pub fn is_elevated() -> bool {
        unsafe {
            let mut token: HANDLE = null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return false;
            }
            let mut info = TOKEN_ELEVATION { TokenIsElevated: 0 };
            let mut len = 0u32;
            let ok = GetTokenInformation(
                token,
                TokenElevation,
                (&raw mut info).cast(),
                size_of::<TOKEN_ELEVATION>() as u32,
                &mut len,
            );
            CloseHandle(token);
            ok != 0 && info.TokenIsElevated != 0
        }
    }

    /// 弹出 UAC 并启动一个管理员权限的新实例；返回 false 表示用户取消。
    pub fn restart_elevated() -> bool {
        let Ok(exe) = std::env::current_exe().and_then(|p| wide_path(&p)) else {
            return false;
        };
        let verb = wide("runas");
        let r = unsafe {
            ShellExecuteW(
                null_mut(),
                verb.as_ptr(),
                exe.as_ptr(),
                null(),
                null(),
                SW_SHOWNORMAL,
            )
        };
        r as usize > 32
    }

    /// 打开 `C:\` 对应的卷设备用于读取 MFT。只有整盘的 NTFS 根路径才可以。
    pub fn open_volume(root: &str) -> Option<io::Result<File>> {
        let b = root.as_bytes();
        if b.len() != 3 || !b[0].is_ascii_alphabetic() || &b[1..] != b":\\" || !is_elevated() {
            return None;
        }
        if !drives()
            .iter()
            .any(|d| d.root.eq_ignore_ascii_case(root) && d.fs == "NTFS")
        {
            return None;
        }
        Some(File::open(format!(r"\\.\{}:", b[0] as char)))
    }

    pub fn move_no_replace(from: &Path, to: &Path) -> io::Result<()> {
        let (f, t) = (wide_path(from)?, wide_path(to)?);
        let ok = unsafe {
            MoveFileExW(
                f.as_ptr(),
                t.as_ptr(),
                MOVEFILE_COPY_ALLOWED | MOVEFILE_WRITE_THROUGH,
            )
        };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn change_readonly(dir: &Path, on: bool) {
        let Ok(w) = wide_path(dir) else { return };
        unsafe {
            let old = GetFileAttributesW(w.as_ptr());
            if old != INVALID_FILE_ATTRIBUTES {
                let new = if on {
                    old | FILE_ATTRIBUTE_READONLY
                } else {
                    old & !FILE_ATTRIBUTE_READONLY
                };
                SetFileAttributesW(w.as_ptr(), new);
            }
        }
    }

    /// 写入 desktop.ini 指定系统自带的图标。文件夹已有自己的设置时不改动，返回 false。
    pub fn set_folder_icon(dir: &Path, category: Category) -> bool {
        // 这些编号是 Windows 自己给“图片”“视频”等库文件夹使用的图标。
        let icon = match category {
            Category::Image => r"%SystemRoot%\system32\imageres.dll,-113",
            Category::Video => r"%SystemRoot%\system32\imageres.dll,-189",
            Category::Audio => r"%SystemRoot%\system32\imageres.dll,-108",
            Category::Document => r"%SystemRoot%\system32\imageres.dll,-112",
            Category::Archive => r"%SystemRoot%\system32\zipfldr.dll,0",
            Category::Program => r"%SystemRoot%\system32\shell32.dll,-3",
            _ => return false,
        };
        let text =
            format!("\u{feff}[.ShellClassInfo]\r\nIconResource={icon}\r\nInfoTip={ICON_NOTE}\r\n");
        let bytes: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let created = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .attributes(FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM)
            .open(dir.join("desktop.ini"))
            .and_then(|mut f| io::Write::write_all(&mut f, &bytes));
        if created.is_err() {
            return false;
        }
        // 资源管理器只对带只读属性的文件夹读取 desktop.ini，这不影响往里面存文件。
        change_readonly(dir, true);
        true
    }

    pub fn unmark_folder(dir: &Path) {
        change_readonly(dir, false);
    }

    fn ansi(bytes: &[u8]) -> String {
        let mut out = vec![0u16; bytes.len() + 1];
        let n = unsafe {
            MultiByteToWideChar(
                CP_ACP,
                0,
                bytes.as_ptr(),
                bytes.len() as i32,
                out.as_mut_ptr(),
                out.len() as i32,
            )
        };
        String::from_utf16_lossy(&out[..n.max(0) as usize])
    }

    fn subkeys(parent: &Key, path: &str) -> Vec<(String, Key)> {
        let Ok(key) = parent.open(path) else {
            return Vec::new();
        };
        let Ok(names) = key.keys() else {
            return Vec::new();
        };
        names
            .filter_map(|n| key.open(&n).ok().map(|k| (n, k)))
            .collect()
    }

    fn installed() -> Vec<Registered> {
        const UNINSTALL: &str = r"Microsoft\Windows\CurrentVersion\Uninstall";
        let sources = [
            (LOCAL_MACHINE, format!(r"SOFTWARE\{UNINSTALL}")),
            (LOCAL_MACHINE, format!(r"SOFTWARE\WOW6432Node\{UNINSTALL}")),
            (CURRENT_USER, format!(r"SOFTWARE\{UNINSTALL}")),
        ];
        let mut out = Vec::new();
        for (root, path) in sources {
            for (_, k) in subkeys(root, &path) {
                let text = |n: &str| k.get_string(n).unwrap_or_default().trim().to_owned();
                let name = text("DisplayName");
                // 系统组件和补丁不会出现在“已安装的应用”里，这里同样略过。
                if name.is_empty()
                    || k.get_u32("SystemComponent").unwrap_or(0) == 1
                    || !text("ParentKeyName").is_empty()
                {
                    continue;
                }
                let given = PathBuf::from(text("InstallLocation").trim_matches('"'));
                let usable = |p: &PathBuf| p.is_absolute() && p.parent().is_some();
                let location = Some(given).filter(usable).or_else(|| {
                    // 很多软件不写安装位置，从图标或卸载程序所在的文件夹推断。
                    ["DisplayIcon", "UninstallString"]
                        .iter()
                        .filter_map(|n| program_in(&text(n)))
                        .filter_map(|p| p.parent().map(Path::to_owned))
                        .filter(usable)
                        .find(|p| {
                            let windows = std::env::var_os("SystemRoot").unwrap_or_default();
                            !is_within(p, Path::new(&windows))
                                && !p.iter().any(|c| c.eq_ignore_ascii_case("Package Cache"))
                        })
                });
                out.push(Registered {
                    name,
                    version: text("DisplayVersion"),
                    publisher: text("Publisher"),
                    location,
                    size: k.get_u32("EstimatedSize").unwrap_or(0) as u64 * 1024,
                });
            }
        }
        out
    }

    fn holders() -> Vec<(PathBuf, Holder)> {
        let mut out = Vec::new();
        for (_, k) in subkeys(LOCAL_MACHINE, r"SYSTEM\CurrentControlSet\Services") {
            if let Some(p) = k.get_string("ImagePath").ok().and_then(|c| program_in(&c)) {
                out.push((p, Holder::Service));
            }
        }
        const RUN: &str = r"Microsoft\Windows\CurrentVersion\Run";
        for (root, path) in [
            (LOCAL_MACHINE, format!(r"SOFTWARE\{RUN}")),
            (LOCAL_MACHINE, format!(r"SOFTWARE\WOW6432Node\{RUN}")),
            (CURRENT_USER, format!(r"SOFTWARE\{RUN}")),
        ] {
            let Ok(key) = root.open(&path) else { continue };
            let Ok(values) = key.values() else { continue };
            for (_, v) in values {
                if let Some(p) = String::try_from(v).ok().and_then(|c| program_in(&c)) {
                    out.push((p, Holder::Startup));
                }
            }
        }
        out
    }

    fn shortcuts() -> Vec<(String, PathBuf)> {
        let env = |n: &str| std::env::var_os(n).map(PathBuf::from);
        let mut stack: Vec<PathBuf> = [
            dirs::desktop_dir(),
            env("PUBLIC").map(|p| p.join("Desktop")),
            env("APPDATA").map(|p| p.join(r"Microsoft\Windows\Start Menu")),
            env("ProgramData").map(|p| p.join(r"Microsoft\Windows\Start Menu")),
            env("APPDATA")
                .map(|p| p.join(r"Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar")),
        ]
        .into_iter()
        .flatten()
        .collect();
        let desktops: Vec<PathBuf> = stack.iter().take(2).cloned().collect();
        let mut out = Vec::new();
        while let Some(dir) = stack.pop() {
            for e in fs::read_dir(&dir).into_iter().flatten().flatten() {
                let path = e.path();
                if e.file_type().is_ok_and(|t| t.is_dir()) {
                    // 桌面上的普通文件夹可能很大，只看第一层。
                    if !desktops.iter().any(|d| is_within(&path, d)) {
                        stack.push(path);
                    }
                } else if path
                    .extension()
                    .is_some_and(|x| x.eq_ignore_ascii_case("lnk"))
                    && let Ok(data) = fs::read(&path)
                    && let Some(target) = software::link_target(&data, ansi)
                {
                    let name = path.file_stem().unwrap_or_default().to_string_lossy();
                    out.push((name.into_owned(), target));
                }
            }
        }
        out
    }

    /// 收集安装记录、服务、开机启动项和快捷方式。耗时通常不到一秒，应在后台线程调用。
    pub fn environment() -> Environment {
        let dir = |n: &str| {
            std::env::var_os(n)
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
        };
        Environment {
            registered: installed(),
            holders: holders(),
            shortcuts: shortcuts(),
            windows: dir("SystemRoot"),
            install_dirs: [
                "ProgramFiles",
                "ProgramFiles(x86)",
                "ProgramW6432",
                "ProgramData",
                "APPDATA",
                "LOCALAPPDATA",
            ]
            .into_iter()
            .filter_map(dir)
            .collect(),
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;
    use crate::category::Category;
    use crate::software::Environment;
    use std::fs::{self, File};

    pub fn prepare_process() {}

    pub fn environment() -> Environment {
        Environment::default()
    }

    pub fn set_folder_icon(_dir: &Path, _category: Category) -> bool {
        false
    }

    pub fn unmark_folder(_dir: &Path) {}

    pub fn drives() -> Vec<Drive> {
        Vec::new()
    }

    pub fn is_elevated() -> bool {
        false
    }

    pub fn restart_elevated() -> bool {
        false
    }

    pub fn open_volume(_root: &str) -> Option<io::Result<File>> {
        None
    }

    pub fn move_no_replace(from: &Path, to: &Path) -> io::Result<()> {
        // 硬链接在目标已存在时会失败，正好得到“不覆盖”的语义。
        match fs::hard_link(from, to) {
            Ok(()) => fs::remove_file(from),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(e),
            Err(_) if to.try_exists()? => Err(io::ErrorKind::AlreadyExists.into()),
            Err(_) => fs::rename(from, to).or_else(|_| {
                fs::copy(from, to)?;
                fs::remove_file(from)
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn containment() {
        assert!(is_within(Path::new("/a/b"), Path::new("/a")));
        assert!(!is_within(Path::new("/ab"), Path::new("/a")));
        assert!(same_path(Path::new("/a/b/"), Path::new("/a/b")));
        if cfg!(windows) {
            assert!(is_within(Path::new("c:\\USERS\\x"), Path::new("C:\\Users")));
        }
    }

    #[test]
    fn never_overwrites() {
        let t = tempfile::tempdir().unwrap();
        let (a, b, c) = (t.path().join("a"), t.path().join("b"), t.path().join("c"));
        fs::write(&a, "A").unwrap();
        fs::write(&b, "B").unwrap();
        assert_eq!(
            move_no_replace(&a, &b).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(&b).unwrap(), b"B");
        move_no_replace(&a, &c).unwrap();
        assert!(!a.exists());
        assert_eq!(fs::read(&c).unwrap(), b"A");
    }

    #[test]
    fn long_paths_can_be_moved() {
        let t = tempfile::tempdir().unwrap();
        let deep = t
            .path()
            .join("x".repeat(120))
            .join("y".repeat(120))
            .join("z".repeat(60));
        fs::create_dir_all(&deep).unwrap();
        let from = t.path().join("f");
        fs::write(&from, "1").unwrap();
        move_no_replace(&from, &deep.join("f")).unwrap();
        assert!(deep.join("f").exists());
    }

    #[test]
    fn finds_the_program_in_a_command() {
        let exe = if cfg!(windows) {
            r"C:\My App\a.exe"
        } else {
            "/My App/a.exe"
        };
        for c in [
            exe.to_owned(),
            format!("\"{exe}\" --minimized"),
            format!("{exe} /background"),
            format!("{exe},0"),
        ] {
            assert_eq!(program_in(&c), Some(PathBuf::from(exe)), "{c}");
        }
        for c in ["", "MsiExec.exe /X{1234}", "\"", "rundll32 x"] {
            assert_eq!(program_in(c), None, "{c}");
        }
    }

    /// 在真实的 Windows 上检查：图标设置能写入，也能完整撤销。
    #[test]
    #[cfg(windows)]
    fn folder_icons_can_be_undone() {
        use crate::category::Category;
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("图片");
        fs::create_dir(&dir).unwrap();
        assert!(set_folder_icon(&dir, Category::Image));
        assert!(!set_folder_icon(&dir, Category::Image));
        assert!(!set_folder_icon(&dir, Category::Other));
        fs::write(dir.join("a.txt"), "可以正常写入").unwrap();
        fs::remove_file(dir.join("a.txt")).unwrap();
        clear_folder_icon(&dir);
        fs::remove_dir(&dir).unwrap();
        // 用户自己的设置不能动。
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("desktop.ini"), "[.ShellClassInfo]").unwrap();
        assert!(!set_folder_icon(&dir, Category::Image));
        clear_folder_icon(&dir);
        assert!(dir.join("desktop.ini").exists());
    }

    #[test]
    #[cfg(windows)]
    fn reads_the_real_environment() {
        let env = environment();
        assert!(env.windows.is_some() && !env.holders.is_empty());
        assert!(env.registered.iter().all(|r| !r.name.is_empty()));
    }

    #[test]
    fn system_locations_are_protected() {
        assert!(protected_reason(&dirs::home_dir().unwrap()).is_some());
        assert!(protected_reason(&dirs::home_dir().unwrap().join("Downloads")).is_none());
        let (root, system) = if cfg!(windows) {
            ("C:\\", "C:\\Windows\\System32")
        } else {
            ("/", "/usr/lib")
        };
        assert!(protected_reason(Path::new(root)).is_some());
        assert!(protected_reason(Path::new(system)).is_some());
    }
}
