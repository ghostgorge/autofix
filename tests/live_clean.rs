//! 在真实的 Windows 上执行清理：只动自己创建的文件，并核对不该动的都还在。由 CI 运行。

#![cfg(windows)]

use autofix::clean::{self, Context};
use autofix::index::Index;
use autofix::platform;
use autofix::scan::Progress;
use autofix::software::Environment;
use parking_lot::RwLock;
use std::fs::{self, File, FileTimes};
use std::os::windows::fs::{FileTimesExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

fn old(path: &Path, text: &str) -> PathBuf {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
    let t = SystemTime::now() - Duration::from_secs(5 * 86_400);
    let times = FileTimes::new().set_created(t).set_modified(t);
    let f = File::options().write(true).open(path).unwrap();
    f.set_times(times).unwrap();
    path.to_owned()
}

fn junction(link: &Path, target: &Path) {
    let ok = Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .args([link, target])
        .status()
        .unwrap();
    assert!(ok.success(), "无法创建联接点");
}

#[test]
#[ignore = "会清理当前用户的临时文件夹中由本测试创建的文件"]
fn temp_files_are_cleaned_safely() {
    // CI 的 TEMP 可能是短文件名（RUNNER~1），正好检查真实路径的处理。
    let mine = std::env::temp_dir().join("autofix-live-test");
    let outside = std::env::current_dir()
        .unwrap()
        .join("target")
        .join("live-clean");
    let _ = fs::remove_dir_all(&mine);
    let _ = fs::remove_dir_all(&outside);
    let stale = old(&mine.join("a/b/旧文件.tmp"), "12345");
    let locked = old(&mine.join("a/正在使用.tmp"), "1");
    let readonly = old(&mine.join("a/只读.tmp"), "1");
    let swapped = old(&mine.join("swap/x.tmp"), "1");
    let precious = old(&outside.join("重要.txt"), "keep me");
    fs::write(mine.join("a/新文件.tmp"), "new").unwrap();
    junction(&mine.join("link"), &outside);
    let mut perm = fs::metadata(&readonly).unwrap().permissions();
    perm.set_readonly(true);
    fs::set_permissions(&readonly, perm).unwrap();
    let _lock = File::options()
        .read(true)
        .share_mode(0)
        .open(&locked)
        .unwrap();

    let ctx = Context::current(Vec::new());
    println!("管理员：{}，回收站：{:?}", ctx.elevated, ctx.recycle_bin);
    let me = std::env::current_exe().unwrap();
    let me = me.file_name().unwrap().to_string_lossy().to_lowercase();
    assert!(ctx.running.contains(&me), "进程列表里没有自己");
    let index = RwLock::new(Index::new());
    let items = clean::scan(&ctx, &index, &Environment::default(), &Progress::default());
    for i in &items {
        println!("{}　{:?}　{:?}", i.name, i.total(), i.blocked);
    }
    let mut temp = items
        .into_iter()
        .find(|i| i.id == "temp")
        .expect("没有扫描到临时文件");
    // 只处理自己创建的文件。
    let real = platform::real_path(&mine).unwrap();
    for f in &mut temp.found {
        f.on = f.path.starts_with(&real);
    }
    let names: Vec<_> = temp
        .found
        .iter()
        .filter(|f| f.on && !f.dir)
        .map(|f| f.path.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names.len(), 4, "{names:?}");

    // 扫描之后，把其中一个文件夹换成指向外面的联接点。
    fs::remove_file(&swapped).unwrap();
    fs::remove_dir(mine.join("swap")).unwrap();
    old(&outside.join("x.tmp"), "1");
    junction(&mine.join("swap"), &outside);

    let out = clean::execute(&[temp], &Progress::default());
    println!("{out:?}");
    assert!(!stale.exists() && !readonly.exists());
    assert!(locked.exists() && mine.join("a/新文件.tmp").exists());
    assert_eq!(fs::read_to_string(precious).unwrap(), "keep me");
    assert!(outside.join("x.tmp").exists(), "跟着联接点删到了外面");
    assert_eq!((out.deleted, out.busy), (2, 1));
}

#[test]
#[ignore = "会往回收站里放一个文件"]
fn recycle_bin_and_guards() {
    let dir = std::env::current_dir()
        .unwrap()
        .join("target")
        .join("live-bin");
    let file = old(&dir.join("sub/删掉我.txt"), "0123456789");
    let before = platform::recycle_bin().expect("读不到回收站");
    platform::move_to_trash(&[file.clone()]).unwrap();
    assert!(!file.exists());
    let after = platform::recycle_bin().unwrap();
    println!("回收站 {before:?} -> {after:?}");
    assert_eq!(after.0, before.0 + 1);

    // 占住文件夹期间不能把它改名或删除，松开之后可以。
    let guard = platform::DirGuard::open(&dir.join("sub")).unwrap();
    assert!(fs::rename(dir.join("sub"), dir.join("moved")).is_err());
    old(&dir.join("sub/仍可增删.txt"), "x");
    fs::remove_file(dir.join("sub/仍可增删.txt")).unwrap();
    drop(guard);
    fs::rename(dir.join("sub"), dir.join("moved")).unwrap();
    fs::remove_dir(dir.join("moved")).unwrap();
}

#[test]
#[ignore = "会临时修改当前用户的右键菜单"]
fn context_menu_can_be_added_and_removed() {
    let key = |k: &str| {
        let path = format!(r"HKCU\Software\Classes\{k}");
        let out = Command::new("reg")
            .args(["query", &path, "/s"])
            .output()
            .unwrap();
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    };
    let keys = [
        r"Directory\shell\autofix.organize",
        r"Directory\shell\autofix.space",
        r"Drive\shell\autofix.space",
    ];
    platform::set_context_menu(true).unwrap();
    for k in keys {
        let text = key(k).unwrap();
        println!("{text}");
        assert!(text.contains("%1"));
    }
    platform::set_context_menu(false).unwrap();
    assert!(keys.iter().all(|k| key(k).is_none()));
    // 重复移除也不出错。
    platform::set_context_menu(false).unwrap();
}

/// 完整执行一次“一键清理”。只在用完就销毁的 CI 机器上运行。
#[test]
#[ignore = "会清理整台电脑"]
fn everything_marked_safe() {
    if std::env::var_os("CI").is_none() {
        println!("不在 CI 上，跳过");
        return;
    }
    let ctx = Context::current(Vec::new());
    let index = RwLock::new(Index::new());
    let system = platform::environment();
    let start = std::time::Instant::now();
    let items = clean::scan(&ctx, &index, &system, &Progress::default());
    println!("扫描用时 {:?}", start.elapsed());
    let allowed = [
        r"\temp\",
        r"\softwaredistribution\download\",
        r"\windows\wer\",
        r"\crashdumps\",
        r"\windows\logs\",
        r"cache",
    ];
    for i in &items {
        println!(
            "{}　全部 {:?}　勾选 {:?}　{:?}",
            i.name,
            i.total(),
            i.chosen(),
            i.blocked
        );
        for f in i.found.iter().filter(|f| f.on) {
            let path = f.path.to_string_lossy().to_lowercase();
            assert!(allowed.iter().any(|a| path.contains(a)), "不该清理 {path}");
        }
    }
    let start = std::time::Instant::now();
    let out = clean::execute(&items, &Progress::default());
    println!(
        "清理用时 {:?}，删除 {} 个，{} 字节，占用 {}，变化 {}",
        start.elapsed(),
        out.deleted,
        out.deleted_bytes,
        out.busy,
        out.changed
    );
    for (p, why) in out.failed.iter().take(20) {
        println!("  {why}　{}", p.display());
    }
    assert_eq!(out.trashed, 0);
    assert!(out.failed.is_empty());
}
