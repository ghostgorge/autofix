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

/// 右下角通知的结果。
#[derive(Clone, Copy, Default, Debug)]
pub struct Notice {
    /// 系统接受了。
    pub added: bool,
    /// 真的弹出来过；用户关掉通知或打开勿扰时不会弹。
    pub shown: bool,
    pub clicked: bool,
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
    trash::delete_all(paths).map_err(|e| trash_error(&e))
}

/// 放不进回收站时，文件会留在原处，不会被直接删除。
fn trash_error(e: &trash::Error) -> String {
    let (code, text) = match e {
        trash::Error::Os { code, description } => (*code as u32, description.clone()),
        e => (0, e.to_string()),
    };
    let has = |parts: &[&str]| parts.iter().any(|p| text.contains(p));
    if has(&["too large"]) {
        "比回收站的容量还大，仍在原处。确定不要的话，请在资源管理器里按 Shift+Delete 删除".into()
    } else if has(&["not available on this drive", "could not be found"]) {
        "这个磁盘没有回收站，文件仍在原处".into()
    } else if code == 0x8007_0020 || has(&["in use by another process"]) {
        "正在被其他程序使用，仍在原处。关闭相关程序后再试".into()
    } else if code == 0x8007_0005 || has(&["access denied", "requires elevation"]) {
        "没有权限移动它，仍在原处".into()
    } else if has(&["too deep", "too long"]) {
        "文件夹层数太多、路径太长，放不进回收站，仍在原处".into()
    } else if code != 0 {
        format!("没能移到回收站，仍在原处（错误代码 {code:#010X}）")
    } else {
        format!("没能移到回收站，仍在原处：{text}")
    }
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

pub fn pick_file() -> Option<PathBuf> {
    #[cfg(windows)]
    return rfd::FileDialog::new().set_title("选择文件").pick_file();
    #[cfg(not(windows))]
    None
}

/// 移动文件，目标已存在时返回 `AlreadyExists` 而不是覆盖。
pub fn move_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    imp::move_no_replace(from, to)
}

/// 把 `C:\x\a.exe,0` 拆成文件和图标序号。只接受本地磁盘上的文件，网络位置会让系统去登录别人的电脑。
#[cfg_attr(not(windows), allow(dead_code))]
fn icon_source(text: &str) -> Option<(PathBuf, i32)> {
    let text = expand(text.trim());
    let (file, index) = match text.rsplit_once(',') {
        Some((f, n)) if n.trim().parse::<i32>().is_ok() => (f, n.trim().parse().ok()?),
        _ => (text.as_str(), 0),
    };
    let path = PathBuf::from(file.trim().trim_matches('"'));
    let local = path.is_absolute() && !path.to_string_lossy().starts_with(r"\\");
    local.then_some((path, index))
}

/// 选择保存位置，可以存成网页或表格。
pub fn pick_save(name: &str) -> Option<PathBuf> {
    #[cfg(windows)]
    return rfd::FileDialog::new()
        .set_title("保存清单")
        .add_filter("网页", &["html"])
        .add_filter("表格（Excel、WPS）", &["csv"])
        .set_file_name(name)
        .save_file()
        // 没有写扩展名时按网页保存。
        .map(|p| match p.extension() {
            Some(_) => p,
            None => p.with_extension("html"),
        });
    #[cfg(not(windows))]
    {
        let _ = name;
        None
    }
}

pub use imp::{
    DirGuard, about, can_elevate, drives, empty_recycle_bin, environment, icon, in_use,
    is_elevated, notify, open_volume, prepare_process, processes, recycle_bin, restart_elevated,
    running_in, schedule, set_context_menu, set_folder_icon, update_pending,
};
#[cfg(windows)]
pub use imp::{program_of, uninstall_command, wide, wide_path};

/// 解析掉路径里的联接点和短文件名，得到真实位置。网络位置返回 `None`。
pub fn real_path(path: &Path) -> Option<PathBuf> {
    let p = std::fs::canonicalize(path).ok()?;
    if !cfg!(windows) {
        return Some(p);
    }
    let text = p.to_str()?;
    let plain = text.strip_prefix(r"\\?\").unwrap_or(text);
    (plain.as_bytes().get(1) == Some(&b':')).then(|| PathBuf::from(plain))
}

/// 链接、联接点等指向别处的条目。它们背后是别人的文件，清理时既不进入也不删除。
pub fn is_reparse(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    meta.file_type().is_symlink()
}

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
        // 别的程序正开着它时，要等对方关闭才真正消失，在那之前文件夹删不掉。
        let gone =
            || matches!(ini.symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound);
        for _ in 0..20 {
            if gone() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}

/// 从命令行里取出程序路径，例如 `"C:\x\a.exe" -run` 或 `C:\x\a.exe,0`。
pub fn program_in(command: &str) -> Option<PathBuf> {
    split_command(command).map(|c| c.0)
}

/// 把命令行拆成程序路径和参数。
pub fn split_command(command: &str) -> Option<(PathBuf, &str)> {
    let c = command.trim().trim_start_matches(r"\??\");
    let (program, args) = match c.strip_prefix('"') {
        Some(rest) => rest.split_once('"').unwrap_or((rest, "")),
        None => c.split_at_checked(c.to_ascii_lowercase().find(".exe")? + 4)?,
    };
    let p = PathBuf::from(expand(program));
    p.is_absolute().then_some((p, args.trim()))
}

/// 展开 `%ProgramFiles%\...` 这类写法里的环境变量，不认识的原样保留。
pub fn expand(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some((before, tail)) = rest.split_once('%') {
        out.push_str(before);
        match tail.split_once('%') {
            Some((var, after)) if !var.is_empty() && std::env::var(var).is_ok() => {
                out.push_str(&std::env::var(var).unwrap_or_default());
                rest = after;
            }
            _ => {
                out.push('%');
                rest = tail;
            }
        }
    }
    out + rest
}

/// 用浏览器打开网址。网址可能来自软件自己的登记，只接受普通网页。
pub fn open_url(url: &str) -> Result<(), String> {
    let web = url.starts_with("https://") || url.starts_with("http://");
    if !web || url.contains(|c: char| c.is_whitespace() || c.is_control() || c == '"') {
        return Err("网址不正确".into());
    }
    open(Path::new(url))
}

/// 程序文件自带的说明。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct About {
    pub description: String,
    pub company: String,
}

/// 一个正在运行的进程。
#[derive(Clone, Debug)]
pub struct Process {
    pub id: u32,
    pub parent: u32,
    /// 程序文件名，小写。
    pub name: String,
}

/// 正在运行的程序文件名，小写。
pub fn running() -> std::collections::HashSet<String> {
    processes().into_iter().map(|p| p.name).collect()
}

#[cfg(windows)]
mod imp {
    use super::*;
    use crate::category::Category;
    use crate::software::{self, Environment, Holder, Origin, Registered, Shortcut};
    use crate::uninstall::{self, Hive};
    use chrono::NaiveDate;
    use std::fs::{self, File};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::ptr::{null, null_mut};
    use windows_registry::{CURRENT_USER, Key, LOCAL_MACHINE};
    use windows_sys::Win32::Foundation::{
        CloseHandle, HANDLE, HWND, INVALID_HANDLE_VALUE, LPARAM, LRESULT, WPARAM,
    };
    use windows_sys::Win32::Globalization::{CP_ACP, MultiByteToWideChar};
    use windows_sys::Win32::Graphics::Gdi::{
        BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
        DeleteDC, DeleteObject, GdiFlush, SelectObject,
    };
    use windows_sys::Win32::Security::{
        GetTokenInformation, TOKEN_ELEVATION, TOKEN_ELEVATION_TYPE, TOKEN_INFORMATION_CLASS,
        TOKEN_QUERY, TokenElevation, TokenElevationType, TokenElevationTypeLimited,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_SYSTEM,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_LIST_DIRECTORY,
        FILE_SHARE_READ, FILE_SHARE_WRITE, GetDiskFreeSpaceExW, GetDriveTypeW, GetFileAttributesW,
        GetFileVersionInfoSizeW, GetFileVersionInfoW, GetLogicalDrives, GetVolumeInformationW,
        INVALID_FILE_ATTRIBUTES, MOVEFILE_COPY_ALLOWED, MOVEFILE_WRITE_THROUGH, MoveFileExW,
        SetFileAttributesW, VerQueryValueW,
    };
    use windows_sys::Win32::System::Diagnostics::Debug::{SEM_FAILCRITICALERRORS, SetErrorMode};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows_sys::Win32::UI::Shell::{
        SHERB_NOCONFIRMATION, SHERB_NOPROGRESSUI, SHERB_NOSOUND, SHEmptyRecycleBinW, SHQUERYRBINFO,
        SHQueryRecycleBinW, ShellExecuteW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DI_NORMAL, DestroyIcon, DrawIconEx, HICON, PrivateExtractIconsW, SW_SHOWNORMAL,
    };

    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_FIXED: u32 = 3;

    pub fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    /// 超过 260 个字符的路径需要 `\\?\` 前缀才能传给 Win32 API。
    pub fn wide_path(path: &Path) -> io::Result<Vec<u16>> {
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

    fn token_info<T: Default>(class: TOKEN_INFORMATION_CLASS) -> Option<T> {
        unsafe {
            let mut token: HANDLE = null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return None;
            }
            let mut info = T::default();
            let mut len = 0u32;
            let ok = GetTokenInformation(
                token,
                class,
                (&raw mut info).cast(),
                size_of::<T>() as u32,
                &mut len,
            );
            CloseHandle(token);
            (ok != 0).then_some(info)
        }
    }

    pub fn is_elevated() -> bool {
        token_info::<TOKEN_ELEVATION>(TokenElevation).is_some_and(|i| i.TokenIsElevated != 0)
    }

    /// 当前用户是管理员，只是这个进程还没有提升权限。标准用户提权会换成另一个账户，
    /// 看到的就不是自己的“下载”“桌面”，所以不自动提权。
    pub fn can_elevate() -> bool {
        token_info::<TOKEN_ELEVATION_TYPE>(TokenElevationType) == Some(TokenElevationTypeLimited)
    }

    fn shell_execute(verb: Option<&str>, file: &Path, args: &str) -> io::Result<()> {
        let file = wide_path(file)?;
        let verb = verb.map(wide);
        let args = wide(args);
        let r = unsafe {
            ShellExecuteW(
                null_mut(),
                verb.as_ref().map_or(null(), |v| v.as_ptr()),
                file.as_ptr(),
                args.as_ptr(),
                null(),
                SW_SHOWNORMAL,
            )
        };
        if r as usize > 32 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// 弹出 UAC 并以管理员权限启动一个新实例；返回 false 表示用户取消。
    pub fn restart_elevated(args: &str) -> bool {
        std::env::current_exe().is_ok_and(|exe| shell_execute(Some("runas"), &exe, args).is_ok())
    }

    /// 把注册表里的卸载命令拆成程序和参数，形如 `"C:\x\unins000.exe" /S` 或 `MsiExec.exe /I{…}`。
    pub fn uninstall_command(command: &str) -> Option<(PathBuf, String)> {
        let command = command.trim();
        if !command.to_ascii_lowercase().starts_with("msiexec") {
            return split_command(command).map(|(p, a)| (p, a.to_owned()));
        }
        let code = &command[command.find('{')?..];
        let code = &code[..=code.find('}')?];
        let windows = std::env::var_os("SystemRoot")?;
        // 很多软件登记的是 /I（修改），这里明确要求卸载。
        let msi = Path::new(&windows).join(r"System32\msiexec.exe");
        Some((msi, format!("/X{code}")))
    }

    /// 正在运行的全部进程。
    pub fn processes() -> Vec<Process> {
        let mut out = Vec::new();
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap == INVALID_HANDLE_VALUE {
                return out;
            }
            let mut e: PROCESSENTRY32W = std::mem::zeroed();
            e.dwSize = size_of::<PROCESSENTRY32W>() as u32;
            let mut more = Process32FirstW(snap, &mut e);
            while more != 0 {
                out.push(Process {
                    id: e.th32ProcessID,
                    parent: e.th32ParentProcessID,
                    name: from_wide(&e.szExeFile).to_lowercase(),
                });
                more = Process32NextW(snap, &mut e);
            }
            CloseHandle(snap);
        }
        out
    }

    /// 一个进程的程序文件。
    pub fn program_of(id: u32) -> Option<PathBuf> {
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, id);
            if h.is_null() {
                return None;
            }
            let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len);
            CloseHandle(h);
            ok
        };
        (ok != 0).then(|| PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])))
    }

    /// 从这个文件夹里启动、还在运行的一个程序。
    pub fn running_in(dir: &Path) -> Option<String> {
        let inside = |p: &Process| program_of(p.id).is_some_and(|f| is_within(&f, dir));
        processes().into_iter().find(inside).map(|p| p.name)
    }

    /// 取出图标，返回预乘透明度的 RGBA，边长是 `size` 像素。
    pub fn icon(source: &str, size: usize) -> Option<Vec<u8>> {
        let (path, index) = icon_source(source)?;
        let text = path.to_string_lossy();
        let mut file = [0u16; 260];
        let name: Vec<u16> = text.encode_utf16().collect();
        file.get_mut(..name.len())?.copy_from_slice(&name);
        // 结尾要留一个 0。
        if name.len() >= file.len() {
            return None;
        }
        let side = size as i32;
        unsafe {
            let mut icon: HICON = null_mut();
            let n = PrivateExtractIconsW(
                file.as_ptr(),
                index,
                side,
                side,
                &mut icon,
                null_mut(),
                1,
                0,
            );
            if n == 0 || n == u32::MAX || icon.is_null() {
                return None;
            }
            // 分别画在黑底和白底上，两次的差别就是透明度。旧式图标没有透明通道，这样也能得到。
            let dark = draw_icon(icon, side, 0);
            let light = draw_icon(icon, side, 0xFF);
            DestroyIcon(icon);
            let (dark, light) = (dark?, light?);
            let pixels = dark.chunks_exact(4).zip(light.chunks_exact(4));
            Some(
                pixels
                    .flat_map(|(d, l)| {
                        let alpha = 255 - l[1].saturating_sub(d[1]);
                        [d[2].min(alpha), d[1].min(alpha), d[0].min(alpha), alpha]
                    })
                    .collect(),
            )
        }
    }

    unsafe fn draw_icon(icon: HICON, side: i32, background: u8) -> Option<Vec<u8>> {
        unsafe {
            let mut info: BITMAPINFO = std::mem::zeroed();
            info.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
            info.bmiHeader.biWidth = side;
            // 负数表示从上到下。
            info.bmiHeader.biHeight = -side;
            info.bmiHeader.biPlanes = 1;
            info.bmiHeader.biBitCount = 32;
            let mut bits = null_mut();
            let dc = CreateCompatibleDC(null_mut());
            if dc.is_null() {
                return None;
            }
            let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if bitmap.is_null() || bits.is_null() {
                DeleteDC(dc);
                return None;
            }
            let len = (side * side * 4) as usize;
            std::ptr::write_bytes(bits.cast::<u8>(), background, len);
            let old = SelectObject(dc, bitmap);
            let ok = DrawIconEx(dc, 0, 0, icon, side, side, 0, null_mut(), DI_NORMAL);
            GdiFlush();
            let out = std::slice::from_raw_parts(bits.cast::<u8>(), len).to_vec();
            SelectObject(dc, old);
            DeleteObject(bitmap);
            DeleteDC(dc);
            (ok != 0).then_some(out)
        }
    }

    /// 回收站里的 (项数, 字节数)，包含所有磁盘。
    pub fn recycle_bin() -> Option<(u64, u64)> {
        let mut info: SHQUERYRBINFO = unsafe { std::mem::zeroed() };
        info.cbSize = size_of::<SHQUERYRBINFO>() as u32;
        let r = unsafe { SHQueryRecycleBinW(null(), &mut info) };
        // 结构体按 1 字节对齐，先取出值再使用。
        let (n, size) = (info.i64NumItems, info.i64Size);
        (r == 0).then_some((n.max(0) as u64, size.max(0) as u64))
    }

    pub fn empty_recycle_bin() -> Result<(), String> {
        let flags = SHERB_NOCONFIRMATION | SHERB_NOPROGRESSUI | SHERB_NOSOUND;
        match unsafe { SHEmptyRecycleBinW(null_mut(), null(), flags) } {
            0 => Ok(()),
            e => Err(format!("清空回收站失败（{e:#x}）")),
        }
    }

    /// Windows 更新已经装了一半，正等待重启。
    pub fn update_pending() -> bool {
        [
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\WindowsUpdate\Auto Update\RebootRequired",
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\Component Based Servicing\RebootPending",
        ]
        .iter()
        .any(|k| LOCAL_MACHINE.open(k).is_ok())
    }

    /// 读取程序文件自带的说明和公司名称。
    pub fn about(program: &Path) -> Option<About> {
        let file = wide_path(program).ok()?;
        unsafe {
            let size = GetFileVersionInfoSizeW(file.as_ptr(), null_mut());
            let mut data = vec![0u8; size as usize];
            if size == 0
                || GetFileVersionInfoW(file.as_ptr(), 0, size, data.as_mut_ptr().cast()) == 0
            {
                return None;
            }
            // 返回的指针指向 data 内部，长度的单位由内容决定。
            let query = |path: &str| {
                let (mut p, mut len) = (null_mut(), 0u32);
                let ok =
                    VerQueryValueW(data.as_ptr().cast(), wide(path).as_ptr(), &mut p, &mut len);
                (ok != 0 && !p.is_null() && len > 0).then_some((p.cast::<u16>(), len as usize))
            };
            let mut languages = Vec::new();
            if let Some((p, bytes)) = query(r"\VarFileInfo\Translation") {
                let list = std::slice::from_raw_parts(p, bytes / 2);
                languages.extend(list.chunks_exact(2).map(|c| (c[0], c[1])));
            }
            languages.extend([(0x0804, 1200), (0x0409, 1200), (0x0409, 1252)]);
            let text = |field: &str| {
                languages.iter().find_map(|(language, page)| {
                    let at = format!(r"\StringFileInfo\{language:04x}{page:04x}\{field}");
                    let (p, len) = query(&at)?;
                    let s = from_wide(std::slice::from_raw_parts(p, len));
                    let s = s.trim();
                    (!s.is_empty()).then(|| s.to_owned())
                })
            };
            Some(About {
                description: text("FileDescription").unwrap_or_default(),
                company: text("CompanyName").unwrap_or_default(),
            })
        }
    }

    /// 登记定时运行的计划任务，没有给出程序时取消。以普通权限运行，用电池时也照常。
    pub fn schedule(program: Option<&Path>) -> Result<(), String> {
        let user = std::env::var("USERNAME").unwrap_or_default();
        let name = format!("autofix 自动归类 {user}");
        let Some(exe) = program else {
            // 本来就没有登记过时会失败，不用理会。
            let _ = uninstall::schtasks(&["/Delete", "/F", "/TN", &name]);
            return Ok(());
        };
        let domain = std::env::var("USERDOMAIN").unwrap_or_default();
        let xml = crate::autosort::task_xml(exe, &format!("{domain}\\{user}"));
        let file = std::env::temp_dir().join(format!("autofix-task-{}.xml", std::process::id()));
        let units = [0xFEFFu16].into_iter().chain(xml.encode_utf16());
        let bytes: Vec<u8> = units.flat_map(u16::to_le_bytes).collect();
        let done = fs::write(&file, bytes).and_then(|()| {
            let path = file.to_string_lossy();
            uninstall::schtasks(&["/Create", "/F", "/TN", &name, "/XML", &path])
        });
        let _ = fs::remove_file(&file);
        done.map_err(|_| "没能登记计划任务，可能被安全软件拦住了，或需要管理员权限".into())
    }

    /// 在右下角显示通知，等它消失。
    pub fn notify(title: &str, text: &str) -> Notice {
        use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
        use windows_sys::Win32::UI::Shell::{
            NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_NONE, NIM_ADD, NIM_DELETE,
            NIN_BALLOONSHOW, NIN_BALLOONTIMEOUT, NIN_BALLOONUSERCLICK, NOTIFYICONDATAW,
            Shell_NotifyIconW,
        };
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, HWND_MESSAGE, MSG,
            PM_REMOVE, PeekMessageW, RegisterClassW, WM_APP, WNDCLASSW,
        };
        const SIGNAL: u32 = WM_APP + 1;
        static SHOWN: AtomicBool = AtomicBool::new(false);
        static CLICKED: AtomicBool = AtomicBool::new(false);
        static ENDED: AtomicBool = AtomicBool::new(false);
        unsafe extern "system" fn receive(w: HWND, m: u32, a: WPARAM, b: LPARAM) -> LRESULT {
            if m == SIGNAL {
                match b as u32 & 0xFFFF {
                    NIN_BALLOONSHOW => SHOWN.store(true, Relaxed),
                    NIN_BALLOONUSERCLICK => CLICKED.store(true, Relaxed),
                    NIN_BALLOONTIMEOUT => ENDED.store(true, Relaxed),
                    _ => {}
                }
            }
            unsafe { DefWindowProcW(w, m, a, b) }
        }
        for flag in [&SHOWN, &CLICKED, &ENDED] {
            flag.store(false, Relaxed);
        }
        let mut notice = Notice::default();
        let class = wide("autofix-notify");
        let exe = std::env::current_exe().unwrap_or_default();
        let copy = |to: &mut [u16], s: &str| {
            let last = to.len() - 1;
            to.iter_mut()
                .take(last)
                .zip(s.encode_utf16())
                .for_each(|(a, b)| *a = b);
        };
        unsafe {
            let mut wc: WNDCLASSW = std::mem::zeroed();
            wc.lpfnWndProc = Some(receive);
            wc.lpszClassName = class.as_ptr();
            RegisterClassW(&wc);
            let window = CreateWindowExW(
                0,
                class.as_ptr(),
                class.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                null_mut(),
                null_mut(),
                null(),
            );
            if window.is_null() {
                return notice;
            }
            let mut file = [0u16; 260];
            copy(&mut file, &exe.to_string_lossy());
            let mut icon: HICON = null_mut();
            PrivateExtractIconsW(file.as_ptr(), 0, 32, 32, &mut icon, null_mut(), 1, 0);
            let mut data: NOTIFYICONDATAW = std::mem::zeroed();
            data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
            data.hWnd = window;
            data.uID = 1;
            data.uFlags = NIF_ICON | NIF_INFO | NIF_MESSAGE | NIF_TIP;
            data.uCallbackMessage = SIGNAL;
            data.hIcon = icon;
            data.dwInfoFlags = NIIF_NONE;
            copy(&mut data.szTip, "autofix");
            copy(&mut data.szInfoTitle, title);
            copy(&mut data.szInfo, text);
            if Shell_NotifyIconW(NIM_ADD, &data) != 0 {
                let begin = std::time::Instant::now();
                // 撤掉图标，通知也会跟着消失。系统有时一开始就说已经结束，所以至少留 8 秒。
                let over = |secs| secs >= 15 || (secs >= 8 && ENDED.load(Relaxed));
                while !CLICKED.load(Relaxed) && !over(begin.elapsed().as_secs()) {
                    let mut m: MSG = std::mem::zeroed();
                    while PeekMessageW(&mut m, null_mut(), 0, 0, PM_REMOVE) != 0 {
                        DispatchMessageW(&m);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                Shell_NotifyIconW(NIM_DELETE, &data);
                notice.added = true;
                notice.shown = SHOWN.load(Relaxed);
                notice.clicked = CLICKED.load(Relaxed);
            }
            if !icon.is_null() {
                DestroyIcon(icon);
            }
            DestroyWindow(window);
            notice
        }
    }

    /// 文件被其他程序打开着。
    pub fn in_use(path: &Path) -> bool {
        fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(path)
            .is_err_and(|e| e.raw_os_error() == Some(32))
    }

    /// 打开着一个文件夹，期间它不能被改名、删除或换成指向别处的链接。以管理员身份删除文件时，
    /// 靠它保证路径不会在检查之后被掉包。
    pub struct DirGuard(#[allow(dead_code)] File);

    impl DirGuard {
        pub fn open(dir: &Path) -> io::Result<DirGuard> {
            let f = fs::OpenOptions::new()
                .access_mode(FILE_LIST_DIRECTORY)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(dir)?;
            let meta = f.metadata()?;
            if !meta.is_dir() || is_reparse(&meta) {
                return Err(io::Error::other("文件夹已经变成链接"));
            }
            Ok(DirGuard(f))
        }
    }

    const MENU: [(&str, &str, &str, &str); 5] = [
        (
            r"Directory\shell",
            "autofix.organize",
            "用 autofix 整理",
            "--organize",
        ),
        (
            r"Directory\shell",
            "autofix.space",
            "用 autofix 查看空间占用",
            "--space",
        ),
        (
            r"Directory\shell",
            "autofix.who",
            "用 autofix 查看被谁占用",
            "--who",
        ),
        (
            r"*\shell",
            "autofix.who",
            "用 autofix 查看被谁占用",
            "--who",
        ),
        (
            r"Drive\shell",
            "autofix.space",
            "用 autofix 查看空间占用",
            "--space",
        ),
    ];

    /// 在资源管理器的右键菜单里加入或移除本程序，只影响当前用户。
    pub fn set_context_menu(on: bool) -> Result<(), String> {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let exe = exe.to_string_lossy();
        let apply = || -> windows_registry::Result<()> {
            for (at, key, title, arg) in MENU {
                let parent = CURRENT_USER.create(format!(r"Software\Classes\{at}"))?;
                if on {
                    let item = parent.create(key)?;
                    item.set_string("", title)?;
                    item.set_string("Icon", format!("\"{exe}\""))?;
                    let command = item.create("command")?;
                    command.set_string("", format!("\"{exe}\" {arg} \"%1\""))?;
                } else if parent.open(key).is_ok() {
                    parent.remove_tree(key)?;
                }
            }
            Ok(())
        };
        apply().map_err(|e| format!("无法修改右键菜单：{e}"))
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
            (
                LOCAL_MACHINE,
                Hive::Machine,
                format!(r"SOFTWARE\{UNINSTALL}"),
            ),
            (
                LOCAL_MACHINE,
                Hive::Machine,
                format!(r"SOFTWARE\WOW6432Node\{UNINSTALL}"),
            ),
            (CURRENT_USER, Hive::User, format!(r"SOFTWARE\{UNINSTALL}")),
        ];
        let mut out = Vec::new();
        for (root, hive, path) in sources {
            for (id, k) in subkeys(root, &path) {
                let trusted = hive == Hive::Machine;
                let entry = uninstall::Key::new(hive, format!(r"{path}\{id}"));
                out.extend(registered(&k, entry, trusted));
            }
        }
        out
    }

    fn registered(k: &Key, entry: uninstall::Key, trusted: bool) -> Option<Registered> {
        let text = |n: &str| k.get_string(n).unwrap_or_default().trim().to_owned();
        let some = |n: &str| Some(text(n)).filter(|t| !t.is_empty());
        let name = some("DisplayName")?;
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
        // 去掉末尾多余的反斜杠。
        let location = location.map(|l| l.components().collect::<PathBuf>());
        let msi = k.get_u32("WindowsInstaller").unwrap_or(0) == 1;
        let uninstall = some("UninstallString");
        // 由 Windows Installer 安装的，都能只显示进度、不问问题地卸载。
        let product = uninstall.as_deref().filter(|_| msi);
        let product = product
            .and_then(uninstall_command)
            .filter(|(p, _)| p.ends_with("msiexec.exe"))
            .map(|(p, a)| format!("\"{}\" {a} /passive /norestart", p.display()));
        let date = NaiveDate::parse_from_str(&text("InstallDate"), "%Y%m%d").ok();
        Some(Registered {
            quiet: product.or_else(|| some("QuietUninstallString")),
            uninstall,
            name,
            version: text("DisplayVersion"),
            publisher: text("Publisher"),
            size: k.get_u32("EstimatedSize").unwrap_or(0) as u64 * 1024,
            trusted,
            // 系统组件和补丁不会出现在“已安装的应用”里，这里同样不列出来。
            hidden: k.get_u32("SystemComponent").unwrap_or(0) == 1
                || some("ParentKeyName").is_some(),
            installed: date.or_else(|| created(location.as_deref()?)),
            website: some("URLInfoAbout")
                .or_else(|| some("HelpLink"))
                .filter(|u| u.starts_with("http")),
            icon: some("DisplayIcon"),
            origin: Origin::Registry(entry),
            location,
        })
    }

    fn created(dir: &Path) -> Option<NaiveDate> {
        let time = fs::metadata(dir).ok()?.created().ok()?;
        Some(chrono::DateTime::<chrono::Local>::from(time).date_naive())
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

    fn shortcuts() -> Vec<Shortcut> {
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
                    out.push(Shortcut {
                        name: name.into_owned(),
                        target,
                        file: path,
                    });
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
        let mut registered = installed();
        registered.extend(uninstall::store_apps());
        let shortcuts = shortcuts();
        let program_dirs: Vec<PathBuf> = ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"]
            .into_iter()
            .filter_map(dir)
            .collect();
        let shared: Vec<PathBuf> = ["ProgramData", "PUBLIC"]
            .into_iter()
            .filter_map(dir)
            .collect();
        for r in registered
            .iter_mut()
            .filter(|r| r.trusted && r.location.is_none())
        {
            // 没有登记位置的，看同名的快捷方式指向哪里。只相信给所有用户用的快捷方式，改写它们
            // 要管理员权限。
            let name = uninstall::names::core(&r.name);
            let same = shortcuts.iter().find(|s| {
                uninstall::names::core(&s.name) == name
                    && shared.iter().any(|d| is_within(&s.file, d))
                    && program_dirs.iter().any(|d| is_within(&s.target, d))
            });
            r.location = same.and_then(|s| Some(s.target.parent()?.to_owned()));
            if r.installed.is_none() {
                r.installed = r.location.as_deref().and_then(created);
            }
        }
        Environment {
            registered,
            holders: holders(),
            shortcuts,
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
            program_dirs,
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

    pub fn restart_elevated(_args: &str) -> bool {
        false
    }

    pub fn can_elevate() -> bool {
        false
    }

    pub fn processes() -> Vec<Process> {
        Vec::new()
    }

    pub fn running_in(_dir: &Path) -> Option<String> {
        None
    }

    pub fn icon(_source: &str, _size: usize) -> Option<Vec<u8>> {
        None
    }

    pub fn about(_program: &Path) -> Option<About> {
        None
    }

    pub fn recycle_bin() -> Option<(u64, u64)> {
        None
    }

    pub fn empty_recycle_bin() -> Result<(), String> {
        Err("只能在 Windows 上清空回收站".into())
    }

    pub fn update_pending() -> bool {
        false
    }

    pub fn schedule(_program: Option<&Path>) -> Result<(), String> {
        Err("只能在 Windows 上使用".into())
    }

    pub fn notify(_title: &str, _text: &str) -> Notice {
        Notice::default()
    }

    pub fn in_use(_path: &Path) -> bool {
        false
    }

    /// 见 Windows 版的说明。这里只检查当下不是链接。
    pub struct DirGuard;

    impl DirGuard {
        pub fn open(dir: &Path) -> io::Result<DirGuard> {
            let meta = fs::symlink_metadata(dir)?;
            if meta.is_dir() {
                Ok(DirGuard)
            } else {
                Err(io::Error::other("文件夹已经变成链接"))
            }
        }
    }

    pub fn set_context_menu(_on: bool) -> Result<(), String> {
        Err("只能在 Windows 上使用右键菜单".into())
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
    fn trash_errors_are_readable() {
        let os = |code: u32, text: &str| {
            let description = format!("windows error: C:\\x: {text} ({code:#010x})");
            trash_error(&trash::Error::Os {
                code: code as i32,
                description,
            })
        };
        assert!(os(0x8027_0030, "the item is too large for the Recycle Bin").contains("容量"));
        assert!(os(0x8027_0027, "the source is in use by another process").contains("其他程序"));
        assert!(os(0x8007_0005, "拒绝访问。").contains("没有权限"));
        assert_eq!(
            os(0x8004_01e5, ""),
            "没能移到回收站，仍在原处（错误代码 0x800401E5）"
        );
    }

    #[test]
    fn expands_variables() {
        let home = std::env::var("PATH").unwrap();
        assert_eq!(expand("a%PATH%b%PATH%"), format!("a{home}b{home}"));
        for same in ["", "100%", "%no such%\\x", "%%", "a%b"] {
            assert_eq!(expand(same), same);
        }
        assert!(open_url("file:///etc").is_err() && open_url("http://a b").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn icons() {
        let go = |t: &str| icon_source(t).map(|(p, n)| (p.to_string_lossy().into_owned(), n));
        assert_eq!(go(r"C:\a b\x.exe,0"), Some((r"C:\a b\x.exe".into(), 0)));
        assert_eq!(
            go(r#""C:\a,b\x.exe",-101"#),
            Some((r"C:\a,b\x.exe".into(), -101))
        );
        assert_eq!(go(r"C:\a,b\x.ico"), Some((r"C:\a,b\x.ico".into(), 0)));
        assert_eq!(go(r"\\server\x.ico"), None);
        assert_eq!(go("x.exe"), None);
        let pixels = icon(r"%SystemRoot%\regedit.exe,0", 32).unwrap();
        assert_eq!(pixels.len(), 32 * 32 * 4);
        let seen = pixels.chunks(4).filter(|p| p[3] > 200).count();
        assert!((100..1024).contains(&seen), "{seen}");
        assert!(icon(r"C:\no such file.exe", 32).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn uninstall_commands() {
        let go = |c: &str| {
            let (p, a) = imp::uninstall_command(c)?;
            Some((p.to_string_lossy().into_owned(), a))
        };
        assert_eq!(
            go(r#""C:\Program Files\7-Zip\Uninstall.exe" /S "a b""#).unwrap(),
            (
                r"C:\Program Files\7-Zip\Uninstall.exe".into(),
                r#"/S "a b""#.into()
            )
        );
        assert_eq!(
            go(r"C:\Soft Ware\unins000.exe").unwrap(),
            (r"C:\Soft Ware\unins000.exe".into(), String::new())
        );
        let (msi, args) = go("MsiExec.exe /I{90140000-0011} REBOOT=1").unwrap();
        assert!(msi.ends_with(r"System32\msiexec.exe"));
        assert_eq!(args, "/X{90140000-0011}");
        for bad in [
            "",
            "rundll32 x.dll,Uninstall",
            "MsiExec.exe /I",
            "unins.exe /S",
        ] {
            assert_eq!(go(bad), None, "{bad}");
        }
    }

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
