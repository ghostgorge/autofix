//! 批量改名：查找替换、统一格式、编号。
//!
//! 预览只在内存里计算，结果就是执行时的样子：重名和不能用的名字当场指出来，不会悄悄换成别的。

use crate::category::Category;
use crate::chat;
use crate::content;
use crate::naming::FileDate;
use crate::organize::{
    self, Job, Journal, Kept, Log, Move, Outcome, Plan, explain, is_reserved, split_name,
};
use crate::platform::{self, move_no_replace};
use crate::query::Query;
use crate::scan::Progress;
use anyhow::{Context, Result, bail};
use rayon::prelude::*;
use regex::{NoExpand, RegexBuilder};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;

pub const VARIABLES: &[(&str, &str)] = &[
    ("{原名}", "原来的名字（替换之后的）"),
    ("{序号}", "1、2、3……"),
    ("{日期}", "照片的拍摄日期，其他文件是修改日期"),
    ("{文件夹}", "所在文件夹的名字"),
];

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Case {
    #[default]
    Keep,
    Lower,
    Upper,
}

#[derive(Clone, PartialEq, Debug)]
pub struct Options {
    pub find: String,
    pub replace: String,
    pub regex: bool,
    pub match_case: bool,
    /// 查找替换和大小写也作用到扩展名。
    pub extension: bool,
    /// 新名字的格式，不含扩展名。
    pub format: String,
    pub case: Case,
    pub start: u32,
    pub digits: usize,
    /// 编号的顺序：按时间，否则按名称。
    pub by_date: bool,
    /// 只改符合条件的，写法与搜索框相同。
    pub only: String,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            find: String::new(),
            replace: String::new(),
            regex: false,
            match_case: false,
            extension: false,
            format: "{原名}".into(),
            case: Case::Keep,
            start: 1,
            digits: 3,
            by_date: false,
            only: String::new(),
        }
    }
}

impl Options {
    /// 需要知道每个文件的日期。
    pub fn needs_dates(&self) -> bool {
        self.format.contains("{日期}") || (self.by_date && self.format.contains("{序号}"))
    }
}

#[derive(Clone, Debug)]
pub struct Item {
    pub path: PathBuf,
    name: String,
    is_dir: bool,
    size: u64,
    mtime: u32,
    category: Category,
    date: Option<FileDate>,
}

/// 要改名的来源。
#[derive(Clone, PartialEq, Debug)]
pub enum Source {
    /// 一个文件夹里的文件，或者里面的文件夹。
    Folder {
        dir: PathBuf,
        recurse: bool,
        folders: bool,
    },
    /// 用户选中的几项。
    List(Vec<PathBuf>),
}

#[derive(Default, Debug)]
pub struct Items {
    pub items: Vec<Item>,
    pub kept: Vec<Kept>,
    /// 不能改名的，例如隐藏文件和系统文件夹。
    pub ignored: usize,
    root: PathBuf,
    /// 每个文件夹里已有的全部名字，小写。
    names: HashMap<PathBuf, HashSet<String>>,
    /// 每个文件夹各自从头编号。
    per_folder: bool,
}

/// 按人的习惯排序：“第2集”在“第10集”前面。
fn natural(name: &str) -> Vec<(bool, u128, String)> {
    let mut out: Vec<(bool, u128, String)> = Vec::new();
    for c in name.to_lowercase().chars() {
        let digit = c.is_ascii_digit();
        match out.last_mut() {
            Some((false, _, s)) if !digit => s.push(c),
            // 位数太多的不是编号，后面的按文字处理。
            Some((true, n, s)) if digit && s.len() < 30 => {
                *n = *n * 10 + c as u128 - '0' as u128;
                s.push(c);
            }
            _ => out.push((digit, c.to_digit(10).unwrap_or(0) as u128, c.to_string())),
        }
    }
    out
}

/// 读取要改名的文件。`dates` 表示连同照片的拍摄日期一起读。
pub fn collect(source: &Source, dates: bool, progress: &Progress) -> Result<Items> {
    let mut out = Items::default();
    match source {
        Source::Folder {
            dir,
            recurse,
            folders,
        } => {
            let job = Job {
                sources: vec![dir.clone()],
                recurse: *recurse,
                in_place: true,
                ..Job::default()
            };
            let found = organize::renamable(&job, *folders, progress)?;
            out.root = dir.clone();
            out.per_folder = true;
            (out.ignored, out.kept) = (found.ignored, found.kept);
            out.add(found.paths);
        }
        Source::List(list) => {
            let ok = |p: &&PathBuf| {
                let parent = p.parent();
                parent.is_some_and(|d| chat::data_root(d).is_none())
                    && chat::data_root(p).is_none()
                    && platform::protected_reason(p).is_none()
            };
            let (good, bad): (Vec<&PathBuf>, Vec<&PathBuf>) = list.iter().partition(ok);
            out.ignored = bad.len();
            let mut common = good
                .first()
                .and_then(|p| p.parent())
                .unwrap_or(Path::new(""));
            while !good.iter().all(|p| platform::is_within(p, common)) {
                common = common.parent().context("请选择同一个磁盘里的文件")?;
            }
            out.root = common.to_owned();
            out.add(good.into_iter().cloned());
        }
    }
    if dates {
        out.items.par_iter_mut().for_each(|i| {
            if progress.cancel.load(Relaxed) {
                return;
            }
            let taken = content::has_taken_date(&i.name)
                .then(|| content::taken(&i.path))
                .flatten();
            i.date = taken.or_else(|| FileDate::from_mtime(i.mtime));
            progress.items.fetch_add(1, Relaxed);
        });
    }
    if progress.cancel.load(Relaxed) {
        bail!("已取消");
    }
    for i in &out.items {
        let Some(dir) = i.path.parent() else { continue };
        if !out.names.contains_key(dir) {
            let list = fs::read_dir(dir)
                .with_context(|| format!("无法读取 {}", dir.display()))?
                .flatten()
                .map(|e| e.file_name().to_string_lossy().to_lowercase());
            out.names.insert(dir.to_owned(), list.collect());
        }
    }
    Ok(out)
}

impl Items {
    fn add(&mut self, paths: impl IntoIterator<Item = PathBuf>) {
        for path in paths {
            let (Ok(meta), Some(name)) = (
                path.symlink_metadata(),
                path.file_name().and_then(|n| n.to_str()),
            ) else {
                self.ignored += 1;
                continue;
            };
            if platform::is_reparse(&meta) {
                self.ignored += 1;
                continue;
            }
            self.items.push(Item {
                name: name.to_owned(),
                is_dir: meta.is_dir(),
                size: if meta.is_dir() { 0 } else { meta.len() },
                mtime: crate::scan::mtime_of(&meta),
                category: if meta.is_dir() {
                    Category::Other
                } else {
                    Category::of_name(name)
                },
                date: None,
                path,
            });
        }
        // 先按文件夹再按名字，同一个文件夹的排在一起。
        self.items.sort_by_cached_key(|i| {
            let dir = i.path.parent().map(Path::to_owned);
            (dir, natural(&i.name))
        });
    }
}

/// 名字不能用的原因。
fn problem(name: &str, old: &str) -> Option<&'static str> {
    // 只剩下扩展名的 “.txt” 也算空的。
    if name.trim().is_empty() || name.starts_with('.') && !old.starts_with('.') {
        Some("名字是空的")
    } else if name.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|'])
        || name.contains(char::is_control)
    {
        Some("含有不能用于文件名的字符")
    } else if name.ends_with(['.', ' ']) || name.starts_with(' ') {
        Some("开头不能有空格，结尾不能有空格或句点")
    } else if is_reserved(name) {
        Some("是系统保留的名字")
    } else if name.encode_utf16().count() > 255 {
        Some("名字太长")
    } else {
        None
    }
}

/// 查找替换的规则。没有填写查找内容时为 `None`。
fn finder(o: &Options) -> Result<Option<regex::Regex>> {
    if o.find.is_empty() {
        return Ok(None);
    }
    let pattern = if o.regex {
        o.find.clone()
    } else {
        regex::escape(&o.find)
    };
    let built = RegexBuilder::new(&pattern)
        .case_insensitive(!o.match_case)
        .build();
    match built {
        Ok(r) => Ok(Some(r)),
        Err(_) => bail!("正则表达式写得不完整或有误"),
    }
}

fn new_name(
    i: &Item,
    number: u32,
    o: &Options,
    find: Option<&regex::Regex>,
    replace: &str,
) -> String {
    let swap = |s: &str| match find {
        None => s.to_owned(),
        Some(r) if o.regex => r.replace_all(s, replace).into_owned(),
        Some(r) => r.replace_all(s, NoExpand(replace)).into_owned(),
    };
    let (stem, ext) = if i.is_dir {
        (swap(&i.name), String::new())
    } else if o.extension {
        let all = swap(&i.name);
        let (stem, ext) = split_name(&all);
        (stem.to_owned(), ext.to_owned())
    } else {
        let (stem, ext) = split_name(&i.name);
        (swap(stem), ext.to_owned())
    };
    let folder = i.path.parent().and_then(Path::file_name);
    let folder = folder.map(|f| f.to_string_lossy()).unwrap_or_default();
    let date = i.date.map_or_else(|| "未知日期".into(), |d| d.day_text());
    let digits = o.digits;
    // 原名放在最后代入，里面碰巧有“{序号}”也不会再被替换。
    let name = o
        .format
        .replace("{序号}", &format!("{number:0digits$}"))
        .replace("{日期}", &date)
        .replace("{文件夹}", &folder)
        .replace("{原名}", &stem);
    let apply = |s: String| match o.case {
        Case::Keep => s,
        Case::Lower => s.to_lowercase(),
        Case::Upper => s.to_uppercase(),
    };
    let ext = if o.extension { apply(ext) } else { ext };
    let name = apply(name);
    if ext.is_empty() {
        name
    } else {
        format!("{name}.{ext}")
    }
}

/// 程序和代码靠文件名互相引用，默认不改。
fn is_referenced(i: &Item) -> bool {
    !i.is_dir && matches!(i.category, Category::Program | Category::Code)
}

/// 算出每个文件的新名字。`chosen` 是用户手动勾选或去掉的。
pub fn preview(items: &Items, chosen: &HashMap<PathBuf, bool>, o: &Options) -> Result<Plan> {
    let find = finder(o)?;
    // 用惯了的写法是 $1，这里的语法要写成 ${1} 才不会和后面的字母连在一起。
    let groups = regex::Regex::new(r"\$(\d+)").expect("固定的表达式");
    let replace = if o.regex {
        groups.replace_all(&o.replace, "$${${1}}").into_owned()
    } else {
        o.replace.clone()
    };
    if !o.format.contains('{') && !o.format.is_empty() && items.items.len() > 1 {
        bail!("新名字里至少要有 {{原名}} 或 {{序号}}，否则所有文件都会重名");
    }
    let mut rest = o.format.clone();
    for (v, _) in VARIABLES {
        rest = rest.replace(v, "");
    }
    if rest.contains(['{', '}']) {
        let names: Vec<_> = VARIABLES.iter().map(|v| v.0).collect();
        bail!("新名字里有不认识的变量，可用：{}", names.join(" "));
    }
    let only = Query::parse(&o.only).map_err(|e| anyhow::anyhow!("“只改这些”的条件有误：{e}"))?;
    let mut list: Vec<&Item> = items
        .items
        .iter()
        .filter(|i| {
            let folder = i.path.parent().unwrap_or(&i.path).to_string_lossy();
            only.is_empty() || only.matches_as(&folder, &i.name, i.size, i.mtime)
        })
        .collect();
    if o.by_date {
        // 稳定排序，同一天的仍按时间和名称。
        list.sort_by_key(|i| {
            let dir = items.per_folder.then(|| i.path.parent());
            let day = i.date.map(|d| (d.year, d.month, d.day));
            (dir, day, i.mtime)
        });
    }

    let mut plan = Plan {
        sources: vec![items.root.clone()],
        dest: items.root.clone(),
        ignored: items.ignored,
        kept: items.kept.clone(),
        in_place_only: true,
        exact: true,
        ..Plan::default()
    };
    let (mut number, mut folder) = (o.start, None);
    for i in list {
        let dir = i.path.parent().unwrap_or(&i.path);
        if items.per_folder && folder != Some(dir) {
            (number, folder) = (o.start, Some(dir));
        }
        let on = chosen.get(&i.path).copied().unwrap_or(!is_referenced(i));
        let name = new_name(i, number, o, find.as_ref(), &replace);
        // 去掉勾选的不占编号。
        number += on as u32;
        if name == i.name {
            plan.in_place += 1;
            continue;
        }
        let bad = problem(&name, &i.name);
        let tip = match bad {
            Some(why) => Some(why.to_owned()),
            None if is_referenced(i) => {
                Some("程序和代码靠文件名互相引用，改名后可能无法运行".to_owned())
            }
            None if !i.is_dir && split_name(&name).1 != split_name(&i.name).1 => {
                Some("扩展名变了，可能不能双击打开".to_owned())
            }
            None => None,
        };
        let shown = dir.strip_prefix(&items.root).unwrap_or(dir);
        plan.moves.push(Move {
            src: i.path.clone(),
            folder: shown.to_string_lossy().into_owned(),
            // 不能用的名字也要显示出来，它不会被执行。
            dest: join(dir, &name),
            size: i.size,
            category: i.category,
            is_dir: i.is_dir,
            enabled: on && bad.is_none(),
            tip,
        });
    }
    refuse_clashes(&mut plan, items);
    // 编号按时间时，不同文件夹可能交错，显示时仍要归在一起。
    plan.moves.sort_by(|a, b| a.folder.cmp(&b.folder));
    Ok(plan)
}

/// 名字里有斜杠时 `join` 会换到别的文件夹，这里保证仍在原来的文件夹里。
fn join(dir: &Path, name: &str) -> PathBuf {
    dir.join(name.replace(['\\', '/'], "∕"))
}

fn lower(p: &Path) -> String {
    let name = p.file_name().unwrap_or_default();
    name.to_string_lossy().to_lowercase()
}

/// 去掉会重名的。被去掉的保留原名，可能又占住别人要用的名字，所以要反复检查到不再变化。
fn refuse_clashes(plan: &mut Plan, items: &Items) {
    loop {
        // 正在改名的会让出原来的名字。
        let moving = plan.moves.iter().filter(|m| m.enabled);
        let freed: HashSet<(PathBuf, String)> = moving
            .map(|m| (m.src.parent().unwrap_or(&m.src).to_owned(), lower(&m.src)))
            .collect();
        let mut used: HashSet<(PathBuf, String)> = HashSet::new();
        let mut changed = false;
        for m in plan.moves.iter_mut().filter(|m| m.enabled) {
            let dir = m.src.parent().unwrap_or(&m.src).to_owned();
            let to = (dir.clone(), lower(&m.dest));
            let exists = items.names.get(&dir).is_some_and(|n| n.contains(&to.1));
            let twin = used.contains(&to);
            if twin || (exists && !freed.contains(&to)) {
                m.enabled = false;
                m.tip = Some(if twin {
                    "和另一个文件的新名字重复".into()
                } else {
                    "已经有同名的文件".into()
                });
                changed = true;
            } else {
                used.insert(to);
            }
        }
        if !changed {
            return;
        }
    }
}

/// 严格按预览改名。名字互相占用时先腾出位置，例如把 1、2、3 改成 2、3、4，或者两个文件互换名字。
pub(crate) fn execute(plan: &Plan, progress: &Progress, journal: &mut Journal) -> Result<Outcome> {
    let mut out = Outcome::default();
    let mut moves: Vec<&Move> = plan.moves.iter().filter(|m| m.enabled).collect();
    // 先改里面的，外层文件夹改名后里面的路径才不会失效。
    moves.sort_by_key(|m| std::cmp::Reverse(m.src.components().count()));
    let key = |p: &Path| (p.parent().map(Path::to_owned), lower(p));
    let owner: HashMap<_, usize> = moves
        .iter()
        .enumerate()
        .map(|(i, m)| (key(&m.src), i))
        .collect();
    let mut done = vec![false; moves.len()];
    // 暂时挪开的文件现在的位置。
    let mut aside: HashMap<usize, PathBuf> = HashMap::new();
    for first in 0..moves.len() {
        // 沿着“我要的名字现在是谁的”一路找下去，从最后一个开始改。
        let (mut chain, mut inside) = (Vec::new(), HashSet::new());
        let mut next = Some(first);
        while let Some(i) = next.filter(|&i| !done[i]) {
            if !inside.insert(i) {
                // 绕了一圈回到自己，先把它挪开。
                let m = moves[i];
                if i != chain[chain.len() - 1] {
                    let tmp = m.src.with_file_name(format!(".autofix-{i}.tmp"));
                    if step(journal, &m.src, &tmp).is_ok() {
                        aside.insert(i, tmp);
                    }
                }
                break;
            }
            chain.push(i);
            next = owner.get(&key(&moves[i].dest)).copied();
        }
        while let Some(i) = chain.pop() {
            let m = moves[i];
            done[i] = true;
            if progress.cancel.load(Relaxed) && !aside.contains_key(&i) {
                out.cancelled = true;
                continue;
            }
            let from = aside.get(&i).unwrap_or(&m.src);
            match step(journal, from, &m.dest) {
                Ok(()) => {
                    out.moved += 1;
                    out.bytes += m.size;
                }
                Err(e) => {
                    let mut why = match e.downcast_ref::<io::Error>().map(io::Error::kind) {
                        Some(io::ErrorKind::AlreadyExists) => "已经有同名的文件".to_owned(),
                        _ => explain(&e),
                    };
                    let mut at = m.src.clone();
                    // 挪开的要放回去，放不回去就告诉用户它现在叫什么。
                    if let Some(tmp) = aside.get(&i)
                        && step(journal, tmp, &m.src).is_err()
                    {
                        why.push_str("，暂时改成了这个名字");
                        at = tmp.clone();
                    }
                    out.failed.push((at, why));
                }
            }
            progress.items.fetch_add(1, Relaxed);
        }
    }
    Ok(out)
}

fn step(journal: &mut Journal, from: &Path, to: &Path) -> Result<()> {
    journal.write(&Log::Move {
        from: from.to_owned(),
        to: to.to_owned(),
    })?;
    move_no_replace(from, to).map_err(|e| {
        let _ = journal.write(&Log::Failed);
        e.into()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use tempfile::TempDir;

    fn setup(files: &[&str]) -> TempDir {
        let t = tempfile::tempdir().unwrap();
        for f in files {
            let p = t.path().join("src").join(f);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, f).unwrap();
        }
        t
    }

    fn folder(t: &TempDir, recurse: bool, folders: bool) -> Source {
        Source::Folder {
            dir: t.path().join("src"),
            recurse,
            folders,
        }
    }

    fn items(t: &TempDir) -> Items {
        collect(&folder(t, true, false), true, &Progress::default()).unwrap()
    }

    /// 旧名 → 新名；不会执行的后面带上原因。
    fn show(plan: &Plan) -> BTreeMap<String, String> {
        let name = |p: &Path| p.file_name().unwrap().to_string_lossy().into_owned();
        plan.moves
            .iter()
            .map(|m| {
                let tip = m.tip.clone().filter(|_| !m.enabled);
                let tip = tip.map(|t| format!(" ✗{t}")).unwrap_or_default();
                (name(&m.src), format!("{}{tip}", name(&m.dest)))
            })
            .collect()
    }

    fn change(t: &TempDir, o: &Options) -> BTreeMap<String, String> {
        show(&preview(&items(t), &HashMap::new(), o).unwrap())
    }

    fn want<const N: usize>(list: [(&str, &str); N]) -> BTreeMap<String, String> {
        list.map(|(a, b)| (a.to_owned(), b.to_owned())).into()
    }

    fn files(t: &TempDir) -> BTreeMap<String, String> {
        let dir = t.path().join("src");
        let list = fs::read_dir(dir).unwrap().flatten();
        list.filter(|e| e.path().is_file())
            .map(|e| {
                let text = fs::read_to_string(e.path()).unwrap();
                (e.file_name().to_string_lossy().into_owned(), text)
            })
            .collect()
    }

    fn run(t: &TempDir, o: &Options) -> Outcome {
        let plan = preview(&items(t), &HashMap::new(), o).unwrap();
        let history = t.path().join("history");
        organize::execute(&plan, &Progress::default(), &history).unwrap()
    }

    fn undo(t: &TempDir) {
        let list = organize::sessions(&t.path().join("history"));
        assert!(list[0].renamed);
        let u = organize::undo(&list[0].journal).unwrap();
        assert!(u.failed.is_empty() && u.missing == 0, "{u:?}");
    }

    #[test]
    fn find_and_replace() {
        let t = setup(&["IMG_01.JPG", "img_02.jpg", "a.b.txt", "说明.txt"]);
        let o = |find: &str, replace: &str| Options {
            find: find.into(),
            replace: replace.into(),
            ..Options::default()
        };
        let both = want([("IMG_01.JPG", "旅行_01.JPG"), ("img_02.jpg", "旅行_02.jpg")]);
        assert_eq!(change(&t, &o("img", "旅行")), both);
        let mut one = o("img", "旅行");
        one.match_case = true;
        assert_eq!(change(&t, &one), want([("img_02.jpg", "旅行_02.jpg")]));
        // 点和 $ 都是普通字符。
        assert_eq!(change(&t, &o(".", "$1")), want([("a.b.txt", "a$1b.txt")]));
        let mut re = o(r"^(\D+)_(\d+)$", "$2a$1");
        re.regex = true;
        let swapped = want([("IMG_01.JPG", "01aIMG.JPG"), ("img_02.jpg", "02aimg.jpg")]);
        assert_eq!(change(&t, &re), swapped);
        re.find = "(".into();
        assert!(preview(&items(&t), &HashMap::new(), &re).is_err());
        let mut ext = o("jpg", "jpeg");
        ext.extension = true;
        ext.case = Case::Lower;
        let plan = preview(&items(&t), &HashMap::new(), &ext).unwrap();
        assert_eq!(show(&plan)["IMG_01.JPG"], "img_01.jpeg");
        assert!(plan.moves[0].tip.as_ref().unwrap().contains("扩展名"));
        let mut only = o("", "");
        only.format = "x{原名}".into();
        only.only = "ext:txt".into();
        assert_eq!(change(&t, &only).len(), 2);
    }

    #[test]
    fn numbers_and_dates() {
        let t = setup(&["第10集.mp4", "第2集.mp4", "第1集.mp4", "sub/b.mp4", "x.exe"]);
        let mut o = Options {
            format: "{文件夹} {序号}".into(),
            digits: 2,
            start: 5,
            ..Options::default()
        };
        let mut all = want([
            ("第1集.mp4", "src 05.mp4"),
            ("第2集.mp4", "src 06.mp4"),
            ("第10集.mp4", "src 07.mp4"),
            ("b.mp4", "sub 05.mp4"),
        ]);
        let exe = " ✗程序和代码靠文件名互相引用，改名后可能无法运行";
        all.insert("x.exe".into(), format!("src 05.exe{exe}"));
        assert_eq!(change(&t, &o), all);
        // 没有勾选的不占编号，手动勾选的程序也可以改。
        let src = t.path().join("src");
        let chosen = [("第1集.mp4", false), ("x.exe", true)];
        let chosen = chosen.map(|(n, on)| (src.join(n), on)).into();
        let got = show(&preview(&items(&t), &chosen, &o).unwrap());
        assert_eq!(got["x.exe"], "src 05.exe");
        assert_eq!(got["第2集.mp4"], "src 06.mp4");

        let day = |n: &str, d: u64| {
            let f = fs::File::options().write(true).open(src.join(n)).unwrap();
            let time = std::time::Duration::from_secs(1_700_000_000 + d * 86400);
            f.set_modified(std::time::UNIX_EPOCH + time).unwrap();
        };
        day("第10集.mp4", 0);
        day("第1集.mp4", 1);
        day("第2集.mp4", 2);
        o.format = "{日期}_{序号}".into();
        o.by_date = true;
        o.only = "第".into();
        let got = change(&t, &o);
        assert!(got["第10集.mp4"].ends_with("_05.mp4"), "{got:?}");
        assert!(got["第1集.mp4"].starts_with("2023-11-"), "{got:?}");
        assert!(got["第2集.mp4"].ends_with("_07.mp4"), "{got:?}");
        for bad in ["固定", "{没有}", "{原名"] {
            o.format = bad.into();
            assert!(preview(&items(&t), &HashMap::new(), &o).is_err(), "{bad}");
        }
    }

    #[test]
    fn bad_names_are_refused() {
        let t = setup(&["a1.txt", "a2.txt", "b.txt", "aux1.txt"]);
        let o = |find: &str, replace: &str| Options {
            find: find.into(),
            replace: replace.into(),
            regex: true,
            ..Options::default()
        };
        // 第一个改成 a，第二个重复；b 已经存在。
        let got = change(&t, &o(r"^a\d$", "a"));
        assert_eq!(got["a1.txt"], "a.txt");
        assert_eq!(got["a2.txt"], "a.txt ✗和另一个文件的新名字重复");
        assert_eq!(
            change(&t, &o("^a1$", "B"))["a1.txt"],
            "B.txt ✗已经有同名的文件"
        );
        assert!(change(&t, &o("^aux1$", "aux"))["aux1.txt"].contains("保留"));
        assert!(change(&t, &o("^b$", r"x/../y"))["b.txt"].contains("字符"));
        assert!(change(&t, &o("^b$", ""))["b.txt"].contains("空的"));
        assert!(change(&t, &o("^b$", &"长".repeat(300)))["b.txt"].contains("太长"));
        // b 要的名字被 a1 占着，而 a1 自己改不成，所以 b 也不能改。
        let mut chain = o("^(a1|b)$", "$1");
        chain.find = "^a1$|^b$".into();
        chain.format = "a{序号}".into();
        chain.digits = 1;
        chain.only = "b.txt".into();
        assert_eq!(change(&t, &chain)["b.txt"], "a1.txt ✗已经有同名的文件");
        // 全都没有执行，文件不变。
        assert_eq!(run(&t, &chain).moved, 0);
        assert_eq!(files(&t).len(), 4);
        assert!(organize::sessions(&t.path().join("history")).is_empty());
    }

    #[test]
    fn names_can_shift_and_swap() {
        let t = setup(&["1.txt", "2.txt", "3.txt", "9.txt"]);
        let before = files(&t);
        // 1→2→3→4：都要用别人正占着的名字。
        let shift = Options {
            format: "{序号}".into(),
            start: 2,
            digits: 1,
            only: "size:>0".into(),
            ..Options::default()
        };
        let out = run(&t, &shift);
        assert_eq!((out.moved, out.failed.len()), (4, 0), "{out:?}");
        let after = files(&t);
        for (new, old) in [("2", "1"), ("3", "2"), ("4", "3"), ("5", "9")] {
            assert_eq!(after[&format!("{new}.txt")], format!("{old}.txt"));
        }
        undo(&t);
        assert_eq!(files(&t), before);

        // 两两互换，绕成一圈。
        let t = setup(&["a-b.txt", "b-a.txt", "c.txt"]);
        let before = files(&t);
        let swap = Options {
            find: r"^(\w)-(\w)$".into(),
            replace: "$2-$1".into(),
            regex: true,
            ..Options::default()
        };
        let out = run(&t, &swap);
        assert_eq!((out.moved, out.failed.len()), (2, 0), "{out:?}");
        let after = files(&t);
        assert_eq!(after["a-b.txt"], "b-a.txt");
        assert_eq!(after["b-a.txt"], "a-b.txt");
        assert_eq!(after.len(), 3);
        undo(&t);
        assert_eq!(files(&t), before);
    }

    #[test]
    fn only_the_case_changes() {
        let t = setup(&["ReadMe.TXT", "photo.jpg"]);
        let before = files(&t);
        let o = Options {
            case: Case::Upper,
            extension: true,
            ..Options::default()
        };
        assert_eq!(run(&t, &o).moved, 2);
        let after: Vec<String> = files(&t).into_keys().collect();
        assert_eq!(after, ["PHOTO.JPG", "README.TXT"]);
        undo(&t);
        assert_eq!(files(&t), before);
    }

    #[test]
    fn folders_and_chosen_files() {
        let t = setup(&[
            "旅行 1/a.jpg",
            "旅行 2/b.jpg",
            "旅行 2/深/c.jpg",
            "旅行.txt",
        ]);
        let src = t.path().join("src");
        let o = Options {
            find: "旅行".into(),
            replace: "游记".into(),
            ..Options::default()
        };
        let only = collect(&folder(&t, false, true), false, &Progress::default()).unwrap();
        let plan = preview(&only, &HashMap::new(), &o).unwrap();
        assert_eq!(
            show(&plan),
            want([("旅行 1", "游记 1"), ("旅行 2", "游记 2")])
        );
        // 选中的文件夹和它里面的文件一起改。
        let list = Source::List(vec![src.join("旅行 2"), src.join("旅行 2/b.jpg")]);
        let list = collect(&list, false, &Progress::default()).unwrap();
        let o = Options {
            format: "{原名}!".into(),
            ..Options::default()
        };
        let plan = preview(&list, &HashMap::new(), &o).unwrap();
        let history = t.path().join("history");
        let out = organize::execute(&plan, &Progress::default(), &history).unwrap();
        assert_eq!((out.moved, out.failed.len()), (2, 0), "{out:?}");
        assert!(src.join("旅行 2!/b!.jpg").exists());
        undo(&t);
        assert!(src.join("旅行 2/b.jpg").exists());
    }
}
