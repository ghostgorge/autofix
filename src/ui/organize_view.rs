use super::search_view::chip;
use super::software_view::verdict_icon;
use super::{Action, Env, elided, empty_state, format, theme};
use crate::chat::{self, Account};
use crate::config;
use crate::engine::Phase;
use crate::organize::{
    self, Job, Naming, Outcome, PRESETS, Plan, Rule, Session, Undone, VARIABLES,
};
use crate::platform;
use crate::scan::Progress;
use eframe::egui::{
    self, Align, Button, CollapsingHeader, Color32, ComboBox, Grid, Label, Layout, ProgressBar,
    RichText, ScrollArea, Sense, Spinner, TextEdit, Ui, pos2, vec2,
};
use parking_lot::Mutex;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

enum Done {
    Planned(Result<Plan, String>),
    Executed(Result<Outcome, String>, bool),
    Undone(Result<Undone, String>),
}

/// 正在后台运行的任务。
struct Task {
    label: &'static str,
    progress: Arc<Progress>,
    /// 总数已知时显示进度条。
    total: usize,
    result: Arc<Mutex<Option<Done>>>,
}

#[derive(Clone, PartialEq)]
enum Source {
    Folder,
    Chat(usize),
}

#[derive(Clone, Copy)]
enum Row {
    Group(usize),
    File(usize),
    KeptHeader,
    Kept(usize),
}

struct Group {
    folder: String,
    range: std::ops::Range<usize>,
    size: u64,
}

struct Preview {
    plan: Plan,
    groups: Vec<Group>,
    open: HashSet<usize>,
    kept_open: bool,
}

pub struct OrganizeView {
    ctx: egui::Context,
    source: Source,
    folder: String,
    dest: String,
    /// 用户自己改过目标，之后切换来源不再自动填写。
    dest_edited: bool,
    recurse: bool,
    copy_chat: bool,
    accounts: Arc<Mutex<Option<Vec<Account>>>>,
    accounts_for: u64,
    preview: Option<Preview>,
    result: Option<(String, Vec<(PathBuf, String)>)>,
    task: Option<Task>,
    sessions: Option<Vec<Session>>,
}

fn history_dir() -> PathBuf {
    config::data_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("history")
}

fn documents() -> PathBuf {
    dirs::document_dir()
        .or_else(dirs::home_dir)
        .unwrap_or_default()
}

impl OrganizeView {
    pub fn new(ctx: egui::Context) -> Self {
        let folder = platform::common_folders()
            .into_iter()
            .next()
            .map_or_else(String::new, |(_, p)| p.to_string_lossy().into_owned());
        OrganizeView {
            ctx,
            source: Source::Folder,
            dest: folder.clone(),
            folder,
            dest_edited: false,
            recurse: false,
            copy_chat: true,
            accounts: Arc::default(),
            accounts_for: 0,
            preview: None,
            result: None,
            task: None,
            sessions: None,
        }
    }

    pub fn set_source(&mut self, path: PathBuf) {
        self.source = Source::Folder;
        self.folder = path.to_string_lossy().into_owned();
        self.dest_edited = false;
        self.sync_dest();
    }

    pub fn show_plan(&mut self, plan: Plan) {
        self.result = None;
        self.preview = Some(Preview::new(plan));
    }

    pub fn cancel(&self) {
        if let Some(t) = &self.task {
            t.progress.cancel.store(true, Relaxed);
            // 正在移动的那个文件必须做完，否则可能留下半个复制件。
            for _ in 0..500 {
                if t.result.lock().is_some() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }

    fn sync_dest(&mut self) {
        self.preview = None;
        if !self.dest_edited {
            self.dest = match self.source {
                Source::Folder => self.folder.clone(),
                Source::Chat(_) => documents()
                    .join("聊天文件整理")
                    .to_string_lossy()
                    .into_owned(),
            };
        }
    }

    fn spawn(
        &mut self,
        label: &'static str,
        total: usize,
        work: impl FnOnce(&Progress) -> Done + Send + 'static,
    ) {
        let progress = Arc::new(Progress::default());
        let result = Arc::new(Mutex::new(None));
        self.task = Some(Task {
            label,
            progress: progress.clone(),
            total,
            result: result.clone(),
        });
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            // 即使内部出错也要给出结果，否则界面会一直显示“进行中”。
            let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(&progress)))
                .unwrap_or_else(|_| Done::Planned(Err("内部错误，操作没有完成".into())));
            *result.lock() = Some(done);
            ctx.request_repaint();
        });
    }

    /// 返回 true 表示磁盘上的文件有变动。
    fn collect(&mut self, env: &mut Env<'_>) -> bool {
        let Some(done) = self.task.as_ref().and_then(|t| t.result.lock().take()) else {
            return false;
        };
        self.task = None;
        match done {
            Done::Planned(Ok(plan)) => {
                self.preview = Some(Preview::new(plan));
                false
            }
            Done::Planned(Err(e)) => {
                env.actions.push(Action::Error(e));
                false
            }
            Done::Executed(Ok(o), copy) => {
                let verb = if copy { "复制" } else { "移动" };
                let mut text = format!(
                    "已{verb} {} 项，共 {}",
                    format::count(o.moved),
                    format::size(o.bytes)
                );
                if o.cancelled {
                    text.push_str("。你中途取消了，其余保持原样");
                }
                if !o.failed.is_empty() {
                    text.push_str(&format!("。{} 项没有成功，仍在原处", o.failed.len()));
                }
                self.result = Some((text, o.failed));
                self.preview = None;
                self.sessions = None;
                true
            }
            Done::Undone(Ok(u)) => {
                let mut text = format!("已撤销 {} 项", format::count(u.restored));
                if u.missing > 0 {
                    text.push_str(&format!("，{} 项已经不在整理后的位置", u.missing));
                }
                if u.kept > 0 {
                    text.push_str(&format!("，{} 项被修改过或原件已不在，予以保留", u.kept));
                }
                if !u.failed.is_empty() {
                    text.push_str(&format!("，{} 项无法恢复", u.failed.len()));
                }
                self.result = Some((text, u.failed));
                self.sessions = None;
                true
            }
            Done::Executed(Err(e), _) | Done::Undone(Err(e)) => {
                env.actions.push(Action::Error(e));
                self.sessions = None;
                true
            }
        }
    }

    fn find_accounts(&mut self, env: &Env<'_>) {
        let generation = env.shared.generation.load(Relaxed);
        let ready = env.shared.status.lock().phase == Phase::Ready;
        // 索引完成后再找一次，数据目录可能被改放到了其他磁盘。
        let stamp = generation * 2 + ready as u64;
        if self.accounts_for == stamp || matches!(self.source, Source::Chat(_)) {
            return;
        }
        self.accounts_for = stamp;
        let (slot, shared, ctx) = (self.accounts.clone(), env.shared.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let mut bases = chat::locate(&shared.index.read());
            for d in chat::default_locations() {
                if !bases.iter().any(|b| platform::same_path(b, &d)) {
                    bases.push(d);
                }
            }
            *slot.lock() = Some(chat::accounts(&bases));
            ctx.request_repaint();
        });
    }

    pub fn show(&mut self, ui: &mut Ui, env: &mut Env<'_>) -> bool {
        self.find_accounts(env);
        let changed = self.collect(env);
        let area = ui.available_rect_before_wrap();
        let side = (area.width() * 0.36).clamp(330.0, 430.0);
        let (left, right) = area.split_left_right_at_x(area.left() + side);
        let right = egui::Rect::from_min_max(right.min + vec2(16.0, 0.0), right.max);
        ui.scope_builder(egui::UiBuilder::new().max_rect(left), |ui| {
            self.options(ui, env)
        });
        let x = left.right() + 8.0;
        ui.painter().vline(
            x,
            area.y_range(),
            ui.visuals().widgets.noninteractive.bg_stroke,
        );
        ui.scope_builder(egui::UiBuilder::new().max_rect(right), |ui| {
            self.main(ui, env)
        });
        ui.advance_cursor_after_rect(area);
        changed
    }

    // ---- 左侧：来源和方式 ----

    fn options(&mut self, ui: &mut Ui, env: &mut Env<'_>) {
        let before = env.config.clone();
        let busy = self.task.is_some();
        let mut start = false;
        egui::Panel::bottom("organize-start")
            .frame(egui::Frame::NONE.inner_margin(egui::Margin::symmetric(0, 8)))
            .show(ui, |ui| {
                let width = ui.available_width();
                start = theme::primary(ui, !busy, "预览整理结果", width).clicked();
                ui.vertical_centered(|ui| ui.weak("预览不会改动任何文件"));
            });
        ScrollArea::vertical()
            .id_salt("options")
            .auto_shrink(false)
            .show(ui, |ui| {
                ui.set_max_width(ui.available_width() - 12.0);
                self.source_section(ui);
                ui.add_space(10.0);
                Self::method_section(ui, env, matches!(self.source, Source::Chat(_)));
                ui.add_space(10.0);
                self.dest_section(ui);
                ui.add_space(10.0);
                Self::rules_section(ui, env);
            });
        if *env.config != before {
            self.preview = None;
            env.actions.push(Action::SaveConfig);
        }
        if start {
            self.start(env);
        }
    }

    fn source_section(&mut self, ui: &mut Ui) {
        ui.label(theme::title("来源", 15.0));
        let before = (
            self.source.clone(),
            self.folder.clone(),
            self.recurse,
            self.copy_chat,
        );
        ui.horizontal_wrapped(|ui| {
            for (name, path) in platform::common_folders() {
                let path = path.to_string_lossy().into_owned();
                let on = self.source == Source::Folder && self.folder == path;
                if chip(ui, on, name, None).clicked() {
                    self.source = Source::Folder;
                    self.folder = path;
                }
            }
        });
        let accounts = self.accounts.lock().clone();
        match &accounts {
            None => {
                ui.weak("正在查找聊天软件的文件…");
            }
            Some(list) if list.is_empty() => {
                ui.weak("没有找到微信、企业微信或 QQ 的文件");
            }
            Some(list) => {
                ui.horizontal_wrapped(|ui| {
                    for (i, a) in list.iter().enumerate() {
                        let on = self.source == Source::Chat(i);
                        let short: String = if a.id.chars().count() > 18 {
                            a.id.chars().take(17).chain(['…']).collect()
                        } else {
                            a.id.clone()
                        };
                        if chip(ui, on, &format!("{}　{short}", a.app), None)
                            .on_hover_text(&a.id)
                            .clicked()
                        {
                            self.source = Source::Chat(i);
                        }
                    }
                });
            }
        }
        if let Source::Chat(_) = self.source {
            ui.radio_value(
                &mut self.copy_chat,
                true,
                "复制出来（推荐，聊天记录里仍能打开）",
            );
            ui.radio_value(&mut self.copy_chat, false, "移动出来，节省空间");
            if !self.copy_chat {
                ui.colored_label(
                    ui.visuals().warn_fg_color,
                    "移动后，在聊天窗口里点这些文件会提示已失效。",
                );
            }
        } else {
            ui.horizontal(|ui| {
                let browse = if cfg!(windows) { 70.0 } else { 0.0 };
                ui.add(
                    TextEdit::singleline(&mut self.folder)
                        .hint_text("要整理的文件夹")
                        .desired_width(ui.available_width() - browse - 12.0),
                );
                if cfg!(windows)
                    && ui.button("浏览…").clicked()
                    && let Some(p) = platform::pick_folder(Some(Path::new(&self.folder)))
                {
                    self.folder = p.to_string_lossy().into_owned();
                }
            });
            ui.checkbox(&mut self.recurse, "连同子文件夹里的文件一起整理")
                .on_hover_text("软件和代码项目的文件夹不会被拆开");
        }
        if before
            != (
                self.source.clone(),
                self.folder.clone(),
                self.recurse,
                self.copy_chat,
            )
        {
            self.sync_dest();
        }
    }

    fn method_section(ui: &mut Ui, env: &mut Env<'_>, chat: bool) {
        let p = &mut env.config.organize;
        ui.label(theme::title("分类方式", 15.0));
        ui.checkbox(&mut p.rules_only, "只整理符合下方规则的文件");
        ui.add_enabled_ui(!p.rules_only, |ui| {
            let current = PRESETS
                .iter()
                .find(|(_, t)| *t == p.template)
                .map_or("自定义", |(name, _)| *name);
            ComboBox::from_id_salt("preset")
                .selected_text(current)
                .width(ui.available_width() - 8.0)
                .show_ui(ui, |ui| {
                    for (name, t) in PRESETS {
                        ui.selectable_value(&mut p.template, (*t).to_owned(), *name);
                    }
                });
            ui.add(TextEdit::singleline(&mut p.template).desired_width(f32::INFINITY))
                .on_hover_ui(variables_help);
        });
        ComboBox::from_id_salt("naming")
            .selected_text(naming_label(p.naming))
            .width(ui.available_width() - 8.0)
            .show_ui(ui, |ui| {
                for n in [Naming::Clean, Naming::Dated, Naming::Keep] {
                    ui.selectable_value(&mut p.naming, n, naming_label(n));
                }
            });
        ui.checkbox(&mut p.dedup, "内容相同的文件只保留一份").on_hover_text(
            "逐字节比较内容，不只看名字。\n移动时，多余的会集中到“重复文件”文件夹，不会直接删除。",
        );
        if !chat {
            ui.checkbox(&mut p.software, "识别软件文件夹，整个收进“程序”")
                .on_hover_text(
                    "已安装的软件不会移动。\n有快捷方式指向的软件会列出来，但默认不勾选。",
                );
        }
        if cfg!(windows) {
            ui.checkbox(&mut p.icons, "给分类文件夹换上对应的图标");
        }
    }

    fn dest_section(&mut self, ui: &mut Ui) {
        ui.label(theme::title("整理到", 15.0));
        ui.horizontal(|ui| {
            let browse = if cfg!(windows) { 70.0 } else { 0.0 };
            let r = ui.add(
                TextEdit::singleline(&mut self.dest)
                    .desired_width(ui.available_width() - browse - 12.0),
            );
            if r.changed() {
                self.dest_edited = true;
                self.preview = None;
            }
            if cfg!(windows)
                && ui.button("浏览…").clicked()
                && let Some(p) = platform::pick_folder(None)
            {
                self.dest = p.to_string_lossy().into_owned();
                self.dest_edited = true;
                self.preview = None;
            }
        });
    }

    fn rules_section(ui: &mut Ui, env: &mut Env<'_>) {
        let rules = &mut env.config.rules;
        let on = rules.iter().filter(|r| r.enabled).count();
        CollapsingHeader::new(format!("名称规则（启用 {on} 条）"))
            .id_salt("rules")
            .show(ui, |ui| {
                ui.weak("从上往下匹配，先命中的生效。条件的写法与搜索框相同。");
                let mut remove = None;
                let width = ui.available_width();
                for (i, r) in rules.iter_mut().enumerate() {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        ui.checkbox(&mut r.enabled, "");
                        let field = (width - 96.0) / 2.0;
                        ui.add(
                            TextEdit::singleline(&mut r.query)
                                .hint_text("条件")
                                .desired_width(field),
                        )
                        .on_hover_text(&r.query);
                        ui.weak("→");
                        ui.add(
                            TextEdit::singleline(&mut r.target)
                                .hint_text("目标文件夹")
                                .desired_width(field),
                        )
                        .on_hover_ui(variables_help);
                        if ui
                            .add(Button::new("×").frame(false))
                            .on_hover_text("删除规则")
                            .clicked()
                        {
                            remove = Some(i);
                        }
                    });
                }
                if let Some(i) = remove {
                    rules.remove(i);
                }
                ui.horizontal(|ui| {
                    if ui.button("添加规则").clicked() {
                        rules.push(Rule {
                            enabled: true,
                            query: String::new(),
                            target: String::new(),
                        });
                    }
                    if ui.button("恢复默认规则").clicked() {
                        *rules = organize::default_rules();
                    }
                });
            });
    }

    fn start(&mut self, env: &Env<'_>) {
        let prefs = &env.config.organize;
        let (sources, chat) = match self.source {
            Source::Folder => (vec![PathBuf::from(self.folder.trim())], false),
            Source::Chat(i) => {
                let list = self.accounts.lock();
                let dirs = list.as_ref().and_then(|l| l.get(i)).map(|a| a.dirs.clone());
                (dirs.unwrap_or_default(), true)
            }
        };
        let mut job = Job {
            sources,
            chat,
            dest: PathBuf::from(self.dest.trim()),
            template: (!prefs.rules_only).then(|| prefs.template.clone()),
            // 刚添加还没填写的空规则不影响使用。
            rules: env
                .config
                .rules
                .iter()
                .filter(|r| !(r.query.trim().is_empty() && r.target.trim().is_empty()))
                .cloned()
                .collect(),
            recurse: self.recurse,
            copy: chat && self.copy_chat,
            naming: prefs.naming,
            dedup: prefs.dedup,
            software: None,
            icons: prefs.icons,
        };
        let software = prefs.software && !chat;
        self.result = None;
        self.preview = None;
        self.spawn("正在分析文件", 0, move |progress| {
            if software {
                job.software = Some(Arc::new(platform::environment()));
            }
            Done::Planned(organize::plan(&job, progress).map_err(|e| e.to_string()))
        });
    }

    // ---- 右侧：预览、进度、记录 ----

    fn main(&mut self, ui: &mut Ui, env: &mut Env<'_>) {
        if let Some(t) = &self.task {
            let n = t.progress.items.load(Relaxed) as usize;
            ui.vertical_centered(|ui| {
                ui.add_space(ui.available_height() * 0.35);
                if t.total > 0 {
                    ui.label(format!(
                        "{}　{} / {}",
                        t.label,
                        format::count(n),
                        format::count(t.total)
                    ));
                    ui.add(ProgressBar::new(n as f32 / t.total as f32).desired_width(320.0));
                } else {
                    ui.add(Spinner::new().size(24.0));
                    ui.label(t.label);
                }
                ui.add_space(8.0);
                if ui.button("取消").clicked() {
                    t.progress.cancel.store(true, Relaxed);
                }
            });
            ui.request_repaint_after(std::time::Duration::from_millis(100));
            return;
        }
        if self.preview.is_some() {
            self.preview(ui, env);
            return;
        }
        if let Some((text, failed)) = &self.result {
            ui.label(RichText::new(text).size(16.0));
            if !failed.is_empty() {
                ScrollArea::vertical()
                    .id_salt("failed")
                    .max_height(180.0)
                    .show(ui, |ui| {
                        for (p, why) in failed {
                            ui.add(Label::new(format!("{why}　{}", p.display())).truncate());
                        }
                    });
            }
            ui.add_space(12.0);
        }
        self.history(ui);
    }

    fn preview(&mut self, ui: &mut Ui, env: &mut Env<'_>) {
        let Some(pv) = &mut self.preview else { return };
        let chosen = pv.plan.moves.iter().filter(|m| m.enabled);
        let (count, bytes) = chosen.fold((0, 0), |(n, b), m| (n + 1, b + m.size));
        let verb = if pv.plan.copy { "复制" } else { "移动" };

        ui.label(theme::title(
            format!("整理到 {}", pv.plan.dest.display()),
            15.0,
        ));
        let mut notes = Vec::new();
        for (n, text) in [
            (pv.plan.in_place, "已经整理过"),
            (pv.plan.duplicates, "内容重复"),
            (pv.plan.unmatched, "不符合规则"),
            (pv.plan.ignored, "缩略图、快捷方式、临时文件等不处理"),
            (pv.plan.encrypted, "微信加密的聊天图片，无法直接整理"),
        ] {
            if n > 0 {
                notes.push(format!("{} 个{text}", format::count(n)));
            }
        }
        if !notes.is_empty() {
            ui.weak(notes.join("　"));
        }
        if pv.plan.moves.is_empty() && pv.plan.kept.is_empty() {
            empty_state(ui, "没有需要整理的文件", "都已经在合适的位置了");
            return;
        }

        let (mut run, mut close) = (false, false);
        egui::Panel::bottom("organize-run")
            .frame(egui::Frame::NONE.inner_margin(egui::Margin::symmetric(0, 8)))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let label = format!(
                        "{verb} {} 项（{}）",
                        format::count(count),
                        format::size(bytes)
                    );
                    run = theme::primary(ui, count > 0, &label, 220.0).clicked();
                    close = ui.button("关闭预览").clicked();
                    ui.weak("之后可以随时撤销");
                });
            });
        pv.rows(ui, env);

        if close {
            self.preview = None;
        } else if run {
            let plan = self.preview.take().unwrap().plan;
            let copy = plan.copy;
            let label = if copy { "正在复制" } else { "正在移动" };
            self.spawn(label, count, move |progress| {
                let r = organize::execute(&plan, progress, &history_dir());
                Done::Executed(r.map_err(|e| e.to_string()), copy)
            });
        }
    }

    fn history(&mut self, ui: &mut Ui) {
        let list = self
            .sessions
            .get_or_insert_with(|| organize::sessions(&history_dir()));
        if list.is_empty() {
            if self.result.is_none() {
                empty_state(
                    ui,
                    "选好来源，点“预览整理结果”",
                    "确认之后才会真正开始，并且可以撤销",
                );
            }
            return;
        }
        ui.label(theme::title("整理记录", 15.0));
        let mut undo = None;
        ScrollArea::vertical()
            .id_salt("history")
            .auto_shrink(false)
            .show(ui, |ui| {
                for s in list.iter() {
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        if ui.button("撤销").clicked() {
                            undo = Some((s.journal.clone(), s.moved));
                        }
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            let verb = if s.copy { "复制" } else { "移动" };
                            ui.label(format!(
                                "{}　{verb} {} 项",
                                s.time.format("%Y-%m-%d %H:%M"),
                                format::count(s.moved)
                            ));
                            ui.add(
                                Label::new(
                                    RichText::new(format!("到 {}", s.dest.display())).weak(),
                                )
                                .truncate(),
                            );
                        });
                    });
                }
            });
        if let Some((journal, _)) = undo {
            self.result = None;
            self.spawn("正在撤销", 0, move |_| {
                Done::Undone(organize::undo(&journal).map_err(|e| e.to_string()))
            });
        }
    }
}

impl Preview {
    fn new(plan: Plan) -> Preview {
        let mut groups: Vec<Group> = Vec::new();
        for (i, m) in plan.moves.iter().enumerate() {
            match groups.last_mut() {
                Some(g) if g.folder == m.folder => {
                    g.range.end = i + 1;
                    g.size += m.size;
                }
                _ => groups.push(Group {
                    folder: m.folder.clone(),
                    range: i..i + 1,
                    size: m.size,
                }),
            }
        }
        // 组不多时直接展开，一眼看全。
        let open = if plan.moves.len() <= 40 {
            (0..groups.len()).collect()
        } else {
            HashSet::new()
        };
        let kept_open = plan.kept.len() <= 8;
        Preview {
            plan,
            groups,
            open,
            kept_open,
        }
    }

    fn rows(&mut self, ui: &mut Ui, env: &mut Env<'_>) {
        let mut rows = Vec::new();
        for (g, group) in self.groups.iter().enumerate() {
            rows.push(Row::Group(g));
            if self.open.contains(&g) {
                rows.extend(group.range.clone().map(Row::File));
            }
        }
        if !self.plan.kept.is_empty() {
            rows.push(Row::KeptHeader);
            if self.kept_open {
                rows.extend((0..self.plan.kept.len()).map(Row::Kept));
            }
        }
        let height = 26.0;
        let area = ScrollArea::vertical().id_salt("preview").auto_shrink(false);
        area.show_rows(ui, height, rows.len(), |ui, range| {
            for &row in &rows[range] {
                let (rect, r) = ui
                    .allocate_exact_size(vec2(ui.available_width() - 8.0, height), Sense::click());
                if r.hovered() {
                    let c = ui.visuals().widgets.inactive.weak_bg_fill;
                    ui.painter().rect_filled(rect, 4.0, c);
                }
                let mut child = ui.new_child(
                    egui::UiBuilder::new()
                        .id_salt(row_key(row))
                        .max_rect(rect.shrink2(vec2(4.0, 0.0)))
                        .layout(Layout::left_to_right(Align::Center)),
                );
                match row {
                    Row::Group(g) => self.group_row(&mut child, g, &r),
                    Row::File(i) => self.file_row(&mut child, i, &r, env),
                    Row::KeptHeader => {
                        disclosure(&mut child, self.kept_open);
                        child.label(theme::title("保持不动", 14.0));
                        child.weak(format!("{} 个文件夹", self.plan.kept.len()));
                        if r.clicked() {
                            self.kept_open = !self.kept_open;
                        }
                    }
                    Row::Kept(i) => {
                        let k = &self.plan.kept[i];
                        child.add_space(22.0);
                        verdict_icon(&mut child, k.verdict);
                        let name = k.path.file_name().unwrap_or(k.path.as_os_str());
                        child.label(name.to_string_lossy());
                        child.add(Label::new(RichText::new(&k.reason).weak()).truncate());
                        r.on_hover_ui(|ui| {
                            ui.label(k.path.to_string_lossy());
                            ui.label(format!("{}：{}", k.verdict.label(), k.reason));
                            ui.weak(&k.tip);
                        });
                    }
                }
            }
        });
    }

    fn group_row(&mut self, ui: &mut Ui, g: usize, r: &egui::Response) {
        let group = &self.groups[g];
        let moves = &mut self.plan.moves[group.range.clone()];
        let on = moves.iter().filter(|m| m.enabled).count();
        disclosure(ui, self.open.contains(&g));
        let mut all = on == moves.len();
        let partly = on > 0 && !all;
        if ui
            .add(egui::Checkbox::without_text(&mut all).indeterminate(partly))
            .changed()
        {
            moves.iter_mut().for_each(|m| m.enabled = all);
        }
        let name = if group.folder.is_empty() {
            "（目标文件夹）"
        } else {
            &group.folder
        };
        ui.label(theme::title(name, 14.0));
        ui.weak(format!(
            "{} 项，{}",
            format::count(group.range.len()),
            format::size(group.size)
        ));
        if r.clicked() && !self.open.remove(&g) {
            self.open.insert(g);
        }
    }

    fn file_row(&mut self, ui: &mut Ui, i: usize, r: &egui::Response, env: &mut Env<'_>) {
        let m = &mut self.plan.moves[i];
        ui.add_space(22.0);
        ui.add(egui::Checkbox::without_text(&mut m.enabled));
        let color = theme::category_color(m.category, ui.visuals().dark_mode);
        let (dot, _) = ui.allocate_exact_size(vec2(9.0, 9.0), Sense::hover());
        ui.painter().rect_filled(dot, 2.5, color);
        let file = |p: &Path| {
            p.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        };
        let (old, new) = (file(&m.src), file(&m.dest));
        let v = ui.visuals();
        let (text, weak, warn) = (v.text_color(), v.weak_text_color(), v.warn_fg_color);
        let size = elided(ui, &format::size(m.size), 12.0, weak, 80.0);
        let end = ui.max_rect().right();
        let mid = ui.max_rect().center().y;
        let size_x = end - size.size().x;
        ui.painter()
            .galley(pos2(size_x, mid - size.size().y / 2.0), size, weak);

        let mut x = ui.cursor().left();
        let mut write = |ui: &Ui, s: &str, color: Color32, share: f32| {
            let room = (size_x - 12.0 - x) * share;
            if room > 20.0 {
                let g = elided(ui, s, 14.0, color, room);
                let w = g.size().x;
                ui.painter()
                    .galley(pos2(x, mid - g.size().y / 2.0), g, color);
                x += w + 8.0;
            }
        };
        if m.is_dir {
            write(ui, &new, text, 0.4);
            write(
                ui,
                m.tip.as_deref().unwrap_or(""),
                if m.enabled { weak } else { warn },
                1.0,
            );
        } else {
            write(ui, &new, text, 0.62);
            if old != new {
                write(ui, &format!("原名 {old}"), weak, 1.0);
            }
        }
        r.clone().on_hover_ui(|ui| {
            ui.label(format!("从　{}", m.src.display()));
            ui.label(format!("到　{}", m.dest.display()));
            if let Some(t) = &m.tip {
                ui.weak(t);
            }
        });
        if r.double_clicked() {
            env.actions.push(Action::Reveal(m.src.clone()));
        }
    }
}

fn row_key(row: Row) -> (u8, usize) {
    match row {
        Row::Group(i) => (0, i),
        Row::File(i) => (1, i),
        Row::KeptHeader => (2, 0),
        Row::Kept(i) => (3, i),
    }
}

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

fn naming_label(n: Naming) -> &'static str {
    match n {
        Naming::Clean => "规范文件名：去掉 (1)、副本，乱码名改为日期",
        Naming::Dated => "日期 + 规范文件名",
        Naming::Keep => "保持原文件名",
    }
}

fn variables_help(ui: &mut Ui) {
    ui.label("用 / 分隔各层文件夹，可以使用这些变量：");
    Grid::new("vars").num_columns(2).show(ui, |ui| {
        for (name, meaning) in VARIABLES {
            ui.monospace(*name);
            ui.weak(*meaning);
            ui.end_row();
        }
    });
}
