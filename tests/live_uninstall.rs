//! 在真实的 Windows 上卸载软件、清理残留，再用备份恢复。由 CI 在一次性的机器上运行。

#![cfg(windows)]

use autofix::platform;
use autofix::scan::Progress;
use autofix::software::{Environment, Origin, Registered};
use autofix::uninstall::{self, Case, Hive, Key, Outcome, System, Thing, run};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

fn cmd(program: &str, args: &[&str]) {
    let out = Command::new(program).args(args).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{program} {args:?}: {text}{error}");
}

fn find(env: &Environment, name: &str) -> Option<Registered> {
    let hit = |r: &&Registered| !r.hidden && r.name.to_lowercase().contains(&name.to_lowercase());
    env.registered.iter().find(hit).cloned()
}

fn wait(app: &Registered) {
    finish(app, run::start(app, true).unwrap());
}

fn finish(app: &Registered, mut running: run::Running) {
    let begin = Instant::now();
    while !running.finished() {
        assert!(begin.elapsed() < Duration::from_secs(240), "等不到卸载结束");
        std::thread::sleep(Duration::from_millis(150));
    }
    println!("{}：卸载程序运行了 {:?}", app.name, begin.elapsed());
}

fn look(app: &Registered) -> Case {
    let env = platform::environment();
    let sys = uninstall::system();
    let p = Progress::default();
    let mut cases = uninstall::scan(vec![app.clone()], &env, &sys, &p);
    let case = cases.remove(0);
    for l in &case.found {
        let mark = if l.sure { "✔" } else { "?" };
        println!("  {mark} {} {}　{}", l.thing.kind(), l.thing, l.why);
    }
    case
}

fn clean(case: Case, backups: &Path) -> Outcome {
    let env = platform::environment();
    let p = Progress::default();
    let out = uninstall::remove(&[case], &env, &uninstall::system(), backups, &p);
    println!("  {out:?}");
    out
}

#[test]
#[ignore = "会创建并删除一个假的软件，需要管理员权限"]
fn a_fake_program_is_removed_completely_and_can_be_restored() {
    let name = "Autofix Live Sample";
    let system32 = r"C:\Windows\System32";
    let dir = PathBuf::from(r"C:\Program Files\Autofix Test Lab").join(name);
    let exe = dir.join("sample.exe");
    let roaming = PathBuf::from(std::env::var_os("APPDATA").unwrap());
    let settings = roaming.join(name);
    let menu = roaming
        .join(r"Microsoft\Windows\Start Menu\Programs")
        .join(name);
    let link = menu.join("Sample.lnk");
    for d in [&dir, &settings, &menu] {
        fs::create_dir_all(d).unwrap();
    }
    fs::copy(Path::new(system32).join("where.exe"), &exe).unwrap();
    fs::write(dir.join("数据.bin"), vec![1; 100_000]).unwrap();
    fs::write(settings.join("config.json"), "{}").unwrap();
    // 像常见的卸载程序那样：先启动另一个进程，自己立刻退出，由后者干活。
    let script = std::env::temp_dir().join("autofix-live-uninstall.cmd");
    let un = format!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\{name}");
    let body = format!("ping -n 4 127.0.0.1 >nul\r\nreg delete \"HKLM\\{un}\" /f >nul\r\n");
    fs::write(&script, body).unwrap();
    let command = format!(
        "\"{system32}\\cmd.exe\" /c start /b cmd /c \"{}\"",
        script.display()
    );
    let exe_text = exe.to_string_lossy().into_owned();
    let quoted = format!("\"{exe_text}\" \"%1\"");
    let hklm = windows_registry::LOCAL_MACHINE;
    let k = hklm.create(&un).unwrap();
    k.set_string("DisplayName", name).unwrap();
    k.set_string("Publisher", "Autofix Test Lab").unwrap();
    k.set_string("InstallLocation", dir.to_string_lossy())
        .unwrap();
    k.set_string("UninstallString", &command).unwrap();
    k.set_string("InstallDate", "20250102").unwrap();
    for (path, value) in [
        (format!(r"SOFTWARE\Autofix Test Lab\{name}"), "1"),
        (
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\autofix-sample.exe".into(),
            &exe_text,
        ),
        (
            r"SOFTWARE\Classes\*\shell\AutofixSample\command".into(),
            &quoted,
        ),
    ] {
        hklm.create(path).unwrap().set_string("", value).unwrap();
    }
    let run = windows_registry::CURRENT_USER
        .create(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Run")
        .unwrap();
    run.set_string("AutofixSample", format!("\"{exe_text}\" /min"))
        .unwrap();
    let service = format!("\"{exe_text}\" --service");
    cmd("sc", &["create", "AutofixSample", "binPath=", &service]);
    cmd(
        "schtasks",
        &[
            "/Create",
            "/F",
            "/SC",
            "DAILY",
            "/TN",
            r"AutofixLab\Sample",
            "/TR",
            &format!("\"{exe_text}\" /daily"),
        ],
    );
    let program = format!("program={exe_text}");
    cmd(
        "netsh",
        &[
            "advfirewall",
            "firewall",
            "add",
            "rule",
            "name=AutofixSample",
            "dir=in",
            "action=allow",
            &program,
        ],
    );
    let make_link = format!(
        "$s=(New-Object -ComObject WScript.Shell).CreateShortcut('{}');$s.TargetPath='{exe_text}';$s.Save()",
        link.display()
    );
    cmd("powershell", &["-NoProfile", "-Command", &make_link]);

    let env = platform::environment();
    let app = find(&env, name).expect("没有出现在列表里");
    assert!(app.trusted && app.installed.is_some());
    assert!(!run::is_broken(&app));
    wait(&app);
    let sys = uninstall::system();
    assert!(!sys.exists(app.key().unwrap()), "没有等到卸载真正结束");

    let case = look(&app);
    let kinds = |sure: bool| {
        let mut list: Vec<_> = case
            .found
            .iter()
            .filter(|l| l.sure == sure)
            .map(|l| l.thing.kind())
            .collect();
        list.sort();
        list
    };
    assert_eq!(
        kinds(true),
        [
            "快捷方式",
            "文件夹",
            "注册表",
            "注册表",
            "注册表",
            "注册表",
            "注册表",
            "系统服务",
            "计划任务"
        ]
    );
    assert_eq!(kinds(false), ["文件夹"]);
    assert!(
        case.found
            .iter()
            .any(|l| l.thing == Thing::Folder(settings.clone()) && !l.on)
    );

    // 程序还开着的时候不动它的文件夹。
    let backups = std::env::temp_dir().join("autofix-live-backup");
    let _ = fs::remove_dir_all(&backups);
    let sleeper = dir.join("ping.exe");
    fs::copy(Path::new(system32).join("ping.exe"), &sleeper).unwrap();
    let mut busy = Command::new(&sleeper)
        .args(["-n", "60", "127.0.0.1"])
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let mut only_folder = case.clone();
    only_folder
        .found
        .retain(|l| l.thing == Thing::Folder(dir.clone()));
    let out = clean(only_folder, &backups);
    assert!(
        out.trashed == 0 && out.failed[0].1.contains("ping.exe"),
        "{out:?}"
    );
    assert!(exe.exists());
    busy.kill().unwrap();
    busy.wait().unwrap();

    let before = platform::recycle_bin().unwrap().0;
    let out = clean(case, &backups);
    assert_eq!(
        (out.trashed, out.entries, out.failed.len()),
        (2, 7, 0),
        "{out:?}"
    );
    assert!(
        platform::recycle_bin().unwrap().0 >= before + 2,
        "没有进回收站"
    );
    assert!(
        !dir.exists() && !dir.parent().unwrap().exists(),
        "空的厂商文件夹应当去掉"
    );
    assert!(!link.exists() && !menu.exists());
    assert!(settings.join("config.json").exists(), "没勾选的不能动");
    let again = look(&app);
    assert!(again.found.iter().all(|l| !l.sure), "{:?}", again.found);

    // 双击备份文件等于执行这个命令。
    let files: Vec<PathBuf> = fs::read_dir(&backups)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(files.len(), 2, "{files:?}");
    for f in files {
        let f = f.to_string_lossy().into_owned();
        if f.ends_with(".reg") {
            cmd("reg", &["import", &f]);
        } else {
            cmd(
                "schtasks",
                &["/Create", "/F", "/TN", r"AutofixLab\Sample", "/XML", &f],
            );
        }
    }
    fs::create_dir_all(&dir).unwrap();
    let back = look(&app);
    let entries = back
        .found
        .iter()
        .filter(|l| l.sure && l.thing.path().is_none());
    assert_eq!(entries.count(), 7, "恢复得不完整");
    let out = clean(back, &backups);
    assert!(out.failed.is_empty(), "{out:?}");
    fs::remove_dir_all(settings).unwrap();
    fs::remove_dir_all(backups).unwrap();
}

/// 当前用户的登记谁都能改写。以管理员身份运行时，它的卸载命令要换成桌面的身份去运行。
/// 构建机器的桌面本身就是管理员，所以这里只能核对命令确实运行了，看不出权限变低。
#[test]
#[ignore = "会创建并删除一个假的软件"]
fn user_entries_run_as_the_desktop() {
    let name = "Autofix Live User Sample";
    let un = format!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\{name}");
    let k = windows_registry::CURRENT_USER.create(&un).unwrap();
    k.set_string("DisplayName", name).unwrap();
    let log = std::env::temp_dir().join("autofix-live-user.txt");
    let log = log.display();
    let command = format!(
        r#""C:\Windows\System32\cmd.exe" /c whoami /groups /fo csv > "{log}" & reg delete "HKCU\{un}" /f"#
    );
    k.set_string("UninstallString", &command).unwrap();
    let app = find(&platform::environment(), name).unwrap();
    assert!(!app.trusted);
    println!("autofix 是管理员身份：{}", platform::is_elevated());
    match run::start(&app, false) {
        // 没有桌面可以借用身份时宁可不运行。
        Err(e) if e.contains("没有找到桌面") => {
            println!("{e}");
            assert!(uninstall::system().exists(app.key().unwrap()));
            windows_registry::CURRENT_USER.remove_tree(&un).unwrap();
            return;
        }
        Err(e) => panic!("{e}"),
        Ok(running) => finish(&app, running),
    }
    let groups = std::fs::read(std::env::temp_dir().join("autofix-live-user.txt")).unwrap();
    let groups = String::from_utf8_lossy(&groups);
    let level = groups.lines().find(|l| l.contains("S-1-16-"));
    println!("卸载命令的身份：{level:?}");
    assert!(!uninstall::system().exists(app.key().unwrap()));
}

/// 对机器上的每个软件都试着查一遍残留（只看不动），确认勾选的内容不会波及别的软件。
#[test]
#[ignore = "只读，但依赖机器上装了哪些软件"]
fn nothing_shared_is_ever_marked_sure() {
    let begin = Instant::now();
    let env = platform::environment();
    println!("收集信息用时 {:?}", begin.elapsed());
    let shown = env.registered.iter().filter(|r| !r.hidden);
    let store = shown
        .clone()
        .filter(|r| matches!(r.origin, Origin::Store(_)));
    println!(
        "软件 {} 个，其中商店应用 {} 个",
        shown.clone().count(),
        store.count()
    );
    for r in shown
        .clone()
        .filter(|r| matches!(r.origin, Origin::Store(_)))
    {
        println!(
            "  商店：{} {} {:?} {:?}",
            r.name, r.version, r.installed, r.location
        );
    }
    let sys = uninstall::system();
    let mut icons = 0;
    for app in shown.filter(|r| !matches!(r.origin, Origin::Store(_))) {
        println!("{}（{}）{:?}", app.name, app.publisher, app.location);
        icons += app
            .icon
            .as_deref()
            .and_then(|i| platform::icon(i, 32))
            .is_some() as u32;
        let start = Instant::now();
        let case = look(app);
        println!("  用时 {:?}", start.elapsed());
        for l in case.found.iter().filter(|l| l.sure) {
            if let Thing::Folder(p) = &l.thing {
                for r in &env.registered {
                    let same = r.name == app.name && r.version == app.version;
                    let at = r.location.as_deref();
                    assert!(
                        same || !at.is_some_and(|l| platform::is_within(l, p)),
                        "{p:?} 里有 {}",
                        r.name
                    );
                }
            }
        }
    }
    println!("取到 {icons} 个图标，共用时 {:?}", begin.elapsed());
    assert!(icons > 0);
    let probe = Key::new(
        Hive::Machine,
        r"SOFTWARE\Microsoft\Windows NT\CurrentVersion",
    );
    assert!(
        sys.value(&probe, "productname").is_some(),
        "名称不区分大小写"
    );
}

/// 真的卸载几个常见软件：自带卸载程序的、Inno Setup 的、Windows Installer 的。
#[test]
#[ignore = "会卸载机器上的软件"]
fn real_software_is_uninstalled() {
    let env = platform::environment();
    let backups = std::env::temp_dir().join("autofix-live-real");
    for choices in [
        &["7-Zip"][..],
        &["Inno Setup"],
        &["Azure CLI", "CMake", "GitHub CLI", "Node.js"],
    ] {
        let Some(app) = choices.iter().find_map(|n| find(&env, n)) else {
            println!("没有安装 {choices:?}");
            continue;
        };
        println!(
            "{} {}\n  {:?}\n  {:?}",
            app.name, app.version, app.uninstall, app.quiet
        );
        assert!(app.quiet.is_some());
        wait(&app);
        assert!(
            !uninstall::system().exists(app.key().unwrap()),
            "{} 还在列表里",
            app.name
        );
        let out = clean(look(&app), &backups);
        assert!(out.failed.is_empty());
        assert!(
            !app.location
                .as_ref()
                .is_some_and(|l| l.join("unins000.exe").exists())
        );
    }
}
