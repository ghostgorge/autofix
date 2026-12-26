//! 软件页的“卸载”部分：列表、卸载过程和残留清单。

use super::search_view::chip;
use super::task::Task;
use super::{Action, Env, empty_state, format, theme};
use crate::config;
use crate::platform;
use crate::scan::Progress;
use crate::software::{Item, Kind, Origin, Registered};
use crate::uninstall::{self, Case, Leftover, Outcome, Thing, export, run};
use chrono::{Days, Local, NaiveDate};
use eframe::egui::{
    self, Align, Button, ColorImage, Frame, Label, Layout, Margin, ProgressBar, RichText,
    ScrollArea, Sense, Spinner, TextEdit, TextureHandle, Ui, vec2,
};
use egui_extras::{Column, TableBuilder};
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::Duration;

/// 多少天之内装的算“最近安装”。
const RECENT: u64 = 14;

#[derive(Clone, Copy, PartialEq)]
enum Sort {
    Name,
    Publisher,
    Date,
    Size,
}

#[derive(Clone, Copy, PartialEq)]
enum Show {
    All,
    Kind(Kind),
    Recent,
    Broken,
}

/// 图标边长，按 200% 缩放也清楚。
const ICON: usize = 40;

/// 软件图标，盘点之后在后台慢慢取。
#[derive(Default)]
pub struct Icons {
    loaded: Arc<Mutex<HashMap<String, ColorImage>>>,
    textures: HashMap<String, TextureHandle>,
}

impl Icons {
    /// 返回在后台线程里执行的加载过程。
    pub fn loader(&self, ctx: egui::Context) -> impl FnOnce(&[Item]) + Send + 'static {
        let slot = self.loaded.clone();
        move |items| {
            let sources = items.iter().filter_map(|i| i.app.as_ref()?.icon.as_ref());
            for (n, source) in sources.enumerate() {
                if slot.lock().contains_key(source) {
                    continue;
                }
                if let Some(pixels) = platform::icon(source, ICON) {
                    let image = ColorImage::from_rgba_premultiplied([ICON, ICON], &pixels);
                    slot.lock().insert(source.clone(), image);
                }
                if n % 20 == 0 {
                    ctx.request_repaint();
                }
            }
            ctx.request_repaint();
        }
    }

    fn show(&mut self, ui: &mut Ui, name: &str, source: Option<&String>) {
        let (rect, _) = ui.allocate_exact_size(vec2(20.0, 20.0), Sense::hover());
        if let Some(source) = source {
            if !self.textures.contains_key(source)
                && let Some(image) = self.loaded.lock().get(source)
            {
                let options = egui::TextureOptions::LINEAR;
                let t = ui.ctx().load_texture(source, image.clone(), options);
                self.textures.insert(source.clone(), t);
            }
            if let Some(t) = self.textures.get(source) {
                let uv = egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0));
                ui.painter().image(t.id(), rect, uv, egui::Color32::WHITE);
                return;
            }
        }
        // 没有图标的用名称的第一个字代替。
        let v = ui.visuals();
        let (fill, ink) = (v.widgets.inactive.bg_fill, v.weak_text_color());
        ui.painter().rect_filled(rect, 5.0, fill);
        let first = name.chars().find(|c| c.is_alphanumeric()).unwrap_or('?');
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            first.to_uppercase(),
            egui::FontId::proportional(12.0),
            ink,
        );
    }
}

/// 等用户确认的操作。
struct Ask {
    apps: Vec<Registered>,
    /// 不运行卸载程序，直接找残留。
    force: bool,
    quiet: bool,
}

enum Fate {
    Gone,
    /// 卸载程序结束了，但登记还在。
    Still,
    Failed(String),
    Skipped,
}

#[derive(Default)]
struct Steps {
    at: usize,
    scanning: bool,
    fates: Vec<Fate>,
    cases: Vec<Case>,
    done: bool,
}

/// 正在后台逐个卸载。
struct Job {
    apps: Vec<Registered>,
    force: bool,
    steps: Arc<Mutex<Steps>>,
    /// 用户说这个已经卸载完了。
    go_on: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
}

enum Flow {
    Working(Job),
    Review {
        apps: Vec<Registered>,
        fates: Vec<Fate>,
        cases: Vec<Case>,
        force: bool,
    },
    Cleaning(Option<Task<Outcome>>),
    Done(Outcome),
}

pub struct UninstallView {
    show: Show,
    sort: (Sort, bool),
    filter: String,
    checked: HashSet<String>,
    focus: Option<String>,
    ask: Option<Ask>,
    flow: Option<Flow>,
    /// 卸载程序已经丢失的软件，盘点后算一次。
    broken: HashSet<String>,
    known: Arc<Vec<Item>>,
    pub icons: Icons,
}

impl Default for UninstallView {
    fn default() -> Self {
        UninstallView {
            show: Show::All,
            sort: (Sort::Name, true),
            filter: String::new(),
            checked: HashSet::new(),
            focus: None,
            ask: None,
            flow: None,
            broken: HashSet::new(),
            known: Arc::default(),
            icons: Icons::default(),
        }
    }
}

fn id(it: &Item) -> String {
    let path = it.path.as_deref().unwrap_or("".as_ref()).display();
    format!("{}\n{}\n{path}", it.name, it.detail)
}

fn is_recent(d: NaiveDate) -> bool {
    let from = Local::now()
        .date_naive()
        .checked_sub_days(Days::new(RECENT));
    from.is_some_and(|f| d >= f)
}

fn backups() -> PathBuf {
    let dir = config::data_dir().unwrap_or_else(std::env::temp_dir);
    dir.join("卸载备份")
}

/// 要管理员权限才能清理。
fn needs_admin(l: &Leftover) -> bool {
    match &l.thing {
        Thing::Service(_) | Thing::Task(_) => true,
        Thing::Key(k) | Thing::Value(k, _) => k.hive == uninstall::Hive::Machine,
        Thing::Folder(p) | Thing::File(p) => {
            let shared = ["ProgramFiles", "ProgramFiles(x86)", "ProgramData", "PUBLIC"];
            let mut dirs = shared.iter().filter_map(std::env::var_os);
            dirs.any(|d| platform::is_within(p, d.as_ref()))
        }
    }
}

/// `earlier` 是之前已经找到、还没处理的残留，一起带到下一次的清单里。
fn start(ctx: &egui::Context, ask: Ask, earlier: Vec<Case>) -> Job {
    let job = Job {
        apps: ask.apps,
        force: ask.force,
        steps: Arc::default(),
        go_on: Arc::default(),
        stop: Arc::default(),
    };
    let (steps, go_on, stop) = (job.steps.clone(), job.go_on.clone(), job.stop.clone());
    let (apps, ctx, quiet, force) = (job.apps.clone(), ctx.clone(), ask.quiet, ask.force);
    steps.lock().cases = earlier;
    std::thread::spawn(move || {
        let work = std::panic::AssertUnwindSafe(|| {
            let mut gone = Vec::new();
            for (i, app) in apps.iter().enumerate() {
                steps.lock().at = i;
                go_on.store(false, Relaxed);
                ctx.request_repaint();
                let fate = if stop.load(Relaxed) {
                    Fate::Skipped
                } else if force {
                    Fate::Gone
                } else {
                    uninstall_one(app, quiet, &go_on, &stop)
                };
                if matches!(fate, Fate::Gone) {
                    gone.push(app.clone());
                }
                steps.lock().fates.push(fate);
            }
            // 商店应用由系统卸载，不会留下东西。
            gone.retain(|a| !matches!(a.origin, Origin::Store(_)));
            if !gone.is_empty() {
                steps.lock().scanning = true;
                ctx.request_repaint();
                let env = platform::environment();
                let sys = uninstall::system();
                let cases = uninstall::scan(gone, &env, &sys, &Progress::default());
                let mut s = steps.lock();
                // 重新查找过的，以新的结果为准。
                let same =
                    |a: &Registered, b: &Registered| a.origin == b.origin && a.name == b.name;
                s.cases
                    .retain(|old| !cases.iter().any(|c| same(&c.app, &old.app)));
                s.cases.extend(cases);
            }
        });
        // 即使内部出错也要结束，否则界面会一直停在“正在卸载”。
        let ok = std::panic::catch_unwind(work).is_ok();
        let mut s = steps.lock();
        while !ok && s.fates.len() < apps.len() {
            s.fates.push(Fate::Failed("内部出错".into()));
        }
        s.done = true;
        ctx.request_repaint();
    });
    job
}

fn uninstall_one(app: &Registered, quiet: bool, go_on: &AtomicBool, stop: &AtomicBool) -> Fate {
    let mut running = match run::start(app, quiet) {
        Ok(r) => r,
        Err(e) => return Fate::Failed(e),
    };
    while !running.finished() && !go_on.load(Relaxed) && !stop.load(Relaxed) {
        std::thread::sleep(Duration::from_millis(150));
    }
    let Some(key) = app.key() else {
        return Fate::Gone;
    };
    // 登记有时会稍晚一点才删掉。
    let sys = uninstall::system();
    for _ in 0..10 {
        if !uninstall::System::exists(&sys, key) {
            return Fate::Gone;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Fate::Still
}

impl UninstallView {
    pub fn dialog_open(&self) -> bool {
        self.ask.is_some()
    }

    /// 正在卸载或查看残留，占用整个页面。
    pub fn busy(&self) -> bool {
        self.flow.is_some()
    }

    pub fn finish(&self) {
        if let Some(Flow::Cleaning(Some(t))) = &self.flow {
            t.finish();
        }
    }

    fn ask(&mut self, apps: Vec<Registered>, force: bool) {
        if !apps.is_empty() {
            self.ask = Some(Ask {
                quiet: apps.len() > 1,
                apps,
                force,
            });
        }
    }

    /// 返回 true 表示软件有变化，需要重新盘点。
    pub fn show_flow(&mut self, ui: &mut Ui, env: &mut Env<'_>) -> bool {
        let ctx = ui.ctx().clone();
        let Some(flow) = self.flow.take() else {
            return false;
        };
        let mut changed = false;
        self.flow = match flow {
            Flow::Working(job) => {
                working(ui, &job);
                let mut s = job.steps.lock();
                if s.done {
                    let s = std::mem::take(&mut *s);
                    Some(Flow::Review {
                        fates: s.fates,
                        cases: s.cases,
                        force: job.force,
                        apps: job.apps.clone(),
                    })
                } else {
                    drop(s);
                    ctx.request_repaint_after(Duration::from_millis(300));
                    Some(Flow::Working(job))
                }
            }
            Flow::Review {
                apps,
                fates,
                mut cases,
                force,
            } => match review(ui, env, &apps, &fates, &mut cases, force) {
                Choice::Stay => Some(Flow::Review {
                    apps,
                    fates,
                    cases,
                    force,
                }),
                Choice::Leave => {
                    changed = true;
                    None
                }
                Choice::Again { app, force: skip } => {
                    self.ask(vec![apps[app].clone()], skip);
                    Some(Flow::Review {
                        apps,
                        fates,
                        cases,
                        force,
                    })
                }
                Choice::Clean => {
                    let on = cases.iter().flat_map(|c| &c.found).filter(|l| l.on);
                    let total = on.count();
                    let task = Task::spawn(&ctx, "正在清理残留", total, move |p| {
                        let env = platform::environment();
                        uninstall::remove(&cases, &env, &uninstall::system(), &backups(), p)
                    });
                    Some(Flow::Cleaning(Some(task)))
                }
            },
            Flow::Cleaning(mut task) => match Task::take(&mut task) {
                Some(out) => Some(Flow::Done(out.unwrap_or_else(|| Outcome {
                    failed: vec![("清理".into(), "内部出错，没有全部完成".into())],
                    ..Default::default()
                }))),
                None => {
                    if let Some(t) = &task {
                        t.show(ui);
                    }
                    Some(Flow::Cleaning(task))
                }
            },
            Flow::Done(out) => {
                if done(ui, env, &out) {
                    changed = true;
                    None
                } else {
                    Some(Flow::Done(out))
                }
            }
        };
        if changed {
            self.checked.clear();
            self.focus = None;
        }
        changed
    }

    fn sync(&mut self, items: &Arc<Vec<Item>>) {
        if Arc::ptr_eq(items, &self.known) {
            return;
        }
        self.known = items.clone();
        let broken = |i: &&Item| i.app.as_ref().is_some_and(run::is_broken);
        self.broken = items.iter().filter(broken).map(id).collect();
        let ids: HashSet<String> = items.iter().map(id).collect();
        self.checked.retain(|c| ids.contains(c));
        self.focus = self.focus.take().filter(|f| ids.contains(f));
    }

    pub fn filters(&mut self, ui: &mut Ui, env: &mut Env<'_>, items: &Arc<Vec<Item>>) {
        self.sync(items);
        ui.spacing_mut().item_spacing.x = 4.0;
        let listed: Vec<&Item> = items.iter().filter(|i| i.app.is_some()).collect();
        for (show, label) in [
            (Show::All, "全部"),
            (Show::Kind(Kind::Installed), "已安装"),
            (Show::Kind(Kind::Store), "商店应用"),
            (Show::Kind(Kind::Portable), "绿色软件"),
            (Show::Recent, "最近安装"),
            (Show::Broken, "卸载程序已丢失"),
        ] {
            let n = listed.iter().filter(|i| self.matches(i, show)).count();
            // 没有的类别不占地方。
            if n == 0 && show != Show::All && self.show != show {
                continue;
            }
            let on = self.show == show;
            if chip(ui, on, &format!("{label} {n}"), None).clicked() {
                self.show = if on { Show::All } else { show };
            }
        }
        ui.add_space(10.0);
        ui.add(
            TextEdit::singleline(&mut self.filter)
                .hint_text("筛选名称或发布者")
                .desired_width(150.0),
        );
        if cfg!(windows) && ui.button("导出清单…").clicked() {
            let list = self.listed(items);
            env.actions.push(save_list(&list));
        }
    }

    fn matches(&self, it: &Item, show: Show) -> bool {
        match show {
            Show::All => true,
            Show::Kind(k) => it.kind == k,
            Show::Recent => {
                let app = it.app.as_ref().filter(|_| it.kind != Kind::Portable);
                app.and_then(|a| a.installed).is_some_and(is_recent)
            }
            Show::Broken => self.broken.contains(&id(it)),
        }
    }

    /// 符合筛选条件的软件，已经排好顺序。
    fn listed<'a>(&self, items: &'a [Item]) -> Vec<&'a Item> {
        let text = self.filter.trim().to_lowercase();
        let publisher = |i: &Item| {
            let p = i.app.as_ref().map(|a| a.publisher.to_lowercase());
            p.unwrap_or_default()
        };
        let mut out: Vec<&Item> = items
            .iter()
            .filter(|i| i.app.is_some() && self.matches(i, self.show))
            .filter(|i| {
                text.is_empty()
                    || i.name.to_lowercase().contains(&text)
                    || publisher(i).contains(&text)
            })
            .collect();
        let (by, ascending) = self.sort;
        let date = |i: &Item| i.app.as_ref().and_then(|a| a.installed);
        out.sort_by_cached_key(|i| i.name.to_lowercase());
        match by {
            Sort::Name => {}
            // 空白的总是排在最后。
            Sort::Publisher => {
                out.sort_by_cached_key(|i| {
                    let p = publisher(i);
                    (p.is_empty(), p)
                });
            }
            Sort::Date => out.sort_by_key(|i| std::cmp::Reverse(date(i))),
            Sort::Size => out.sort_by_key(|i| std::cmp::Reverse(i.size)),
        }
        if !ascending {
            out.reverse();
        }
        out
    }

    pub fn show_list(&mut self, ui: &mut Ui, env: &mut Env<'_>, items: &Arc<Vec<Item>>) {
        self.sync(items);
        let items = items.clone();
        let list = self.listed(&items);
        egui::Panel::bottom("uninstall-actions")
            .frame(Frame::NONE.inner_margin(Margin::symmetric(0, 8)))
            .show(ui, |ui| {
                self.detail(ui, env, &list);
                self.action_bar(ui, &items);
            });
        if list.is_empty() {
            empty_state(ui, "没有符合条件的软件", "换一个筛选条件试试");
        } else {
            self.table(ui, env, &list);
        }
    }

    fn table(&mut self, ui: &mut Ui, env: &mut Env<'_>, list: &[&Item]) {
        let width = ui.available_width();
        TableBuilder::new(ui)
            .id_salt(theme::table_id("uninstall-table", width))
            .striped(true)
            .resizable(true)
            .sense(Sense::click())
            .cell_layout(Layout::left_to_right(Align::Center))
            .column(Column::exact(26.0))
            .column(Column::initial(width * 0.27).at_least(120.0).clip(true))
            .column(Column::initial(width * 0.17).at_least(80.0).clip(true))
            .column(Column::initial(100.0).at_least(60.0).clip(true))
            .column(Column::initial(100.0).at_least(90.0).clip(true))
            .column(Column::initial(84.0).at_least(70.0).clip(true))
            .column(Column::remainder().at_least(100.0).clip(true))
            .auto_shrink(false)
            .header(28.0, |mut h| {
                for (t, sort) in [
                    ("", None),
                    ("名称", Some(Sort::Name)),
                    ("发布者", Some(Sort::Publisher)),
                    ("版本", None),
                    ("安装日期", Some(Sort::Date)),
                    ("大小", Some(Sort::Size)),
                    ("位置", None),
                ] {
                    h.col(|ui| self.heading(ui, t, sort));
                }
            })
            .body(|body| {
                body.rows(26.0, list.len(), |mut row| {
                    let it = list[row.index()];
                    let key = id(it);
                    let Some(app) = &it.app else { return };
                    row.set_selected(self.focus.as_ref() == Some(&key));
                    row.col(|ui| {
                        let mut on = self.checked.contains(&key);
                        if ui.checkbox(&mut on, "").changed() {
                            if on {
                                self.checked.insert(key.clone());
                            } else {
                                self.checked.remove(&key);
                            }
                        }
                    });
                    let text = |ui: &mut Ui, t: RichText| {
                        ui.add(Label::new(t).truncate().selectable(false));
                    };
                    row.col(|ui| {
                        let tag = match it.kind {
                            _ if self.broken.contains(&key) => "卸载程序已丢失",
                            Kind::Store => "商店",
                            Kind::Portable => "绿色软件",
                            _ if app.installed.is_some_and(is_recent) => "新",
                            _ => "",
                        };
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if !tag.is_empty() {
                                ui.small(tag);
                            }
                            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                self.icons.show(ui, &it.name, app.icon.as_ref());
                                text(ui, RichText::new(&it.name));
                            });
                        });
                    });
                    row.col(|ui| text(ui, RichText::new(&app.publisher).weak()));
                    row.col(|ui| text(ui, RichText::new(&app.version).weak()));
                    row.col(|ui| {
                        if let Some(d) = app.installed {
                            ui.label(d.to_string());
                        }
                    });
                    row.col(|ui| {
                        if it.size > 0 {
                            ui.label(format::size(it.size));
                        }
                    });
                    row.col(|ui| {
                        if let Some(p) = &it.path {
                            text(ui, RichText::new(p.to_string_lossy()).weak());
                        }
                    });
                    let r = row.response();
                    if r.clicked() || r.secondary_clicked() {
                        self.focus = Some(key.clone());
                    }
                    if r.double_clicked() {
                        let force = self.broken.contains(&key) || it.kind == Kind::Portable;
                        self.ask(vec![app.clone()], force);
                    }
                    r.context_menu(|ui| self.menu(ui, env, it, app));
                });
            });
    }

    /// 点表头排序，再点一次反过来。
    fn heading(&mut self, ui: &mut Ui, text: &str, sort: Option<Sort>) {
        let Some(sort) = sort else {
            ui.label(theme::title(text, 13.0));
            return;
        };
        let on = self.sort.0 == sort;
        let label = Label::new(theme::title(text, 13.0)).sense(Sense::click());
        let r = ui.add(label).on_hover_text("点击排序");
        if on {
            // 尖朝上是从小到大。
            let up = self.sort.1 == matches!(sort, Sort::Name | Sort::Publisher);
            let (rect, _) = ui.allocate_exact_size(vec2(9.0, 9.0), Sense::hover());
            let (c, s) = (rect.center(), if up { 1.0 } else { -1.0 });
            let points = vec![
                c + vec2(0.0, -3.0 * s),
                c + vec2(4.0, 3.0 * s),
                c + vec2(-4.0, 3.0 * s),
            ];
            let color = ui.visuals().text_color();
            let arrow = egui::Shape::convex_polygon(points, color, egui::Stroke::NONE);
            ui.painter().add(arrow);
        }
        if r.clicked() {
            self.sort = (sort, !on || !self.sort.1);
        }
    }

    fn menu(&mut self, ui: &mut Ui, env: &mut Env<'_>, it: &Item, app: &Registered) {
        ui.set_min_width(190.0);
        let item = |ui: &mut Ui, on: bool, label: &str| {
            let clicked = ui.add_enabled(on, Button::new(label)).clicked();
            if clicked {
                ui.close();
            }
            clicked
        };
        if it.kind != Kind::Portable && item(ui, true, "卸载…") {
            self.ask(vec![app.clone()], false);
        }
        if it.kind == Kind::Portable && item(ui, true, "删除并清理残留…") {
            self.ask(vec![app.clone()], true);
        }
        if it.kind == Kind::Installed && item(ui, true, "强制删除…") {
            self.ask(vec![app.clone()], true);
        }
        ui.separator();
        let folder = it.path.as_ref().filter(|p| p.is_dir());
        if item(ui, folder.is_some(), "打开安装文件夹") {
            env.actions.push(Action::Open(folder.unwrap().clone()));
        }
        if item(ui, folder.is_some(), "查看空间占用") {
            env.actions.push(Action::ShowSpace(folder.unwrap().clone()));
        }
        if let Some(key) = app.key()
            && item(ui, true, "在注册表编辑器中打开")
        {
            env.actions.push(Action::Regedit(key.clone()));
        }
        ui.separator();
        if let Some(url) = &app.website
            && item(ui, true, "打开软件网站")
        {
            env.actions.push(Action::Web(url.clone()));
        }
        if item(ui, true, "上网搜索它是什么") {
            env.actions.push(Action::Web(search_url(&it.name)));
        }
        if item(ui, true, "复制名称") {
            ui.ctx().copy_text(it.name.clone());
        }
    }

    fn detail(&mut self, ui: &mut Ui, env: &mut Env<'_>, list: &[&Item]) {
        let found = list.iter().find(|i| Some(id(i)) == self.focus);
        let Some((it, app)) = found.and_then(|i| Some((*i, i.app.clone()?))) else {
            ui.weak(
                "点选一个软件查看详情，双击直接卸载；右键还有打开位置、软件网站、上网搜索等操作。",
            );
            return;
        };
        ui.horizontal_wrapped(|ui| {
            ui.strong(&it.name);
            let broken = self.broken.contains(&id(it));
            match it.kind {
                Kind::Portable => {
                    ui.weak("绿色软件，没有卸载程序。可以整个移到回收站，再清理它留下的设置。");
                    if ui.button("删除并清理残留…").clicked() {
                        self.ask(vec![app.clone()], true);
                    }
                }
                _ if broken => {
                    ui.weak("它的卸载程序已经不在了，只能强制删除。");
                }
                _ => {
                    if ui.button("卸载…").clicked() {
                        self.ask(vec![app.clone()], false);
                    }
                }
            }
            if it.kind == Kind::Installed
                && ui
                    .button("强制删除…")
                    .on_hover_text("不运行它的卸载程序，直接清理它的文件和登记信息")
                    .clicked()
            {
                self.ask(vec![app.clone()], true);
            }
            if let Some(url) = &app.website
                && ui.button("软件网站").on_hover_text(url).clicked()
            {
                env.actions.push(Action::Web(url.clone()));
            }
        });
    }

    fn action_bar(&mut self, ui: &mut Ui, items: &[Item]) {
        ui.horizontal(|ui| {
            ui.set_min_height(36.0);
            let chosen: Vec<&Item> = items
                .iter()
                .filter(|i| self.checked.contains(&id(i)))
                .collect();
            if chosen.is_empty() {
                ui.weak("勾选几个软件，可以一次卸载完。");
                return;
            }
            let bytes: u64 = chosen.iter().map(|i| i.size).sum();
            let label = format!("卸载选中的 {} 个", chosen.len());
            // 绿色软件和卸载程序丢失的不能和其他的一起处理，它们需要先看清单。
            let normal: Vec<Registered> = chosen
                .iter()
                .filter(|i| i.kind != Kind::Portable && !self.broken.contains(&id(i)))
                .filter_map(|i| i.app.clone())
                .collect();
            let all = normal.len() == chosen.len();
            let none = normal.is_empty();
            if theme::primary(ui, all || none, &label, 160.0).clicked() {
                let apps = chosen.iter().filter_map(|i| i.app.clone()).collect();
                self.ask(apps, none);
            }
            if ui.button("取消勾选").clicked() {
                self.checked.clear();
            }
            ui.label(format!("共 {}", format::size(bytes)));
            if !all && !none {
                ui.weak("绿色软件和卸载程序已丢失的，请和普通软件分开处理。");
            }
        });
    }

    pub fn dialog(&mut self, ctx: &egui::Context, elevated: bool, actions: &mut Vec<Action>) {
        let Some(ask) = &mut self.ask else { return };
        let (mut yes, mut close) = (false, false);
        let name = match ask.apps.as_slice() {
            [one] => format!("“{}”", one.name),
            many => format!("这 {} 个软件", many.len()),
        };
        let portable = ask.apps.iter().all(|a| a.origin == Origin::Folder);
        let response = theme::dialog(ctx, "uninstall").show(ctx, |ui| {
            ui.set_max_width(480.0);
            if ask.force {
                let verb = if portable { "删除" } else { "强制删除" };
                ui.label(theme::title(format!("{verb}{name}？"), 17.0));
                if !portable {
                    ui.label(
                        "不运行它的卸载程序，直接找出它的文件和登记信息。适合卸载程序损坏或丢失的\
                         软件；能正常卸载的，请先用“卸载”。",
                    );
                }
                ui.label("下一步会列出找到的全部内容，由你确认后才清理。");
            } else {
                ui.label(theme::title(format!("卸载{name}？"), 17.0));
                ui.label("会打开它自带的卸载程序，完成后自动查找残留的文件和登记信息。");
                let shared = ask
                    .apps
                    .iter()
                    .find(|a| uninstall::names::is_shared_component(&a.name));
                if let Some(a) = shared {
                    let color = ui.visuals().warn_fg_color;
                    let text = format!(
                        "“{}”是很多软件共用的组件，卸载后别的软件可能打不开。不确定的话请保留。",
                        a.name
                    );
                    ui.colored_label(color, text);
                }
                if ask.apps.iter().any(|a| a.quiet.is_some()) {
                    ui.checkbox(&mut ask.quiet, "支持自动卸载的，不再一步步询问");
                }
            }
            if ask.apps.len() > 1 {
                for a in ask.apps.iter().take(8) {
                    ui.add(Label::new(format!("· {}", a.name)).truncate());
                }
                if ask.apps.len() > 8 {
                    ui.weak(format!("……以及另外 {} 个", ask.apps.len() - 8));
                }
            }
            if !elevated && platform::can_elevate() {
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.weak("现在是普通权限，部分残留清理不掉。");
                    if ui.button("获取管理员权限").clicked() {
                        actions.push(Action::Elevate);
                        close = true;
                    }
                });
            }
            theme::buttons(ui, |ui| {
                let label = if ask.force {
                    "查找它的内容"
                } else {
                    "开始卸载"
                };
                yes = theme::primary(ui, true, label, 130.0).clicked();
                close |= ui.button("取消").clicked();
            });
        });
        if yes {
            let ask = self.ask.take().unwrap();
            let earlier = match self.flow.take() {
                Some(Flow::Review { cases, .. }) => cases,
                _ => Vec::new(),
            };
            self.flow = Some(Flow::Working(start(ctx, ask, earlier)));
        } else if close || response.should_close() {
            self.ask = None;
        }
    }
}

fn search_url(name: &str) -> String {
    let mut q = String::new();
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() {
            q.push(b as char);
        } else {
            q += &format!("%{b:02X}");
        }
    }
    format!("https://www.bing.com/search?q={q}")
}

fn save_list(list: &[&Item]) -> Action {
    let date = Local::now().date_naive().to_string();
    let Some(path) = platform::pick_save(&format!("软件清单 {date}")) else {
        return Action::Nothing;
    };
    let csv = path
        .extension()
        .is_some_and(|x| x.eq_ignore_ascii_case("csv"));
    let text = if csv {
        export::csv(list)
    } else {
        export::html(list, &date)
    };
    match std::fs::write(&path, text) {
        Ok(()) => Action::Reveal(path),
        Err(e) => Action::Error(format!("没有保存成功：{e}")),
    }
}

fn working(ui: &mut Ui, job: &Job) {
    let (at, scanning) = {
        let s = job.steps.lock();
        (s.at, s.scanning)
    };
    ui.vertical_centered(|ui| {
        ui.add_space(ui.available_height() * 0.28);
        ui.add(Spinner::new().size(26.0));
        ui.add_space(6.0);
        if scanning || job.force {
            ui.label(theme::title("正在查找残留的文件和登记信息", 17.0));
            return;
        }
        let app = &job.apps[at.min(job.apps.len() - 1)];
        ui.label(theme::title(format!("正在卸载“{}”", app.name), 17.0));
        if job.apps.len() > 1 {
            let n = job.apps.len();
            ui.label(format!("第 {} 个，共 {n} 个", at + 1));
            ui.add(ProgressBar::new(at as f32 / n as f32).desired_width(320.0));
        }
        ui.weak("请在它的卸载窗口里完成操作。窗口关闭后会自动继续。");
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            ui.add_space((ui.available_width() - 290.0).max(0.0) / 2.0);
            if ui
                .button("它已经卸载完了，继续")
                .on_hover_text("有的卸载程序会留在后台，等不到它结束时点这里")
                .clicked()
            {
                job.go_on.store(true, Relaxed);
            }
            let left = job.apps.len() - at - 1;
            if left > 0 && ui.button(format!("不卸载后面 {left} 个")).clicked() {
                job.stop.store(true, Relaxed);
            }
        });
    });
}

enum Choice {
    Stay,
    Leave,
    Clean,
    /// 对第几个软件再试一次，或者改用强制删除。
    Again {
        app: usize,
        force: bool,
    },
}

fn review(
    ui: &mut Ui,
    env: &mut Env<'_>,
    apps: &[Registered],
    fates: &[Fate],
    cases: &mut [Case],
    force: bool,
) -> Choice {
    let mut choice = Choice::Stay;
    let gone = fates.iter().filter(|f| matches!(f, Fate::Gone)).count();
    let total: usize = cases.iter().map(|c| c.found.len()).sum();
    egui::Panel::bottom("leftover-actions")
        .frame(Frame::NONE.inner_margin(Margin::symmetric(0, 8)))
        .show(ui, |ui| {
            let on = || cases.iter().flat_map(|c| &c.found).filter(|l| l.on);
            let (n, bytes) = (on().count(), on().map(|l| l.size).sum::<u64>());
            if !env.elevated && on().any(needs_admin) {
                ui.label("选中的有一部分要管理员权限才能清理，现在会跳过它们。");
            }
            ui.horizontal(|ui| {
                ui.set_min_height(36.0);
                if total == 0 {
                    if theme::primary(ui, true, "返回列表", 110.0).clicked() {
                        choice = Choice::Leave;
                    }
                    return;
                }
                let label = format!("清理选中的 {n} 项");
                if theme::primary(ui, n > 0, &label, 160.0).clicked() {
                    choice = Choice::Clean;
                }
                if ui.button("不清理，返回列表").clicked() {
                    choice = Choice::Leave;
                }
                if bytes > 0 {
                    ui.label(format!("共 {}", format::size(bytes)));
                }
                ui.weak("文件移到回收站，注册表会先备份，都可以恢复。");
            });
        });
    ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
        ui.add_space(4.0);
        let title = match (force, gone, total) {
            (true, _, 0) => "没有找到它的内容".to_owned(),
            (true, ..) => format!("找到 {total} 项属于它或可能属于它的内容"),
            (_, 0, _) => "没有卸载成功".to_owned(),
            (_, _, 0) => format!("已卸载 {gone} 个软件，没有发现残留"),
            _ => format!("已卸载 {gone} 个软件，还留下 {total} 项"),
        };
        ui.label(theme::title(title, 18.0));
        for (i, (app, fate)) in apps.iter().zip(fates).enumerate() {
            let why = match fate {
                Fate::Gone => continue,
                Fate::Still => "还在已安装的列表里，可能取消了卸载，或者要重启后才完成。",
                Fate::Failed(e) => e,
                Fate::Skipped => "没有卸载。",
            };
            ui.horizontal_wrapped(|ui| {
                ui.strong(&app.name);
                ui.label(why);
                if matches!(fate, Fate::Still | Fate::Failed(_)) {
                    if ui.button("再试一次").clicked() {
                        choice = Choice::Again {
                            app: i,
                            force: false,
                        };
                    }
                    if app.key().is_some() && ui.button("强制删除…").clicked() {
                        choice = Choice::Again {
                            app: i,
                            force: true,
                        };
                    }
                }
            });
        }
        let many = cases.len() > 1;
        for case in cases.iter_mut().filter(|c| !c.found.is_empty()) {
            ui.add_space(10.0);
            if many {
                ui.label(theme::title(&case.app.name, 15.0));
            }
            for (sure, title, hint) in [
                (true, "确定属于它", "已经勾选，可以放心清理"),
                (
                    false,
                    "可能属于它",
                    "只是名字相同，也可能是你想留下的设置、存档，看过再勾选",
                ),
            ] {
                let mut part: Vec<&mut Leftover> =
                    case.found.iter_mut().filter(|l| l.sure == sure).collect();
                if part.is_empty() {
                    continue;
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let mut all = part.iter().all(|l| l.on);
                    let label = theme::title(format!("{title}（{}）", part.len()), 14.0);
                    if ui.checkbox(&mut all, label).changed() {
                        part.iter_mut().for_each(|l| l.on = all);
                    }
                    ui.weak(hint);
                });
                for l in part {
                    leftover_row(ui, env, l);
                }
            }
        }
    });
    choice
}

fn leftover_row(ui: &mut Ui, env: &mut Env<'_>, l: &mut Leftover) {
    let r = ui.horizontal(|ui| {
        ui.add_space(20.0);
        ui.checkbox(&mut l.on, "");
        ui.add_sized(
            vec2(60.0, 20.0),
            Label::new(RichText::new(l.thing.kind()).weak()).selectable(false),
        );
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 1.0;
            let mut size = String::new();
            if let Thing::Folder(_) = l.thing {
                size = format!("　{}，{} 个文件", format::size(l.size), l.files);
            }
            ui.add(Label::new(l.thing.to_string()).truncate());
            ui.add(Label::new(RichText::new(format!("{}{size}", l.why)).small().weak()).truncate());
        });
    });
    r.response.interact(Sense::click()).context_menu(|ui| {
        let (label, action) = match &l.thing {
            Thing::Folder(p) => ("打开这个文件夹", Action::Open(p.clone())),
            Thing::File(p) => ("在资源管理器中显示", Action::Reveal(p.clone())),
            Thing::Key(k) | Thing::Value(k, _) => {
                ("在注册表编辑器中打开", Action::Regedit(k.clone()))
            }
            Thing::Service(_) | Thing::Task(_) => {
                ui.weak("没有可以打开的位置");
                return;
            }
        };
        if ui.button(label).clicked() {
            env.actions.push(action);
            ui.close();
        }
    });
}

/// 返回 true 表示回到列表。
fn done(ui: &mut Ui, env: &mut Env<'_>, out: &Outcome) -> bool {
    let mut back = false;
    ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
        ui.add_space(24.0);
        let title = match (out.cancelled, out.failed.is_empty()) {
            (true, _) => "清理已取消，做了一部分",
            (_, true) => "残留已经清理干净",
            _ => "清理完成，有几项没有成功",
        };
        ui.label(theme::title(title, 18.0));
        if out.trashed > 0 {
            ui.label(format!(
                "{} 个文件夹和快捷方式移到了回收站，共 {}。清空回收站后才会真正腾出空间。",
                out.trashed,
                format::size(out.bytes)
            ));
        }
        if out.entries > 0 {
            ui.label(format!(
                "删除了 {} 条登记信息，删除前已经备份。想恢复时双击备份文件即可。",
                out.entries
            ));
        }
        for (what, why) in &out.failed {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(ui.visuals().error_fg_color, what);
                ui.label(why);
            });
        }
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            back = theme::primary(ui, true, "返回列表", 110.0).clicked();
            if let Some(dir) = &out.backup
                && ui.button("打开备份文件夹").clicked()
            {
                env.actions.push(Action::Open(dir.clone()));
            }
        });
    });
    back
}
