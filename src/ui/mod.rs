//! 图形界面。

mod auto_view;
mod clean_view;
mod format;
mod home_view;
mod locks_view;
mod organize_view;
mod rename_view;
mod search_view;
mod settings;
mod software_view;
mod space_view;
mod startup_view;
mod task;
mod theme;
mod uninstall_view;

use crate::config::{self, Config};
use crate::engine::{Engine, Phase, Shared};
use crate::index::{Id, Index};
use crate::launch::{self, Launch};
use crate::locks;
use crate::platform::{self, Drive};
use crate::scan::Progress;
use crate::search::Searcher;
use clean_view::CleanView;
use eframe::egui::{
    self, Align, Align2, Button, CentralPanel, Color32, FontId, Frame, Key, Layout, Margin, Panel,
    RichText, Sense, Spinner, Ui, vec2,
};
use home_view::HomeView;
use locks_view::LocksView;
use organize_view::OrganizeView;
use parking_lot::Mutex;
use search_view::SearchView;
use settings::SettingsView;
use software_view::SoftwareView;
use space_view::SpaceView;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Home,
    Search,
    Space,
    Organize,
    Clean,
    Software,
}

const TABS: [(Tab, &str, Key); 6] = [
    (Tab::Home, "首页", Key::Num1),
    (Tab::Search, "搜索", Key::Num2),
    (Tab::Space, "空间", Key::Num3),
    (Tab::Organize, "整理", Key::Num4),
    (Tab::Clean, "清理", Key::Num5),
    (Tab::Software, "软件", Key::Num6),
];

/// 各页面产生的操作，统一在一帧结束后执行，避免在持有索引读锁时动文件。
enum Action {
    Open(PathBuf),
    Reveal(PathBuf),
    CopyPaths(Vec<PathBuf>),
    Trash(Vec<PathBuf>),
    /// 在空间图中定位到这个文件夹。
    ShowSpace(PathBuf),
    /// 切到整理页并选中这个文件夹。
    Organize(PathBuf),
    /// 切到整理页，批量改这几项的名字。
    Rename(Vec<PathBuf>),
    /// 切到整理页并选中聊天账号。
    OrganizeChat,
    Go(Tab),
    Search(String),
    /// 查看重复文件，还没有查找过就开始查找。
    Twins,
    /// 切到清理页并展开这些项目。
    Review(&'static [&'static str]),
    /// 切到软件页的“开机启动”。
    Startup,
    /// 查看被谁占用。没有指定时让用户选择。
    Who(Vec<PathBuf>),
    /// 用浏览器打开网页。
    Web(String),
    /// 在注册表编辑器里查看。
    Regedit(crate::uninstall::Key),
    /// 以管理员身份重新启动。
    Elevate,
    Rescan,
    SaveConfig,
    Toast(String),
    Error(String),
    Nothing,
}

struct Toast {
    text: String,
    error: bool,
    since: Instant,
}

/// 后台线程可以往这里投递提示。
#[derive(Clone)]
struct Toaster {
    ctx: egui::Context,
    slot: Arc<Mutex<Option<Toast>>>,
}

impl Toaster {
    fn show(&self, text: impl Into<String>, error: bool) {
        *self.slot.lock() = Some(Toast {
            text: text.into(),
            error,
            since: Instant::now(),
        });
        self.ctx.request_repaint();
    }

    /// 在后台执行可能较慢的系统调用，失败时提示。
    fn run(&self, f: impl FnOnce() -> Result<Option<String>, String> + Send + 'static) {
        let me = self.clone();
        std::thread::spawn(move || match f() {
            Ok(Some(msg)) => me.show(msg, false),
            Ok(None) => {}
            Err(e) => me.show(e, true),
        });
    }
}

/// 传给各页面的共享状态。
struct Env<'a> {
    shared: &'a Arc<Shared>,
    config: &'a mut Config,
    drives: &'a [Drive],
    elevated: bool,
    actions: &'a mut Vec<Action>,
}

pub struct App {
    shared: Arc<Shared>,
    engine: Engine,
    config: Config,
    roots: Vec<String>,
    tab: Tab,
    search: SearchView,
    space: SpaceView,
    organize: OrganizeView,
    clean: CleanView,
    home: HomeView,
    software: SoftwareView,
    settings: SettingsView,
    toaster: Toaster,
    confirm_trash: Option<Vec<PathBuf>>,
    locks: LocksView,
    /// 删除失败，因为有程序正在使用。由后台线程写入。
    in_use: Arc<Mutex<Option<Vec<PathBuf>>>>,
    launch: Launch,
    drives: Vec<Drive>,
    drives_checked: Instant,
    elevated: bool,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, launch: Launch) -> App {
        let ctx = cc.egui_ctx.clone();
        theme::install(&ctx);
        let config = Config::load();
        theme::apply(&ctx, config.theme);
        let waker = ctx.clone();
        let shared = Shared::new(Box::new(move || waker.request_repaint()));
        let roots = config.effective_roots();
        let engine = Engine::start(shared.clone(), roots.clone(), config::cache_file());
        let searcher = Searcher::new(shared.clone());
        if config.context_menu {
            // 程序可能被移动过，更新菜单里记录的位置。
            std::thread::spawn(|| platform::set_context_menu(true));
        }
        if config.auto.on {
            std::thread::spawn(crate::autosort::refresh_schedule);
        }
        let mut app = App {
            engine,
            search: SearchView::new(searcher),
            space: SpaceView::default(),
            organize: OrganizeView::new(ctx.clone()),
            clean: CleanView::new(ctx.clone()),
            home: HomeView::default(),
            software: SoftwareView::default(),
            settings: SettingsView::default(),
            toaster: Toaster {
                ctx,
                slot: Arc::default(),
            },
            shared,
            roots,
            config,
            tab: Tab::Home,
            confirm_trash: None,
            locks: LocksView::default(),
            in_use: Arc::default(),
            launch: launch.clone(),
            drives: platform::drives(),
            drives_checked: Instant::now(),
            elevated: platform::is_elevated(),
        };
        match launch.task {
            Some(launch::Task::Organize(p)) => {
                app.organize.set_source(p);
                app.tab = Tab::Organize;
            }
            Some(launch::Task::Space(p)) => {
                app.space.go_to(Some(p));
                app.tab = Tab::Space;
            }
            Some(launch::Task::Software) => app.tab = Tab::Software,
            Some(launch::Task::Startup) => {
                app.software.show_startup();
                app.tab = Tab::Software;
            }
            Some(launch::Task::Who(p)) => {
                let ctx = app.toaster.ctx.clone();
                app.locks.show_for(&ctx, vec![p], None);
            }
            None => {}
        }
        app
    }

    fn top_bar(&mut self, ui: &mut Ui, actions: &mut Vec<Action>) {
        let dark = ui.visuals().dark_mode;
        ui.horizontal(|ui| {
            for (tab, label, _) in TABS {
                let active = self.tab == tab;
                let text = RichText::new(label).size(15.0);
                let button = if active {
                    let fill = theme::accent(dark);
                    Button::new(text.color(theme::ink_on(fill))).fill(fill)
                } else {
                    Button::new(text).frame(false)
                };
                if ui.add_sized(vec2(66.0, 32.0), button).clicked() {
                    self.tab = tab;
                    if tab == Tab::Search {
                        self.search.focus();
                    }
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button("设置").clicked() {
                    self.settings.open = true;
                }
                if ui.button("重新扫描").on_hover_text("F5").clicked() {
                    actions.push(Action::Rescan);
                }
                if platform::can_elevate()
                    && ui
                        .button("获取管理员权限")
                        .on_hover_text(
                            "以管理员身份重新启动：整盘扫描通常只要几秒，也能清理系统目录里的垃圾。",
                        )
                        .clicked()
                {
                    actions.push(Action::Elevate);
                }
            });
        });
    }

    fn status_bar(&self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            let status = self.shared.status.lock().clone();
            match &status.phase {
                Phase::Loading => {
                    ui.add(Spinner::new().size(14.0));
                    ui.weak("正在载入…");
                }
                Phase::Scanning(root) => {
                    ui.add(Spinner::new().size(14.0));
                    let n = self.shared.progress.items.load(Relaxed) as usize;
                    ui.weak(format!("正在扫描 {root}　已找到 {} 项", format::count(n)));
                    ui.request_repaint_after(Duration::from_millis(150));
                }
                Phase::Ready => {
                    let ix = self.shared.index.read();
                    ui.weak(format!(
                        "已索引 {} 个文件、{} 个文件夹",
                        format::count(ix.file_count()),
                        format::count(ix.dir_count())
                    ));
                }
            }
            let problems = status.roots.iter().filter(|r| r.error.is_some()).count();
            if problems > 0 || status.watch_error.is_some() {
                let warn = ui.visuals().warn_fg_color;
                ui.colored_label(warn, "部分位置有问题").on_hover_ui(|ui| {
                    for r in &status.roots {
                        if let Some(e) = &r.error {
                            ui.label(format!("{}：{e}", r.path));
                        }
                    }
                    if let Some(e) = &status.watch_error {
                        ui.label(format!("无法实时跟踪变化，请手动重新扫描。{e}"));
                    }
                });
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| match self.tab {
                Tab::Search => self.search.status(ui),
                Tab::Space => self.space.status(ui),
                _ => {}
            });
        });
    }

    fn perform(&mut self, ctx: &egui::Context, action: Action) {
        match action {
            Action::Open(p) => self.toaster.run(move || platform::open(&p).map(|_| None)),
            Action::Reveal(p) => self.toaster.run(move || platform::reveal(&p).map(|_| None)),
            Action::CopyPaths(list) => {
                let text: Vec<_> = list.iter().map(|p| p.to_string_lossy()).collect();
                ctx.copy_text(text.join("\r\n"));
                self.toaster
                    .show(format!("已复制 {} 个路径", list.len()), false);
            }
            Action::Trash(list) => {
                if !list.is_empty() {
                    self.confirm_trash = Some(list);
                }
            }
            Action::ShowSpace(p) => {
                self.space.go_to(Some(p));
                self.tab = Tab::Space;
            }
            Action::Organize(p) => {
                self.organize.set_source(p);
                self.tab = Tab::Organize;
            }
            Action::Rename(list) => {
                self.organize.rename(list);
                self.tab = Tab::Organize;
            }
            Action::OrganizeChat => {
                self.organize.select_chat();
                self.tab = Tab::Organize;
            }
            Action::Go(tab) => self.tab = tab,
            Action::Search(text) => {
                self.search.search_for(text);
                self.tab = Tab::Search;
            }
            Action::Twins => {
                self.clean.show_items(&[crate::clean::DUPLICATES]);
                if self.clean.twins().is_none_or(|t| t.0 == 0) {
                    let mut actions = Vec::new();
                    self.clean.find_twins(&Env {
                        shared: &self.shared,
                        config: &mut self.config,
                        drives: &self.drives,
                        elevated: self.elevated,
                        actions: &mut actions,
                    });
                }
                self.tab = Tab::Clean;
            }
            Action::Review(ids) => {
                self.clean.show_items(ids);
                self.tab = Tab::Clean;
            }
            Action::Startup => {
                self.software.show_startup();
                self.tab = Tab::Software;
            }
            Action::Who(list) => self.locks.show_for(ctx, list, None),
            Action::Web(url) => self
                .toaster
                .run(move || platform::open_url(&url).map(|_| None)),
            Action::Regedit(key) => self
                .toaster
                .run(move || crate::uninstall::open_regedit(&key).map(|_| None)),
            Action::Elevate => {
                // 新实例会读写同一份缓存，先把旧的收尾再启动。
                let next = Launch {
                    elevated: true,
                    directx: false,
                    // 从软件页提升权限时，打开后还回到这里。
                    task: match self.tab {
                        Tab::Software if self.software.on_startup() => Some(launch::Task::Startup),
                        Tab::Software => Some(launch::Task::Software),
                        _ => self.launch.task.clone(),
                    },
                };
                if platform::restart_elevated(&next.command_line()) {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                } else {
                    self.toaster
                        .show("没有获得管理员权限，继续使用普通权限", true);
                }
            }
            Action::Rescan => {
                self.drives = platform::drives();
                self.roots = self.config.effective_roots();
                self.engine.rescan(self.roots.clone());
            }
            Action::SaveConfig => {
                theme::apply(ctx, self.config.theme);
                if let Err(e) = self.config.save() {
                    self.toaster.show(format!("设置没有保存成功：{e}"), true);
                }
                if self.config.effective_roots() != self.roots {
                    self.perform(ctx, Action::Rescan);
                }
            }
            Action::Toast(t) => self.toaster.show(t, false),
            Action::Error(t) => self.toaster.show(t, true),
            Action::Nothing => {}
        }
    }

    fn confirm_dialog(&mut self, ctx: &egui::Context) {
        let Some(list) = &self.confirm_trash else {
            return;
        };
        let (mut yes, mut close) = (false, false);
        let response = theme::dialog(ctx, "trash").show(ctx, |ui| {
            ui.set_max_width(460.0);
            ui.label(theme::title(
                format!("把 {} 项移到回收站？", list.len()),
                17.0,
            ));
            for p in list.iter().take(6) {
                ui.add(egui::Label::new(p.to_string_lossy()).truncate());
            }
            if list.len() > 6 {
                ui.weak(format!("……以及另外 {} 项", list.len() - 6));
            }
            theme::buttons(ui, |ui| {
                let fill = ui.visuals().error_fg_color;
                let text = RichText::new("移到回收站").color(theme::ink_on(fill));
                yes = ui.add(Button::new(text).fill(fill)).clicked();
                close = ui.button("取消").clicked();
            });
        });
        if yes {
            let list = self.confirm_trash.take().unwrap();
            let slot = self.in_use.clone();
            self.toaster.run(move || {
                let n = list.len();
                let Err(e) = platform::move_to_trash(&list) else {
                    return Ok(Some(format!("已把 {n} 项移到回收站")));
                };
                // 已经移走的不用再查。
                let left: Vec<_> = list.into_iter().filter(|p| p.exists()).collect();
                if locks::find(&left, &Progress::default()).holders.is_empty() {
                    return Err(e);
                }
                *slot.lock() = Some(left);
                Ok(None)
            });
        } else if close || response.should_close() {
            self.confirm_trash = None;
        }
    }

    fn toast(&self, ctx: &egui::Context) {
        let mut slot = self.toaster.slot.lock();
        let Some(t) = &*slot else { return };
        let life = Duration::from_secs(if t.error { 8 } else { 3 });
        let Some(left) = life.checked_sub(t.since.elapsed()) else {
            *slot = None;
            return;
        };
        ctx.request_repaint_after(left);
        let clicked = egui::Area::new(egui::Id::unique("toast"))
            .anchor(Align2::CENTER_BOTTOM, vec2(0.0, -48.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                Frame::popup(ui.style())
                    .inner_margin(Margin::symmetric(16, 10))
                    .show(ui, |ui| {
                        ui.set_max_width(560.0);
                        if t.error {
                            ui.colored_label(ui.visuals().error_fg_color, &t.text);
                        } else {
                            ui.label(&t.text);
                        }
                    });
            })
            .response
            .interact(Sense::click())
            .clicked();
        if clicked {
            *slot = None;
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        // 剩余空间会变，偶尔刷新一下即可。
        if matches!(self.tab, Tab::Home | Tab::Space)
            && self.drives_checked.elapsed() > Duration::from_secs(10)
        {
            self.drives = platform::drives();
            self.drives_checked = Instant::now();
        }
        let mut actions = Vec::new();
        ui.input_mut(|i| {
            if i.key_pressed(Key::F5) {
                actions.push(Action::Rescan);
            }
            for (tab, _, key) in TABS {
                if i.consume_key(egui::Modifiers::COMMAND, key) {
                    self.tab = tab;
                }
            }
            if i.consume_key(egui::Modifiers::COMMAND, Key::F) {
                self.tab = Tab::Search;
                self.search.focus();
            }
        });

        let side = Frame::NONE.fill(ui.visuals().panel_fill);
        Panel::top("top")
            .frame(side.inner_margin(Margin::symmetric(12, 8)))
            .show(ui, |ui| self.top_bar(ui, &mut actions));
        Panel::bottom("status")
            .frame(side.inner_margin(Margin::symmetric(12, 4)))
            .show(ui, |ui| self.status_bar(ui));
        // 弹窗打开时，快捷键不应作用到后面的列表。
        let modal = self.confirm_trash.is_some()
            || self.software.dialog_open()
            || self.clean.dialog_open()
            || self.locks.is_open()
            || self.settings.open;
        CentralPanel::default()
            .frame(side.inner_margin(Margin::symmetric(12, 8)))
            .show(ui, |ui| {
                let mut env = Env {
                    shared: &self.shared,
                    config: &mut self.config,
                    drives: &self.drives,
                    elevated: self.elevated,
                    actions: &mut actions,
                };
                if self.clean.poll(&mut env) {
                    self.home.invalidate();
                }
                match self.tab {
                    Tab::Home => {
                        self.software.startup.ensure(ui.ctx());
                        let startup = self.software.startup.count();
                        self.home.show(ui, &mut env, &mut self.clean, startup);
                    }
                    Tab::Clean => self.clean.show(ui, &mut env),
                    Tab::Search => self.search.show(ui, &mut env, !modal),
                    Tab::Space => self.space.show(ui, &mut env, !modal),
                    Tab::Organize => {
                        if self.organize.show(ui, &mut env) {
                            self.software.invalidate();
                        }
                    }
                    Tab::Software => {
                        if let Some(plan) = self.software.show(ui, &mut env) {
                            self.organize.show_plan(plan);
                            self.tab = Tab::Organize;
                        }
                    }
                }
            });
        self.settings.show(
            &ctx,
            &mut Env {
                shared: &self.shared,
                config: &mut self.config,
                drives: &self.drives,
                elevated: self.elevated,
                actions: &mut actions,
            },
        );
        self.confirm_dialog(&ctx);
        let in_use = self.in_use.lock().take();
        if let Some(list) = in_use {
            let note = "没能移到回收站，因为有程序正在使用".into();
            self.locks.show_for(&ctx, list, Some(note));
        }
        self.locks.show(&ctx, self.elevated, &mut actions);
        self.software.dialog(&ctx, self.elevated, &mut actions);
        self.clean.confirm_dialog(&ctx);
        for a in actions {
            self.perform(&ctx, a);
        }
        self.toast(&ctx);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.organize.finish();
        self.clean.finish();
        self.software.finish();
        self.engine.shutdown();
    }
}

// ---- 几个页面共用的小部件 ----

/// 右键菜单。`ids` 为空时不显示任何内容。
fn file_menu(ui: &mut Ui, ix: &Index, ids: &[Id], actions: &mut Vec<Action>) {
    ui.set_min_width(180.0);
    let ids: Vec<Id> = ids
        .iter()
        .copied()
        .filter(|&i| ix.alive(i).is_some())
        .collect();
    let paths = || ids.iter().map(|&i| ix.path(i)).collect::<Vec<_>>();
    if let [id] = ids[..] {
        let is_dir = ix.get(id).is_dir();
        if ui.button("打开").clicked() {
            actions.push(Action::Open(ix.path(id)));
            ui.close();
        }
        if ui.button("在资源管理器中显示").clicked() {
            actions.push(Action::Reveal(ix.path(id)));
            ui.close();
        }
        if is_dir {
            if ui.button("查看空间占用").clicked() {
                actions.push(Action::ShowSpace(ix.path(id)));
                ui.close();
            }
            if ui.button("整理这个文件夹").clicked() {
                actions.push(Action::Organize(ix.path(id)));
                ui.close();
            }
        }
        ui.separator();
    }
    if ids.is_empty() {
        ui.weak("文件已不存在");
        return;
    }
    if ui.button("复制路径").clicked() {
        actions.push(Action::CopyPaths(paths()));
        ui.close();
    }
    if cfg!(windows) && ui.button("查看被谁占用").clicked() {
        actions.push(Action::Who(paths()));
        ui.close();
    }
    let has_root = ids
        .iter()
        .any(|&i| ix.get(i).flags & crate::index::flag::ROOT != 0);
    if !has_root && ui.button("批量改名…").clicked() {
        actions.push(Action::Rename(paths()));
        ui.close();
    }
    if !has_root && ui.button("移到回收站…").clicked() {
        actions.push(Action::Trash(paths()));
        ui.close();
    }
}

/// 居中的空白提示。
fn empty_state(ui: &mut Ui, title: &str, hint: &str) {
    ui.vertical_centered(|ui| {
        ui.add_space(ui.available_height() * 0.35);
        ui.label(RichText::new(title).size(17.0));
        ui.weak(hint);
    });
}

/// 单行文字，放不下时末尾用省略号。
fn elided(ui: &Ui, text: &str, size: f32, color: Color32, width: f32) -> Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::simple_singleline(
        text.to_owned(),
        FontId::proportional(size),
        color,
    );
    job.wrap = egui::text::TextWrapping::truncate_at_width(width);
    ui.painter().layout_job(job)
}

/// 可展开的列表行前面的三角。
fn disclosure(ui: &mut Ui, open: bool) {
    let (rect, _) = ui.allocate_exact_size(vec2(14.0, 14.0), Sense::hover());
    let c = rect.center();
    let points = if open {
        vec![
            c + vec2(-4.0, -2.0),
            c + vec2(4.0, -2.0),
            c + vec2(0.0, 3.0),
        ]
    } else {
        vec![
            c + vec2(-2.0, -4.0),
            c + vec2(3.0, 0.0),
            c + vec2(-2.0, 4.0),
        ]
    };
    let color = ui.visuals().weak_text_color();
    ui.painter().add(egui::Shape::convex_polygon(
        points,
        color,
        egui::Stroke::NONE,
    ));
}
