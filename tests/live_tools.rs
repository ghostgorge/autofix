//! 在真实的 Windows 上检查开机启动管理和占用查询。由 CI 在一次性的机器上运行。

#![cfg(windows)]

use autofix::autosort;
use autofix::config::Config;
use autofix::locks::{self, Holder, Kind};
use autofix::organize;
use autofix::platform;
use autofix::scan::Progress;
use autofix::startup::{self, Entry, Machine};
use autofix::uninstall;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

fn cmd(program: &str, args: &[&str]) -> String {
    let out = Command::new(program).args(args).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{program} {args:?}: {text}{error}");
    text
}

fn with_machine<T>(record: &Path, work: impl FnOnce(&Machine<'_>) -> T) -> T {
    let env = platform::environment();
    work(&Machine {
        sys: &uninstall::system(),
        env: &env,
        folders: startup::folders(),
        about: &platform::about,
        record: record.to_owned(),
    })
}

#[test]
#[ignore = "会登记并删除几个假的启动项，需要管理员权限"]
fn startup_entries_can_be_switched_off_and_on() {
    const NAME: &str = "AutofixLiveStartup";
    let dir = tempfile::tempdir().unwrap();
    let record = dir.path().join("startup.json");
    let exe = dir.path().join("sample.exe");
    fs::copy(r"C:\Windows\System32\where.exe", &exe).unwrap();
    let quoted = format!("\"{}\" /x", exe.display());
    let run = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Run";
    let run = windows_registry::CURRENT_USER.create(run).unwrap();
    run.set_string(NAME, &quoted).unwrap();
    let bat = startup::folders()[0].1.join(format!("{NAME}.bat"));
    fs::create_dir_all(bat.parent().unwrap()).unwrap();
    fs::write(&bat, "exit").unwrap();
    cmd(
        "schtasks",
        &[
            "/Create", "/F", "/TN", NAME, "/TR", &quoted, "/SC", "ONLOGON",
        ],
    );
    // where.exe 是微软的，服务列表里不会出现，所以换一个没有发布者信息的文件。
    let plain = dir.path().join("plain.exe");
    fs::write(&plain, b"MZ").unwrap();
    let image = plain.display().to_string();
    cmd(
        "sc",
        &["create", NAME, "binPath=", &image, "start=", "delayed-auto"],
    );

    let list = with_machine(&record, |m| m.list());
    for e in &list {
        println!(
            "{} {}｜{}｜{}｜{}｜{}",
            if e.enabled { "开" } else { "关" },
            e.name,
            e.publisher,
            e.source.label(),
            e.advice.label(),
            e.command
        );
    }
    let ours = |list: Vec<Entry>| -> Vec<Entry> {
        let mine = |e: &Entry| format!("{:?}", e.source).contains(NAME);
        list.into_iter().filter(mine).collect()
    };
    let mine = ours(list);
    assert_eq!(mine.len(), 4, "{mine:#?}");
    assert!(mine.iter().all(|e| e.enabled));

    let task = || cmd("schtasks", &["/Query", "/XML", "/TN", NAME]);
    let service = || cmd("sc", &["qc", NAME]);
    assert!(service().contains("DELAYED"));
    for on in [false, true] {
        for e in &mine {
            with_machine(&record, |m| m.set(e, on)).unwrap();
        }
        let now = ours(with_machine(&record, |m| m.list()));
        assert_eq!(now.len(), 4, "{now:#?}");
        assert!(now.iter().all(|e| e.enabled == on), "{now:#?}");
        let settings = task();
        let settings = settings.split_once("<Settings>").unwrap().1;
        assert_eq!(settings.contains("<Enabled>false</Enabled>"), !on);
        let text = service();
        println!("{text}");
        assert_eq!(text.contains("DELAYED"), on);
        assert_eq!(text.contains("DEMAND_START"), !on);
    }

    run.remove_value(NAME).unwrap();
    fs::remove_file(bat).unwrap();
    cmd("schtasks", &["/Delete", "/F", "/TN", NAME]);
    cmd("sc", &["delete", NAME]);
}

fn who(path: &Path) -> Vec<Holder> {
    let begin = Instant::now();
    let r = locks::find(&[path.to_owned()], &Progress::default());
    println!("{}（{:?}）", path.display(), begin.elapsed());
    for h in &r.holders {
        println!(
            "  {} {}｜{}｜{:?}｜窗口 {}｜{:?}",
            h.id, h.name, h.publisher, h.kind, h.window, h.files
        );
    }
    assert!(!r.unsupported && !r.partial && !r.gone);
    r.holders
}

/// 等到它确实占住了文件。
fn wait_for(path: &Path, child: &Child) -> Holder {
    let begin = Instant::now();
    loop {
        if let Some(h) = who(path).into_iter().find(|h| h.id == child.id()) {
            return h;
        }
        assert!(begin.elapsed() < Duration::from_secs(30), "没有查到");
        std::thread::sleep(Duration::from_millis(500));
    }
}

#[test]
#[ignore = "会启动并结束几个程序"]
fn finds_and_closes_whoever_holds_a_file() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("资料 夹");
    fs::create_dir_all(dir.join("深 层")).unwrap();
    let file = dir.join("深 层").join("报告.txt");
    fs::write(&file, "x").unwrap();
    assert!(who(&dir).is_empty());

    // 独占打开的文件。
    let script = format!(
        "$f=[IO.File]::Open('{}','Open','ReadWrite','None'); Start-Sleep 120",
        file.display()
    );
    let mut child = Command::new("powershell")
        .args(["-NoProfile", "-Command", &script])
        .spawn()
        .unwrap();
    for path in [&file, &dir] {
        let h = wait_for(path, &child);
        assert_eq!(h.kind, Kind::App);
        assert_eq!(h.files, std::slice::from_ref(&file));
        assert!(h.name.contains("PowerShell"), "{}", h.name);
    }
    assert!(platform::move_to_trash(std::slice::from_ref(&file)).is_err());
    locks::kill(&wait_for(&file, &child)).unwrap();
    child.wait().unwrap();
    assert!(who(&dir).is_empty());

    // 从里面运行的程序。
    let exe = dir.join("工具.exe");
    fs::copy(r"C:\Windows\System32\ping.exe", &exe).unwrap();
    let mut child = Command::new(&exe)
        .args(["-n", "120", "127.0.0.1"])
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let h = wait_for(&dir, &child);
    assert_eq!(h.files, std::slice::from_ref(&exe));
    locks::kill(&h).unwrap();
    child.wait().unwrap();
    // 已经结束的再结束一次也没有关系，不会误伤别的进程。
    locks::kill(&h).unwrap();

    // 带窗口的程序可以正常关闭。
    let form = format!(
        "Add-Type -AssemblyName System.Windows.Forms; $f=[IO.File]::OpenRead('{}'); \
         [void](New-Object Windows.Forms.Form).ShowDialog()",
        file.display()
    );
    let mut child = Command::new("powershell")
        .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &form])
        .spawn()
        .unwrap();
    let begin = Instant::now();
    let h = loop {
        let h = wait_for(&file, &child);
        if h.window {
            break h;
        }
        assert!(begin.elapsed() < Duration::from_secs(40), "没有等到窗口");
    };
    assert_eq!(locks::close(&h), Ok(true));
    child.wait().unwrap();
    assert!(who(&dir).is_empty());

    // 命令行窗口停在这个文件夹里，文件夹同样删不掉。
    let inside: PathBuf = dir.join("深 层");
    let mut child = Command::new("cmd")
        .args(["/c", "ping -n 120 127.0.0.1 >nul"])
        .current_dir(&inside)
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_secs(2));
    let holders = who(&dir);
    let found = holders.iter().any(|h| h.id == child.id());
    for h in holders {
        locks::kill(&h).unwrap();
    }
    child.kill().ok();
    child.wait().unwrap();
    assert!(found, "没有查到停在文件夹里的命令行");
    platform::move_to_trash(std::slice::from_ref(&dir)).unwrap();
    assert!(!dir.exists());
}

#[test]
#[ignore = "会登记计划任务并改写 autofix 的设置"]
fn new_downloads_are_sorted_in_the_background() {
    // 系统临时文件夹受保护，不会整理。
    let home = std::env::var("USERPROFILE").unwrap();
    let t = tempfile::tempdir_in(home).unwrap();
    let dir = t.path().canonicalize().unwrap();
    let dir = PathBuf::from(dir.to_str().unwrap().trim_start_matches(r"\\?\")).join("下载 & 测试");
    fs::create_dir_all(&dir).unwrap();
    let old = dir.join("以前就有.pdf");
    fs::write(&old, "x").unwrap();
    std::thread::sleep(Duration::from_millis(2100));
    let mut c = Config::load();
    c.auto.on = true;
    c.auto.folder = Some(dir.clone());
    c.auto.minutes = 0;
    c.auto.since = autosort::now();
    c.organize.template = "{类型}".into();
    c.save().unwrap();
    std::thread::sleep(Duration::from_millis(1100));
    for f in ["新的.pdf", "照片.jpg", "没下载完.zip.crdownload"] {
        fs::write(dir.join(f), f).unwrap();
    }

    let exe = Path::new(env!("CARGO_BIN_EXE_autofix"));
    platform::schedule(Some(exe)).unwrap();
    let name = format!("autofix 自动归类 {}", std::env::var("USERNAME").unwrap());
    let xml = cmd("schtasks", &["/Query", "/XML", "/TN", &name]);
    println!("{xml}");
    assert!(xml.contains("<Interval>PT5M</Interval>"));
    assert!(!xml.contains("HighestAvailable"));
    cmd("schtasks", &["/Run", "/TN", &name]);
    let begin = Instant::now();
    let photo = dir.join("图片").join("照片.jpg");
    while !photo.exists() && begin.elapsed() < Duration::from_secs(60) {
        std::thread::sleep(Duration::from_millis(500));
    }
    // 等它显示完通知退出。
    std::thread::sleep(Duration::from_secs(3));
    println!("{:?}　{:?}", begin.elapsed(), autosort::State::load());
    assert!(photo.exists(), "计划任务没有归类");
    assert!(dir.join("文档").join("新的.pdf").exists());
    assert!(old.exists() && dir.join("没下载完.zip.crdownload").exists());
    let list = organize::sessions(&autosort::history_dir());
    assert!(list[0].auto && list[0].moved == 2, "{list:?}");
    organize::undo(&list[0].journal).unwrap();
    assert!(dir.join("照片.jpg").exists());

    platform::schedule(None).unwrap();
    let query = ["/Query", "/TN", &name];
    let left = Command::new("schtasks").args(query).output().unwrap();
    assert!(!left.status.success(), "计划任务没有删掉");
    c.auto = Default::default();
    c.save().unwrap();

    let bar = "Add-Type -Name U -Namespace W -MemberDefinition \
        '[DllImport(\"user32.dll\", CharSet=CharSet.Unicode)] \
        public static extern System.IntPtr FindWindow(string c, string t);'; \
        [W.U]::FindWindow('Shell_TrayWnd', [NullString]::Value)";
    let taskbar = || cmd("powershell", &["-NoProfile", "-Command", bar]);
    let begin = Instant::now();
    let notice = platform::notify("归类了 2 个新下载的文件", "测试通知");
    let took = begin.elapsed();
    println!("任务栏 {}　通知 {notice:?} {took:?}", taskbar().trim());
    let push = r"HKCU\Software\Microsoft\Windows\CurrentVersion\PushNotifications";
    let push = Command::new("reg").args(["query", push]).output().unwrap();
    println!("通知设置 {}", String::from_utf8_lossy(&push.stdout));
    assert!(notice.added && took >= Duration::from_secs(8));
}
