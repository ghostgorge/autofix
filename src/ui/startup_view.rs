//! 软件页的“开机启动”部分。

use super::search_view::chip;
use super::task::Task;
use super::uninstall_view::{Icons, search_url};
use super::{Action, Env, empty_state, theme};
use crate::platform;
use crate::startup::{self, Advice, Entry, Machine, Source};
use crate::uninstall::{self, Hive, Key};
use eframe::egui::{
    self, Align, Button, Frame, Label, Layout, Margin, RichText, Sense, Spinner, TextEdit, Ui,
};
use egui_extras::{Column, TableBuilder};
use parking_lot::Mutex;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Default)]
enum Show {
    #[default]
    All,
    On,
    Off,
    Broken,
}

impl Show {
    fn has(self, e: &Entry) -> bool {
        match self {
            Show::All => true,
            Show::On => e.enabled,
            Show::Off => !e.enabled,
            Show::Broken => e.advice == Advice::Broken,
        }
    }
}

struct Changed {
    source: Source,
    name: String,
    on: bool,
    result: Result<(), String>,
}

#[derive(Default)]
pub struct StartupView {
    running: bool,
    found: Arc<Mutex<Option<Vec<Entry>>>>,
    entries: Option<Vec<Entry>>,
    show: Show,
    filter: String,
    focus: Option<Source>,
    /// 停用“建议保留”的之前再问一次。
    ask: Option<Entry>,
    task: Option<Task<Changed>>,
    icons: Icons,
}

/// 用真实的系统执行。
fn with_machine<T>(work: impl FnOnce(&Machine<'_>) -> T) -> T {
    let env = platform::environment();
    work(&Machine {
        sys: &uninstall::system(),
        env: &env,
        folders: startup::folders(),
        about: &platform::about,
        record: startup::record_file(),
    })
}

fn icon_of(e: &Entry) -> Option<String> {
    Some(format!("{},0", e.program.as_ref()?.display()))
}

/// 在注册表编辑器里能看到的位置。
fn key_of(e: &Entry) -> Option<Key> {
    match &e.source {
        Source::Run(k, _) | Source::Store(k) => Some(k.clone()),
        Source::Service { name, .. } => {
            let path = format!(r"SYSTEM\CurrentControlSet\Services\{name}");
            Some(Key::new(Hive::Machine, path))
        }
        _ => None,
    }
}

impl StartupView {
    /// 还没有读取过就在后台读取。
    pub fn ensure(&mut self, ctx: &egui::Context) {
        if let Some(list) = self.found.lock().take() {
            self.running = false;
            self.entries = Some(list);
        }
        if self.entries.is_none() && !self.running {
            self.start(ctx);
        }
    }

    fn start(&mut self, ctx: &egui::Context) {
        self.running = true;
        let (slot, ctx) = (self.found.clone(), ctx.clone());
        let load_icons = self.icons.loader(ctx.clone());
        std::thread::spawn(move || {
            let list = std::panic::catch_unwind(|| with_machine(|m| m.list())).unwrap_or_default();
            let icons: Vec<String> = list.iter().filter_map(icon_of).collect();
            *slot.lock() = Some(list);
            ctx.request_repaint();
            load_icons(icons);
        });
    }

    /// 正在生效的数量和其中可以停用的数量，还没读取完时没有。
    pub fn count(&self) -> Option<(usize, usize)> {
        let on = self.entries.as_ref()?.iter().filter(|e| e.enabled);
        let spare = on.clone().filter(|e| e.advice != Advice::Keep);
        Some((on.count(), spare.count()))
    }

    pub fn dialog_open(&self) -> bool {
        self.ask.is_some()
    }

    fn set(&mut self, ctx: &egui::Context, e: Entry, on: bool) {
        self.task = Some(Task::spawn(ctx, "", 0, move |_| Changed {
            result: with_machine(|m| m.set(&e, on)),
            source: e.source,
            name: e.name,
            on,
        }));
    }

    fn collect(&mut self, env: &mut Env<'_>) {
        let Some(done) = Task::take(&mut self.task) else {
            return;
        };
        let Some(c) = done else {
            env.actions
                .push(Action::Error("内部错误，没有修改成功".into()));
            return;
        };
        if let Err(e) = c.result {
            env.actions.push(Action::Error(format!("{}：{e}", c.name)));
            return;
        }
        let list = self.entries.iter_mut().flatten();
        // 只改状态，不重新排序，刚点过的一行才不会跑掉。
        list.filter(|e| e.source == c.source)
            .for_each(|e| e.enabled = c.on);
        let text = if c.on {
            format!("{} 恢复了开机启动", c.name)
        } else {
            format!("{} 不再随开机启动，随时可以重新打开", c.name)
        };
        env.actions.push(Action::Toast(text));
    }

    pub fn filters(&mut self, ui: &mut Ui) {
        ui.spacing_mut().item_spacing.x = 4.0;
        let list = self.entries.as_deref().unwrap_or_default();
        for (show, label) in [
            (Show::All, "全部"),
            (Show::On, "开机启动"),
            (Show::Off, "已停用"),
            (Show::Broken, "已失效"),
        ] {
            let n = list.iter().filter(|e| show.has(e)).count();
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
        if self.running {
            ui.add(Spinner::new().size(16.0));
        } else if ui.button("重新检查").clicked() {
            self.start(ui.ctx());
        }
    }

    pub fn show(&mut self, ui: &mut Ui, env: &mut Env<'_>) {
        self.collect(env);
        let Some(entries) = &self.entries else {
            empty_state(
                ui,
                "正在检查开机启动项",
                "包括注册表、启动文件夹、计划任务和后台服务",
            );
            return;
        };
        let none = entries.is_empty();
        let text = self.filter.trim().to_lowercase();
        let list: Vec<Entry> = entries
            .iter()
            .filter(|e| self.show.has(e))
            .filter(|e| {
                let has = |s: &str| s.to_lowercase().contains(&text);
                text.is_empty() || has(&e.name) || has(&e.publisher)
            })
            .cloned()
            .collect();
        egui::Panel::bottom("startup-detail")
            .frame(Frame::NONE.inner_margin(Margin::symmetric(0, 8)))
            .show(ui, |ui| {
                self.detail(ui, env, &list);
                if !env.elevated && cfg!(windows) {
                    ui.horizontal(|ui| {
                        ui.weak("现在是普通权限：看不到计划任务，也不能改动属于所有用户的启动项。");
                        if platform::can_elevate() && ui.button("获取管理员权限").clicked() {
                            env.actions.push(Action::Elevate);
                        }
                    });
                }
            });
        if list.is_empty() {
            let (title, hint) = if none {
                ("没有软件随开机启动", "微软自己的服务和驱动不会列在这里")
            } else {
                ("没有符合条件的启动项", "换一个筛选条件试试")
            };
            empty_state(ui, title, hint);
        } else {
            self.table(ui, env, &list);
        }
    }

    fn toggle(&mut self, ctx: &egui::Context, e: &Entry) {
        if e.enabled && e.advice == Advice::Keep {
            self.ask = Some(e.clone());
        } else {
            self.set(ctx, e.clone(), !e.enabled);
        }
    }

    fn table(&mut self, ui: &mut Ui, env: &mut Env<'_>, list: &[Entry]) {
        let width = ui.available_width();
        TableBuilder::new(ui)
            .id_salt(theme::table_id("startup-table", width))
            .striped(true)
            .resizable(true)
            .sense(Sense::click())
            .cell_layout(Layout::left_to_right(Align::Center))
            .column(Column::exact(74.0))
            .column(Column::initial(width * 0.25).at_least(120.0).clip(true))
            .column(Column::initial(width * 0.17).at_least(80.0).clip(true))
            .column(Column::initial(96.0).at_least(80.0).clip(true))
            .column(Column::initial(84.0).at_least(76.0).clip(true))
            .column(Column::remainder().at_least(140.0).clip(true))
            .auto_shrink(false)
            .header(28.0, |mut h| {
                for t in ["开机启动", "名称", "发布者", "来自", "建议", "说明"] {
                    h.col(|ui| {
                        ui.label(theme::title(t, 13.0));
                    });
                }
            })
            .body(|body| {
                body.rows(30.0, list.len(), |mut row| {
                    let e = &list[row.index()];
                    let allowed = env.elevated || !e.source.needs_admin();
                    row.set_selected(self.focus.as_ref() == Some(&e.source));
                    row.col(|ui| {
                        ui.add_space(6.0);
                        let free = allowed && self.task.is_none();
                        let r = theme::switch(ui, e.enabled, free);
                        let r = if allowed {
                            r
                        } else {
                            r.on_hover_text("它属于所有用户，要管理员权限才能改动")
                        };
                        if r.clicked() {
                            self.toggle(ui.ctx(), e);
                        }
                    });
                    let text = |ui: &mut Ui, t: RichText| {
                        ui.add(Label::new(t).truncate().selectable(false));
                    };
                    row.col(|ui| {
                        self.icons.show(ui, &e.name, icon_of(e).as_ref());
                        let name = RichText::new(&e.name);
                        text(ui, if e.enabled { name } else { name.weak() });
                    });
                    row.col(|ui| text(ui, RichText::new(&e.publisher).weak()));
                    row.col(|ui| text(ui, RichText::new(e.source.label()).weak()));
                    row.col(|ui| {
                        let color = match e.advice {
                            Advice::Broken => ui.visuals().warn_fg_color,
                            _ => ui.visuals().text_color(),
                        };
                        text(ui, RichText::new(e.advice.label()).color(color));
                    });
                    row.col(|ui| text(ui, RichText::new(e.why).weak()));
                    let r = row.response();
                    if r.clicked() || r.secondary_clicked() {
                        self.focus = Some(e.source.clone());
                    }
                    r.context_menu(|ui| menu(ui, env, e));
                });
            });
    }

    fn detail(&mut self, ui: &mut Ui, env: &mut Env<'_>, list: &[Entry]) {
        let found = list.iter().find(|e| Some(&e.source) == self.focus.as_ref());
        let Some(e) = found else {
            ui.weak(
                "关掉左边的开关，下次开机它就不再自己启动。软件不会被卸载，开关随时可以再打开。",
            );
            return;
        };
        ui.horizontal_wrapped(|ui| {
            ui.strong(&e.name);
            ui.weak(e.why);
            if let Some(p) = place(e)
                && ui.button("打开所在位置").clicked()
            {
                env.actions.push(Action::Reveal(p));
            }
            if ui.button("上网搜索它是什么").clicked() {
                env.actions.push(Action::Web(search_url(&about(e))));
            }
        });
        if !e.command.is_empty() {
            let line = RichText::new(&e.command).weak();
            ui.add(Label::new(line).truncate())
                .on_hover_text(&e.command);
        }
    }

    pub fn dialog(&mut self, ctx: &egui::Context) {
        let Some(e) = &self.ask else { return };
        let (mut yes, mut close) = (false, false);
        let response = theme::dialog(ctx, "startup-ask").show(ctx, |ui| {
            ui.set_width(440.0);
            ui.label(theme::title(format!("停用 {}？", e.name), 17.0));
            ui.label(format!("{}。", e.why));
            ui.weak("只是不再随开机启动，之后可以在这里重新打开。");
            theme::buttons(ui, |ui| {
                close = theme::primary(ui, true, "保留", 90.0).clicked();
                yes = ui.button("仍然停用").clicked();
            });
        });
        if yes {
            let e = self.ask.take().unwrap();
            self.set(ctx, e, false);
        } else if close || response.should_close() {
            self.ask = None;
        }
    }
}

fn place(e: &Entry) -> Option<PathBuf> {
    match &e.source {
        Source::Folder(_, file) if e.advice == Advice::Broken => Some(file.clone()),
        _ => e.program.clone().filter(|p| p.exists()),
    }
}

/// 上网搜索时用的词。只有名称时加上“开机启动”，结果更对题。
fn about(e: &Entry) -> String {
    let file = e.program.as_ref().and_then(|p| p.file_name());
    match file {
        Some(f) => format!("{} {}", e.name, f.to_string_lossy()),
        None => format!("{} 开机启动", e.name),
    }
}

fn menu(ui: &mut Ui, env: &mut Env<'_>, e: &Entry) {
    ui.set_min_width(190.0);
    let item = |ui: &mut Ui, on: bool, label: &str| {
        let clicked = ui.add_enabled(on, Button::new(label)).clicked();
        if clicked {
            ui.close();
        }
        clicked
    };
    let at = place(e);
    if item(ui, at.is_some(), "打开所在位置") {
        env.actions.push(Action::Reveal(at.unwrap()));
    }
    if let Some(key) = key_of(e)
        && item(ui, true, "在注册表编辑器中打开")
    {
        env.actions.push(Action::Regedit(key));
    }
    ui.separator();
    if item(ui, true, "上网搜索它是什么") {
        env.actions.push(Action::Web(search_url(&about(e))));
    }
    if item(ui, !e.command.is_empty(), "复制命令") {
        ui.ctx().copy_text(e.command.clone());
    }
}
