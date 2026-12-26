//! 清理残留：注册表、服务和计划任务先备份再删除，文件一律移到回收站。

use super::scan::{Case, Rules, SERVICES, Thing, removable};
use super::system::{DWORD, Hive, Key, RawValue, SZ, System};
use crate::clean::Chain;
use crate::platform;
use crate::scan::Progress;
use crate::software::Environment;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;

#[derive(Default, Debug)]
pub struct Outcome {
    /// 移到回收站的文件夹和快捷方式。
    pub trashed: u64,
    pub bytes: u64,
    /// 删除的注册表项、服务和计划任务。
    pub entries: u64,
    /// 备份所在的文件夹。
    pub backup: Option<PathBuf>,
    pub failed: Vec<(String, String)>,
    pub cancelled: bool,
}

/// 把勾选的残留清理掉。`backups` 是存放备份的文件夹。
pub fn remove(
    cases: &[Case],
    env: &Environment,
    sys: &dyn System,
    backups: &Path,
    progress: &Progress,
) -> Outcome {
    let mut out = Outcome::default();
    for case in cases {
        let chosen: Vec<&Thing> = case
            .found
            .iter()
            .filter(|l| l.on)
            .map(|l| &l.thing)
            .collect();
        // 先停服务、删计划任务，文件才不会被占用；登记信息最后删，中途停下还能重新来过。
        let order = |t: &&&Thing| match t {
            Thing::Service(_) => 0,
            Thing::Task(_) => 1,
            Thing::File(_) => 2,
            Thing::Folder(_) => 3,
            Thing::Value(..) => 4,
            Thing::Key(_) => 5,
        };
        let mut steps: Vec<&&Thing> = chosen.iter().collect();
        steps.sort_by_key(order);
        let mut backup = Backup::new(backups, &case.app.name);
        let rules = Rules::new(&case.app, env);
        let mut stuck = false;
        for t in steps {
            if progress.cancel.load(Relaxed) {
                out.cancelled = true;
                return out;
            }
            let done = match t {
                Thing::File(p) | Thing::Folder(p) => trash(p, &rules)
                    .map(|()| {
                        out.trashed += 1;
                        out.bytes += case.size_of(t);
                    })
                    .inspect_err(|_| stuck = true),
                // 已经被别的步骤顺带删掉了。
                Thing::Key(k) if !sys.exists(k) => Ok(()),
                Thing::Key(k) if stuck && case.app.key() == Some(k) => {
                    Err("文件还没清理完，先留着它在软件列表里的登记，方便再试一次".into())
                }
                _ => backup
                    .save(t, sys)
                    .map_err(|e| format!("没有备份成功，所以没有删除：{e}"))
                    .and_then(|()| {
                        out.backup = Some(backups.to_owned());
                        delete(t, sys).map_err(|e| explain(&e))
                    })
                    .map(|()| out.entries += 1),
            };
            if let Err(e) = done {
                out.failed.push((t.to_string(), e));
            }
            progress.items.fetch_add(1, Relaxed);
        }
    }
    out
}

fn explain(e: &io::Error) -> String {
    match e.kind() {
        io::ErrorKind::PermissionDenied => "需要管理员权限".into(),
        _ => e.to_string(),
    }
}

fn delete(t: &Thing, sys: &dyn System) -> io::Result<()> {
    let done = match t {
        Thing::Key(k) if removable(k) => sys.delete_key(k),
        Thing::Value(k, name) => sys.delete_value(k, name),
        Thing::Service(name) => sys.delete_service(name),
        Thing::Task(name) => sys.delete_task(name),
        _ => Err(io::Error::other("这一项属于系统，不能删除")),
    };
    match done {
        // 别的步骤顺带删掉了。
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        r => r,
    }
}

fn trash(path: &Path, rules: &Rules<'_>) -> Result<(), String> {
    let meta = match path.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        r => r.map_err(|e| explain(&e))?,
    };
    let parent = path.parent().ok_or("不能移动整个磁盘")?;
    // 占住上级文件夹再检查，路径就不会在检查之后被换成指向别处的链接。
    let mut chain = Chain::default();
    chain.enter(parent).map_err(|e| explain(&e))?;
    if platform::is_reparse(&meta) || meta.is_dir() && !rules.allows(path) {
        return Err("这个位置不属于它，已跳过".into());
    }
    if meta.is_dir()
        && let Some(p) = platform::running_in(path)
    {
        return Err(format!("{p} 正在运行，关闭后再试"));
    }
    platform::move_to_trash(&[path.to_owned()]).map_err(|e| {
        if rules.is_locked_area(path) && !platform::is_elevated() {
            "需要管理员权限".into()
        } else {
            e
        }
    })?;
    if path.symlink_metadata().is_ok() {
        return Err("里面有文件正在使用，关闭相关软件后再试".into());
    }
    drop(chain);
    // 厂商文件夹、开始菜单文件夹空了就一起去掉；不是空的会失败，正好保留。
    if rules.allows(parent) && rules.is_app_area(parent) {
        let _ = fs::remove_dir(parent);
    }
    Ok(())
}

/// 一个软件的备份文件，有内容时才会创建。
struct Backup {
    dir: PathBuf,
    stem: String,
    file: Option<fs::File>,
    tasks: u32,
}

impl Backup {
    fn new(dir: &Path, app: &str) -> Backup {
        let clean = |c: char| {
            if c.is_control() || r#"\/:*?"<>|"#.contains(c) {
                '_'
            } else {
                c
            }
        };
        let name: String = app.chars().take(60).map(clean).collect();
        let time = chrono::Local::now().format("%Y-%m-%d %H%M%S%.3f");
        Backup {
            dir: dir.to_owned(),
            stem: format!("{time} {}", name.trim_end_matches(['.', ' '])),
            file: None,
            tasks: 0,
        }
    }

    fn save(&mut self, t: &Thing, sys: &dyn System) -> io::Result<()> {
        let mut text = String::new();
        match t {
            Thing::Key(k) => export(sys, k, &mut text, 0)?,
            Thing::Service(n) => export(
                sys,
                &Key::new(Hive::Machine, SERVICES).child(n),
                &mut text,
                0,
            )?,
            Thing::Value(k, name) => {
                let v = sys.value(k, name).ok_or(io::ErrorKind::NotFound)?;
                let _ = write!(text, "[{k}]\r\n{}\r\n", line(&v));
            }
            Thing::Task(name) => {
                let xml = sys.task_xml(name)?;
                self.tasks += 1;
                let file = format!("{} 计划任务{}.xml", self.stem, self.tasks);
                let mut f = self.create(&file)?;
                f.write_all(&xml)?;
                return f.sync_all();
            }
            Thing::File(_) | Thing::Folder(_) => return Ok(()),
        }
        text.push_str("\r\n");
        if self.file.is_none() {
            let mut f = self.create(&format!("{}.reg", self.stem))?;
            f.write_all(&[0xFF, 0xFE])?;
            f.write_all(&utf16("Windows Registry Editor Version 5.00\r\n\r\n"))?;
            self.file = Some(f);
        }
        let f = self.file.as_mut().unwrap();
        f.write_all(&utf16(&text))?;
        f.sync_all()
    }

    fn create(&self, name: &str) -> io::Result<fs::File> {
        fs::create_dir_all(&self.dir)?;
        fs::File::create_new(self.dir.join(name))
    }
}

fn utf16(text: &str) -> Vec<u8> {
    text.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

/// 按注册表编辑器的格式导出一项和它的全部下级。有任何一处读不到就失败，不留残缺的备份。
fn export(sys: &dyn System, key: &Key, out: &mut String, depth: u32) -> io::Result<()> {
    if depth > 100 {
        return Err(io::Error::other("层次太深"));
    }
    let _ = write!(out, "[{key}]\r\n");
    for v in sys.values(key)? {
        let _ = write!(out, "{}\r\n", line(&v));
    }
    out.push_str("\r\n");
    for name in sys.keys(key)? {
        export(sys, &key.child(&name), out, depth + 1)?;
    }
    Ok(())
}

/// .reg 文件里的一行：`"名称"="内容"` 或十六进制。
fn line(v: &RawValue) -> String {
    let quote = |s: &str| format!("\"{}\"", s.replace('\\', r"\\").replace('"', "\\\""));
    let name = match v.name.as_str() {
        "" => "@".to_owned(),
        n => quote(n),
    };
    // 只有写回去仍然一字不差时才用易读的写法。
    let plain = v.raw_text().filter(|t| {
        v.kind == SZ && !t.contains(char::is_control) && RawValue::sz("", t).data == v.data
    });
    if let Some(t) = plain {
        return format!("{name}={}", quote(&t));
    }
    if v.kind == DWORD
        && let Ok(n) = v.data.as_slice().try_into()
    {
        return format!("{name}=dword:{:08x}", u32::from_le_bytes(n));
    }
    let mut out = match v.kind {
        3 => format!("{name}=hex:"),
        k => format!("{name}=hex({k:x}):"),
    };
    for (i, b) in v.data.iter().enumerate() {
        if i > 0 {
            out.push(',');
            if i % 24 == 0 {
                out.push_str("\\\r\n  ");
            }
        }
        let _ = write!(out, "{b:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::scan::tests::Pc;
    use super::super::{Leftover, scan};
    use super::*;
    use crate::software::Registered;

    #[test]
    fn writes_registry_files() {
        assert_eq!(line(&RawValue::sz("", r#"C:\a "b""#)), r#"@="C:\\a \"b\"""#);
        assert_eq!(line(&RawValue::sz(r"a\b", "中文")), r#""a\\b"="中文""#);
        let v = |kind, data: &[u8]| RawValue {
            name: "n".into(),
            kind,
            data: data.to_vec(),
        };
        assert_eq!(line(&v(4, &[1, 2, 0, 0xff])), r#""n"=dword:ff000201"#);
        assert_eq!(line(&v(4, &[1])), r#""n"=hex(4):01"#);
        assert_eq!(line(&v(3, &[])), r#""n"=hex:"#);
        // 换行和没有结尾标记的文字，用十六进制才能原样写回。
        assert_eq!(line(&v(1, &[10, 0, 0, 0])), r#""n"=hex(1):0a,00,00,00"#);
        assert_eq!(line(&v(1, &[65, 0])), r#""n"=hex(1):41,00"#);
        assert_eq!(line(&v(2, &[65, 0, 0, 0])), r#""n"=hex(2):41,00,00,00"#);
        let long = line(&v(3, &[7; 30]));
        assert_eq!(long.matches("07").count(), 30);
        assert_eq!(long.matches(",\\\r\n  07").count(), 1);
    }

    fn go(pc: &Pc, app: &Registered, on: impl Fn(&Leftover) -> bool) -> Outcome {
        let p = Progress::default();
        let mut cases = scan(vec![app.clone()], &pc.env, &pc.sys, &p);
        for l in cases.iter_mut().flat_map(|c| &mut c.found) {
            l.on = on(l);
        }
        remove(&cases, &pc.env, &pc.sys, &pc.at("backup"), &p)
    }

    #[test]
    fn backs_up_then_removes() {
        let mut pc = Pc::new();
        let app = pc.app("Foo: App", "Acme", "Program Files/Acme/Foo App");
        let key = app.key().unwrap().clone();
        let mine = Key::new(Hive::User, r"SOFTWARE\Acme\Foo App");
        pc.sys
            .put(&mine.child("deep"), vec![RawValue::sz("x", "1")]);
        let out = go(&pc, &app, |l| l.sure);
        assert_eq!((out.entries, out.failed.len()), (2, 0), "{out:?}");
        assert!(!pc.sys.exists(&key) && !pc.sys.exists(&mine));
        assert!(pc.sys.exists(&Key::new(Hive::User, r"SOFTWARE\Acme")));
        let file = fs::read_dir(out.backup.unwrap())
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        let name = file.file_name().into_string().unwrap();
        assert!(name.ends_with("Foo_ App.reg"), "{name}");
        let units = fs::read(file.path()).unwrap();
        let units = units.chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]]));
        let text = String::from_utf16(&units.collect::<Vec<_>>()).unwrap();
        assert!(text.starts_with("\u{feff}Windows Registry Editor Version 5.00\r\n\r\n["));
        assert!(
            text.contains("[HKEY_CURRENT_USER\\SOFTWARE\\Acme\\Foo App\\deep]\r\n\"x\"=\"1\"\r\n")
        );
    }

    #[test]
    fn nothing_is_deleted_without_a_backup() {
        let mut pc = Pc::new();
        let app = pc.app("Foo App", "", "");
        // 备份文件夹的位置被一个文件占着。
        pc.file("backup");
        let out = go(&pc, &app, |_| true);
        assert_eq!((out.entries, out.failed.len()), (0, 1));
        assert!(pc.sys.exists(app.key().unwrap()));
    }

    #[test]
    fn stays_listed_until_the_files_are_gone() {
        let mut pc = Pc::new();
        let app = pc.app("Foo App", "", "");
        pc.app("Bar", "", "Program Files/Bar");
        pc.file("Program Files/Bar/bar.exe");
        let key = app.key().unwrap().clone();
        let mut found = scan(vec![app.clone()], &pc.env, &pc.sys, &Progress::default())[0]
            .found
            .clone();
        // 这个文件夹清理不掉。
        found.push(Leftover {
            thing: Thing::Folder(pc.at("Program Files/Bar")),
            ..found[0].clone()
        });
        let case = Case { app, found };
        let out = remove(
            &[case],
            &pc.env,
            &pc.sys,
            &pc.at("backup"),
            &Progress::default(),
        );
        assert_eq!((out.entries, out.failed.len()), (0, 2), "{out:?}");
        assert!(pc.sys.exists(&key));
    }

    #[test]
    fn refuses_what_does_not_belong() {
        let mut pc = Pc::new();
        let app = pc.app("Foo App", "", "");
        pc.app("Bar", "", "Program Files/Bar");
        pc.file("Program Files/Bar/bar.exe");
        let bad = |thing| Leftover {
            thing,
            why: String::new(),
            sure: true,
            on: true,
            size: 0,
            files: 0,
        };
        // 即使清单被弄错，动手前也会再核对一遍。
        let found = vec![
            bad(Thing::Folder(pc.at("Program Files"))),
            bad(Thing::Folder(pc.at("Program Files/Bar"))),
            bad(Thing::Folder(pc.at("Windows"))),
            bad(Thing::Key(Key::new(Hive::User, r"SOFTWARE\Microsoft"))),
        ];
        pc.sys
            .put(&Key::new(Hive::User, r"SOFTWARE\Microsoft\x"), vec![]);
        let case = Case { app, found };
        let out = remove(
            &[case],
            &pc.env,
            &pc.sys,
            &pc.at("backup"),
            &Progress::default(),
        );
        assert_eq!(
            (out.trashed, out.entries, out.failed.len()),
            (0, 0, 4),
            "{out:?}"
        );
        assert!(pc.at("Program Files/Bar/bar.exe").exists() && pc.at("Windows").exists());
        assert!(
            pc.sys
                .exists(&Key::new(Hive::User, r"SOFTWARE\Microsoft\x"))
        );
    }
}
