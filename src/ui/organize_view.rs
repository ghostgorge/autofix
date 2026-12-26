use super::auto_view::AutoView;
use super::rename_view::RenameView;
use super::search_view::chip;
use super::software_view::verdict_icon;
use super::task::Task;
use super::{Action, Env, disclosure, elided, empty_state, format, theme};
use crate::autosort::{self, history_dir};
use crate::chat::{self, Account};
use crate::engine::Phase;
use crate::organize::{
    self, Job, Naming, Outcome, PRESETS, Plan, Rule, Session, Undone, VARIABLES,
};
use crate::platform;
use crate::scan::Progress;
use eframe::egui::{
    self, Align, Button, CollapsingHeader, Color32, ComboBox, Grid, Label, Layout, RichText,
    ScrollArea, Sense, TextEdit, Ui, pos2, vec2,
};
use parking_lot::Mutex;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

enum Done {
    Planned(Result<Plan, String>),
    Executed(Result<Outcome, String>, &'static str),
    Undone(Result<Undone, String>),
}

#[derive(Clone, PartialEq)]
enum Source {
    Folder,
    Chat(usize),
}

#[derive(Clone, Copy, PartialEq)]
enum Method {
    /// 分类放进文件夹。
    Sort,
    /// 只规范文件名，不移动。
    Clean,
    /// 按用户填写的格式批量改名。
    Rename,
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

pub struct Preview {
    pub plan: Plan,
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
    method: Method,
    rename: RenameView,
    auto_sort: AutoView,
    copy_chat: bool,
    /// 找到聊天账号后自动选中。
    want_chat: bool,
    /// 从首页或右键菜单进来，直接开始预览。
    auto: bool,
    accounts: Arc<Mutex<Option<Vec<Account>>>>,
    accounts_for: u64,
    preview: Option<Preview>,
    result: Option<(String, Vec<(PathBuf, String)>)>,
    task: Option<Task<Done>>,
    sessions: Option<Vec<Session>>,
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
            method: Method::Sort,
            rename: RenameView::default(),
            auto_sort: AutoView::default(),
            copy_chat: true,
            want_chat: false,
            auto: false,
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
        self.auto = true;
        self.sync_dest();
    }

    /// 批量改这几项的名字。
    pub fn rename(&mut self, list: Vec<PathBuf>) {
        self.source = Source::Folder;
        self.method = Method::Rename;
        self.preview = None;
        self.result = None;
        self.rename.set_list(list);
    }

    pub fn show_plan(&mut self, plan: Plan) {
        self.result = None;
        self.preview = Some(Preview::new(plan));
    }

    /// 退出程序前调用。
    pub fn finish(&self) {
        if let Some(t) = &self.task {
            t.finish();
        }
    }

    /// 首页的“整理聊天文件”：选中第一个聊天账号。
    pub fn select_chat(&mut self) {
        self.want_chat = true;
        self.auto = true;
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
        self.task = Some(Task::spawn(&self.ctx, label, total, work));
    }

    /// 返回 true 表示磁盘上的文件有变动。
    fn collect(&mut self, env: &mut Env<'_>) -> bool {
        let Some(done) = Task::take(&mut self.task) else {
            return false;
        };
        let done = done.unwrap_or_else(|| Done::Planned(Err("内部错误，操作没有完成".into())));
        match done {
            Done::Planned(Ok(plan)) => {
                self.preview = Some(Preview::new(plan));
                false
            }
            Done::Planned(Err(e)) => {
                env.actions.push(Action::Error(e));
                false
            }
            Done::Executed(Ok(o), verb) => {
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
                if env.config.auto.on {
                    autosort::leave_alone(&env.config.auto, &u.paths);
                }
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
            let bases = chat::all_bases(&shared.index.read());
            *slot.lock() = Some(chat::accounts(&bases));
            ctx.request_repaint();
        });
    }

    pub fn show(&mut self, ui: &mut Ui, env: &mut Env<'_>) -> bool {
        self.find_accounts(env);
        let changed = self.collect(env);
        if changed {
            self.rename.reload();
        }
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
        // 批量改名时右边随时显示结果，不用另外点预览。
        if self.renaming() != Some(Method::Rename) {
            egui::Panel::bottom("organize-start")
                .frame(egui::Frame::NONE.inner_margin(egui::Margin::symmetric(0, 8)))
                .show(ui, |ui| {
                    let width = ui.available_width();
                    start = theme::primary(ui, !busy, "预览整理结果", width).clicked();
                    ui.vertical_centered(|ui| ui.weak("预览不会改动任何文件"));
                });
        }
        ScrollArea::vertical()
            .id_salt("options")
            .auto_shrink(false)
            .show(ui, |ui| {
                ui.set_max_width(ui.available_width() - 12.0);
                self.source_section(ui);
                ui.add_space(10.0);
                self.method_section(ui, env);
                if self.renaming().is_none() {
                    ui.add_space(10.0);
                    self.dest_section(ui);
                    ui.add_space(10.0);
                    Self::rules_section(ui, env);
                }
            });
        if *env.config != before {
            self.preview = None;
            env.actions.push(Action::SaveConfig);
        }
        if start || (self.auto && !busy && !self.want_chat) {
            self.auto = false;
            self.start(env);
        }
    }

    fn source_section(&mut self, ui: &mut Ui) {
        ui.label(theme::title("来源", 15.0));
        if self.renaming() == Some(Method::Rename)
            && let Some(n) = self.rename.selected()
        {
            ui.horizontal(|ui| {
                ui.label(format!("选中的 {} 项", format::count(n)));
                if ui.button("改为整个文件夹").clicked() {
                    self.rename.clear_list();
                }
            });
            return;
        }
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
        if self.want_chat
            && let Some(list) = &accounts
        {
            self.want_chat = false;
            if !list.is_empty() && self.source == Source::Folder {
                self.source = Source::Chat(0);
            }
        }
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
            let what = match self.renaming() {
                Some(_) => "连同子文件夹里的文件一起改名",
                None => "连同子文件夹里的文件一起整理",
            };
            ui.checkbox(&mut self.recurse, what)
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

    /// 在原地改名的方式；要移动或复制时没有。
    fn renaming(&self) -> Option<Method> {
        (self.method != Method::Sort && self.source == Source::Folder).then_some(self.method)
    }

    fn method_section(&mut self, ui: &mut Ui, env: &mut Env<'_>) {
        let p = &mut env.config.organize;
        let chat = self.source != Source::Folder;
        ui.label(theme::title("整理方式", 15.0));
        if !chat {
            let before = self.method;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                for (m, label, tip) in [
                    (Method::Sort, "分类放进文件夹", ""),
                    (
                        Method::Clean,
                        "规范文件名",
                        "自动去掉 (1)、副本等，乱码名改成日期。不移动文件",
                    ),
                    (
                        Method::Rename,
                        "批量改名",
                        "自己决定怎么改：查找替换、编号、加日期。不移动文件",
                    ),
                ] {
                    let r = chip(ui, self.method == m, label, None);
                    let r = if tip.is_empty() {
                        r
                    } else {
                        r.on_hover_text(tip)
                    };
                    if r.clicked() {
                        self.method = m;
                    }
                }
            });
            if self.method != before {
                self.preview = None;
                self.result = None;
                self.rename.reload();
                if self.method == Method::Clean && p.naming == Naming::Keep {
                    p.naming = Naming::Clean;
                }
            }
            if self.method == Method::Rename {
                if self.rename.options(ui) {
                    self.result = None;
                }
                return;
            }
        }
        let renaming = self.renaming().is_some();
        if !renaming {
            let current = PRESETS
                .iter()
                .find(|(_, t)| *t == p.template)
                .map_or("自定义", |(name, _)| *name);
            ui.add_enabled_ui(!p.rules_only, |ui| {
                ComboBox::from_id_salt("preset")
                    .selected_text(current)
                    .width(ui.available_width() - 8.0)
                    .show_ui(ui, |ui| {
                        for (name, t) in PRESETS {
                            ui.selectable_value(&mut p.template, (*t).to_owned(), *name);
                        }
                    });
            });
        }
        ComboBox::from_id_salt("naming")
            .selected_text(naming_label(p.naming))
            .width(ui.available_width() - 8.0)
            .show_ui(ui, |ui| {
                for n in [Naming::Clean, Naming::Dated, Naming::Keep] {
                    if !(renaming && n == Naming::Keep) {
                        ui.selectable_value(&mut p.naming, n, naming_label(n));
                    }
                }
            });
        ui.checkbox(&mut p.content, "看不出内容的文件，打开看一眼再判断").on_hover_text(
            "文档读取开头的标题，例如把乱码名字的 PDF 认出来是发票还是合同；照片读取拍摄时间。\n\
             支持 docx、xlsx、pptx、pdf、txt。只在本机读取，不会上传。",
        );
        if renaming {
            return;
        }
        ui.checkbox(&mut p.dedup, "内容相同的文件只保留一份").on_hover_text(
            "逐字节比较内容，不只看名字。\n移动时，多余的会集中到“重复文件”文件夹，不会直接删除。",
        );
        if !chat {
            ui.checkbox(&mut p.software, "识别软件文件夹，整个收进“程序”")
                .on_hover_text(
                    "已安装的软件不会移动。\n有快捷方式指向的软件会列出来，但默认不勾选。",
                );
        }
        CollapsingHeader::new("更多选项")
            .id_salt("more")
            .show(ui, |ui| {
                ui.checkbox(&mut p.rules_only, "只整理符合名称规则的文件，其余不动");
                if cfg!(windows) {
                    ui.checkbox(&mut p.icons, "给分类文件夹换上对应的图标");
                }
                ui.add_enabled_ui(!p.rules_only, |ui| {
                    ui.label("文件夹结构");
                    ui.add(TextEdit::singleline(&mut p.template).desired_width(f32::INFINITY))
                        .on_hover_ui(variables_help);
                });
            });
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
            content: prefs.content,
            in_place: self.renaming().is_some(),
            only: None,
            auto: false,
        };
        let software = prefs.software && !chat && self.renaming().is_none();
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
            t.show(ui);
            return;
        }
        if self.preview.is_some() {
            self.preview(ui, env);
            return;
        }
        let renaming = self.renaming() == Some(Method::Rename);
        if renaming && self.result.is_none() {
            let plan = self.rename.show(ui, env, &self.folder, self.recurse);
            if let Some(plan) = plan {
                let n = plan.moves.iter().filter(|m| m.enabled).count();
                self.spawn("正在改名", n, move |progress| {
                    let r = organize::execute(&plan, progress, &history_dir());
                    Done::Executed(r.map_err(|e| e.to_string()), "改名")
                });
                return;
            }
            if !self.rename.is_idle() {
                return;
            }
        }
        if let Some((text, failed)) = &self.result {
            ui.label(RichText::new(text).size(16.0));
            if !failed.is_empty() {
                ScrollArea::vertical()
                    .id_salt("failed")
                    .max_height(180.0)
                    .show(ui, |ui| {
                        for (p, why) in failed {
                            ui.horizontal(|ui| {
                                if why == organize::IN_USE && ui.small_button("谁在用？").clicked()
                                {
                                    env.actions.push(Action::Who(vec![p.clone()]));
                                }
                                ui.add(Label::new(format!("{why}　{}", p.display())).truncate());
                            });
                        }
                    });
            }
            ui.add_space(12.0);
            if renaming {
                if ui.button("继续改名").clicked() {
                    self.result = None;
                }
                ui.add_space(12.0);
            }
        }
        if self.renaming().is_none() && self.auto_sort.show(ui, env) {
            self.sessions = None;
        }
        self.history(ui);
    }

    fn preview(&mut self, ui: &mut Ui, env: &mut Env<'_>) {
        let Some(pv) = &mut self.preview else { return };
        let chosen = pv.plan.moves.iter().filter(|m| m.enabled);
        let (count, bytes) = chosen.fold((0, 0), |(n, b), m| (n + 1, b + m.size));
        let renaming = pv.plan.in_place_only;
        let verb = match (renaming, pv.plan.copy) {
            (true, _) => "改名",
            (_, true) => "复制",
            _ => "移动",
        };
        let heading = if renaming {
            "规范文件名，文件留在原来的文件夹".to_owned()
        } else {
            format!("整理到 {}", pv.plan.dest.display())
        };
        ui.label(theme::title(heading, 15.0));
        let mut notes = Vec::new();
        for (n, text) in [
            (pv.plan.by_content, "按内容里的标题识别"),
            (
                pv.plan.in_place,
                if renaming {
                    "名字已经规范"
                } else {
                    "已经整理过"
                },
            ),
            (pv.plan.duplicates, "内容重复"),
            (pv.plan.unmatched, "不符合规则"),
            (pv.plan.ignored, "程序、快捷方式、临时文件等不处理"),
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
            empty_state(
                ui,
                "没有需要整理的文件",
                if renaming {
                    "文件名都已经规范了"
                } else {
                    "都已经在合适的位置了"
                },
            );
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
            let label = match verb {
                "复制" => "正在复制",
                "改名" => "正在改名",
                _ => "正在移动",
            };
            self.spawn(label, count, move |progress| {
                let r = organize::execute(&plan, progress, &history_dir());
                Done::Executed(r.map_err(|e| e.to_string()), verb)
            });
        }
    }

    fn history(&mut self, ui: &mut Ui) {
        let list = self
            .sessions
            .get_or_insert_with(|| organize::sessions(&history_dir()));
        if list.is_empty() {
            if self.result.is_none() && self.renaming() != Some(Method::Rename) {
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
                            let verb = match (s.auto, s.renamed, s.copy) {
                                (true, ..) => "自动归类",
                                (_, true, _) => "改名",
                                (_, _, true) => "复制",
                                _ => "移动",
                            };
                            ui.label(format!(
                                "{}　{verb} {} 项",
                                s.time.format("%Y-%m-%d %H:%M"),
                                format::count(s.moved)
                            ));
                            ui.add(
                                Label::new(
                                    RichText::new(if s.renamed {
                                        s.dest.display().to_string()
                                    } else {
                                        format!("到 {}", s.dest.display())
                                    })
                                    .weak(),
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
    pub fn new(plan: Plan) -> Preview {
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

    /// 重新计算之后，展开着的文件夹仍然展开。
    pub fn keep_open(&mut self, old: &Preview) {
        if self.groups.len() != old.groups.len() {
            return;
        }
        self.open.clone_from(&old.open);
    }

    pub fn rows(&mut self, ui: &mut Ui, env: &mut Env<'_>) {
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
            if self.plan.in_place_only {
                "（这个文件夹）"
            } else {
                "（目标文件夹）"
            }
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
            write(ui, &new, if m.enabled { text } else { weak }, 0.5);
            if old != new {
                let room = if m.tip.is_some() { 0.6 } else { 1.0 };
                write(ui, &format!("原名 {old}"), weak, room);
            }
            if let Some(t) = &m.tip {
                write(ui, t, warn, 1.0);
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
