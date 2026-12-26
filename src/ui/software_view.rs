use super::search_view::chip;
use super::startup_view::StartupView;
use super::uninstall_view::UninstallView;
use super::{Action, Env, empty_state, format, theme};
use crate::engine::Phase;
use crate::organize::{self, Plan};
use crate::platform;
use crate::software::{self, Item, Kind, Verdict};
use eframe::egui::{
    self, Align, Button, Color32, Label, Layout, RichText, Sense, Spinner, Stroke, TextEdit, Ui,
    vec2,
};
use egui_extras::{Column, TableBuilder};
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Default)]
struct Survey {
    running: bool,
    items: Option<Arc<Vec<Item>>>,
}

#[derive(Default)]
pub struct SoftwareView {
    survey: Arc<Mutex<Survey>>,
    items: Arc<Vec<Item>>,
    verdict: Option<Verdict>,
    kind: Option<Kind>,
    filter: String,
    checked: HashSet<PathBuf>,
    focus: Option<usize>,
    dest: String,
    mode: Mode,
    uninstall: UninstallView,
    pub startup: StartupView,
}

/// 软件页的几个部分。
#[derive(Clone, Copy, PartialEq, Default)]
enum Mode {
    #[default]
    Uninstall,
    Startup,
    Move,
}

fn verdict_color(v: Verdict) -> Color32 {
    match v {
        Verdict::Movable => Color32::from_rgb(0x0a, 0xac, 0x23),
        Verdict::Careful => Color32::from_rgb(0xf1, 0x8a, 0x59),
        Verdict::Fixed => Color32::from_rgb(0xdc, 0x3c, 0x3d),
    }
}

/// 结论图标：圆形对勾、三角叹号、方形横杠。形状各不相同，不单靠颜色区分。
pub fn verdict_icon(ui: &mut Ui, v: Verdict) {
    let (rect, _) = ui.allocate_exact_size(vec2(15.0, 15.0), Sense::hover());
    let (c, p, color) = (rect.center(), ui.painter(), verdict_color(v));
    let line = Stroke::new(1.8, Color32::WHITE);
    match v {
        Verdict::Movable => {
            p.circle_filled(c, 7.0, color);
            p.line_segment([c + vec2(-3.2, 0.2), c + vec2(-0.8, 2.8)], line);
            p.line_segment([c + vec2(-0.8, 2.8), c + vec2(3.4, -2.4)], line);
        }
        Verdict::Careful => {
            let points = vec![c + vec2(0.0, -7.0), c + vec2(7.5, 6.5), c + vec2(-7.5, 6.5)];
            p.add(egui::Shape::convex_polygon(points, color, Stroke::NONE));
            p.line_segment([c + vec2(0.0, -2.5), c + vec2(0.0, 2.0)], line);
            p.circle_filled(c + vec2(0.0, 4.4), 1.0, Color32::WHITE);
        }
        Verdict::Fixed => {
            p.rect_filled(rect.shrink(1.0), 3.0, color);
            p.line_segment(
                [c + vec2(-3.5, 0.0), c + vec2(3.5, 0.0)],
                Stroke::new(2.2, line.color),
            );
        }
    }
}

impl SoftwareView {
    /// 软件文件夹只能在同一个磁盘内移动，所以默认放在它们所在最多的那个磁盘。
    fn suggest_dest(&mut self) {
        let mut drives: HashMap<PathBuf, usize> = HashMap::new();
        for it in self.items.iter().filter(|i| can_move(i)) {
            if let Some(root) = it.path.as_deref().and_then(|p| p.ancestors().last()) {
                *drives.entry(root.to_owned()).or_default() +=
                    if it.kind == Kind::Portable { 100 } else { 1 };
            }
        }
        if let Some((root, _)) = drives.into_iter().max_by_key(|(p, n)| (*n, p.clone())) {
            self.dest = root.join("软件").to_string_lossy().into_owned();
        }
    }

    fn start(&self, ui: &Ui, env: &Env<'_>) {
        let mut s = self.survey.lock();
        if s.running {
            return;
        }
        s.running = true;
        let (slot, shared, ctx) = (self.survey.clone(), env.shared.clone(), ui.ctx().clone());
        let load_icons = self.uninstall.icons.loader(ctx.clone());
        std::thread::spawn(move || {
            let system = platform::environment();
            let items = Arc::new(software::survey(&shared.index.read(), &system));
            *slot.lock() = Survey {
                running: false,
                items: Some(items.clone()),
            };
            ctx.request_repaint();
            let icons = items.iter().filter_map(|i| i.app.as_ref()?.icon.clone());
            load_icons(icons.collect());
        });
    }

    /// 切到“开机启动”。
    pub fn show_startup(&mut self) {
        self.mode = Mode::Startup;
    }

    pub fn on_startup(&self) -> bool {
        self.mode == Mode::Startup
    }

    pub fn show(&mut self, ui: &mut Ui, env: &mut Env<'_>) -> Option<Plan> {
        let ready = env.shared.status.lock().phase == Phase::Ready;
        let (running, items) = {
            let s = self.survey.lock();
            (s.running, s.items.clone())
        };
        match items {
            Some(list) if !Arc::ptr_eq(&list, &self.items) => {
                let known: HashSet<_> = list.iter().filter_map(|i| i.path.clone()).collect();
                self.checked.retain(|p| known.contains(p));
                self.focus = None;
                self.items = list;
                if self.dest.is_empty() {
                    self.suggest_dest();
                }
            }
            None if ready && !running => self.start(ui, env),
            _ => {}
        }
        if self.mode == Mode::Startup && !self.uninstall.busy() {
            self.startup.ensure(ui.ctx());
            self.filters(ui, env, running);
            ui.add_space(4.0);
            self.startup.show(ui, env);
            return None;
        }
        if self.survey.lock().items.is_none() {
            empty_state(
                ui,
                if ready {
                    "正在盘点软件"
                } else {
                    "等待索引完成"
                },
                "会检查安装记录、系统服务、开机启动项和快捷方式",
            );
            return None;
        }

        if self.uninstall.busy() {
            if self.uninstall.show_flow(ui, env) {
                self.invalidate();
            }
            return None;
        }
        self.filters(ui, env, running);
        ui.add_space(4.0);
        if self.mode == Mode::Uninstall {
            self.uninstall.show_list(ui, env, &self.items);
            return None;
        }
        let shown: Vec<usize> = (0..self.items.len()).filter(|&i| self.visible(i)).collect();
        let mut plan = None;
        egui::Panel::bottom("software-actions")
            .frame(egui::Frame::NONE.inner_margin(egui::Margin::symmetric(0, 8)))
            .show(ui, |ui| {
                self.detail(ui);
                plan = self.action_bar(ui, env, &shown);
            });
        if shown.is_empty() {
            empty_state(ui, "没有符合条件的软件", "换一个筛选条件试试");
        } else {
            self.table(ui, env, &shown);
        }
        plan
    }

    fn visible(&self, i: usize) -> bool {
        let it = &self.items[i];
        self.verdict.is_none_or(|v| v == it.advice.verdict)
            && self.kind.is_none_or(|k| k == it.kind)
            && (self.filter.is_empty()
                || it.name.to_lowercase().contains(&self.filter.to_lowercase()))
    }

    fn filters(&mut self, ui: &mut Ui, env: &mut Env<'_>, running: bool) {
        ui.horizontal_wrapped(|ui| {
            for (mode, label) in [
                (Mode::Uninstall, "卸载"),
                (Mode::Startup, "开机启动"),
                (Mode::Move, "移动和归拢"),
            ] {
                let on = self.mode == mode;
                if ui.selectable_label(on, theme::title(label, 14.0)).clicked() {
                    self.mode = mode;
                }
            }
            ui.separator();
            match self.mode {
                Mode::Uninstall => self.uninstall.filters(ui, env, &self.items),
                Mode::Startup => return self.startup.filters(ui),
                Mode::Move => self.move_filters(ui),
            }
            if running {
                ui.add(Spinner::new().size(16.0));
            } else if ui.button("重新盘点").clicked() {
                self.start(ui, env);
            }
        });
    }

    fn move_filters(&mut self, ui: &mut Ui) {
        ui.spacing_mut().item_spacing.x = 4.0;
        let count = |f: &dyn Fn(&Item) -> bool| self.items.iter().filter(|i| f(i)).count();
        let total = format!("全部 {}", self.items.len());
        let all = self.verdict.is_none() && self.kind.is_none();
        if chip(ui, all, &total, None).clicked() {
            (self.verdict, self.kind) = (None, None);
        }
        for v in [Verdict::Movable, Verdict::Careful, Verdict::Fixed] {
            let label = format!("{} {}", v.label(), count(&|i| i.advice.verdict == v));
            let on = self.verdict == Some(v);
            if chip(ui, on, &label, Some(verdict_color(v))).clicked() {
                self.verdict = if on { None } else { Some(v) };
            }
        }
        ui.add_space(10.0);
        for k in [
            Kind::Installed,
            Kind::Store,
            Kind::Portable,
            Kind::Installer,
            Kind::SingleFile,
        ] {
            let n = count(&|i| i.kind == k);
            if k == Kind::Store && n == 0 {
                continue;
            }
            let on = self.kind == Some(k);
            if chip(ui, on, &format!("{} {n}", k.label()), None).clicked() {
                self.kind = if on { None } else { Some(k) };
            }
        }
        ui.add_space(10.0);
        ui.add(
            TextEdit::singleline(&mut self.filter)
                .hint_text("筛选名称")
                .desired_width(120.0),
        );
    }

    fn table(&mut self, ui: &mut Ui, env: &mut Env<'_>, shown: &[usize]) {
        let items = self.items.clone();
        let width = ui.available_width();
        TableBuilder::new(ui)
            .id_salt(theme::table_id("move-table", width))
            .striped(true)
            .resizable(true)
            .sense(Sense::click())
            .cell_layout(Layout::left_to_right(Align::Center))
            .column(Column::exact(26.0))
            .column(Column::initial(width * 0.21).at_least(100.0).clip(true))
            .column(Column::initial(84.0).at_least(60.0).clip(true))
            .column(Column::initial(96.0).at_least(80.0).clip(true))
            .column(Column::initial(width * 0.25).at_least(100.0).clip(true))
            .column(Column::initial(80.0).at_least(60.0).clip(true))
            .column(Column::remainder().at_least(100.0).clip(true))
            .auto_shrink(false)
            .header(28.0, |mut h| {
                for t in ["", "名称", "种类", "能否移动", "原因", "大小", "位置"] {
                    h.col(|ui| {
                        ui.label(theme::title(t, 13.0));
                    });
                }
            })
            .body(|body| {
                body.rows(26.0, shown.len(), |mut row| {
                    let i = shown[row.index()];
                    let it = &items[i];
                    row.set_selected(self.focus == Some(i));
                    row.col(|ui| {
                        let Some(p) = &it.path else { return };
                        if can_move(it) {
                            let mut on = self.checked.contains(p);
                            if ui.checkbox(&mut on, "").changed() {
                                if on {
                                    self.checked.insert(p.clone());
                                } else {
                                    self.checked.remove(p);
                                }
                            }
                        }
                    });
                    let text = |ui: &mut Ui, t: RichText| {
                        ui.add(Label::new(t).truncate().selectable(false));
                    };
                    row.col(|ui| text(ui, RichText::new(&it.name)));
                    row.col(|ui| text(ui, RichText::new(it.kind.label()).weak()));
                    row.col(|ui| {
                        ui.spacing_mut().item_spacing.x = 5.0;
                        verdict_icon(ui, it.advice.verdict);
                        ui.label(it.advice.verdict.label());
                    });
                    row.col(|ui| text(ui, RichText::new(&it.advice.reason)));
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
                        self.focus = Some(i);
                    }
                    r.context_menu(|ui| {
                        let Some(p) = &it.path else {
                            ui.weak("没有记录安装位置");
                            return;
                        };
                        if ui.button("在资源管理器中显示").clicked() {
                            env.actions.push(Action::Reveal(p.clone()));
                            ui.close();
                        }
                        if it.kind == Kind::Portable && ui.button("查看空间占用").clicked() {
                            env.actions.push(Action::ShowSpace(p.clone()));
                            ui.close();
                        }
                        if ui.button("复制路径").clicked() {
                            env.actions.push(Action::CopyPaths(vec![p.clone()]));
                            ui.close();
                        }
                    });
                });
            });
    }

    fn detail(&self, ui: &mut Ui) {
        let Some(it) = self.focus.and_then(|i| self.items.get(i)) else {
            ui.weak("点选一个软件，查看能不能移动以及建议的做法。");
            return;
        };
        ui.horizontal_wrapped(|ui| {
            verdict_icon(ui, it.advice.verdict);
            ui.strong(format!("{}　{}", it.name, it.advice.verdict.label()));
            ui.label(format!("{}。{}", it.advice.reason, it.advice.tip));
            if !it.detail.is_empty() {
                ui.weak(&it.detail);
            }
        });
    }

    fn action_bar(&mut self, ui: &mut Ui, env: &mut Env<'_>, shown: &[usize]) -> Option<Plan> {
        let mut plan = None;
        ui.horizontal(|ui| {
            ui.set_min_height(36.0);
            let movable: Vec<PathBuf> = shown
                .iter()
                .map(|&i| &self.items[i])
                .filter(|i| i.advice.verdict == Verdict::Movable && can_move(i))
                .filter_map(|i| i.path.clone())
                .collect();
            if self.checked.is_empty() {
                if ui
                    .add_enabled(!movable.is_empty(), Button::new("勾选列表中可以移动的"))
                    .clicked()
                {
                    self.checked.extend(movable);
                }
            } else if ui.button("取消勾选").clicked() {
                self.checked.clear();
            }
            ui.label("收进文件夹");
            ui.add(TextEdit::singleline(&mut self.dest).desired_width(280.0));
            if cfg!(windows)
                && ui.button("浏览…").clicked()
                && let Some(p) = platform::pick_folder(None)
            {
                self.dest = p.to_string_lossy().into_owned();
            }
            let label = format!("预览整理 {} 项", self.checked.len());
            if theme::primary(ui, !self.checked.is_empty(), &label, 150.0).clicked() {
                let chosen: Vec<Item> = self
                    .items
                    .iter()
                    .filter(|i| i.path.as_ref().is_some_and(|p| self.checked.contains(p)))
                    .cloned()
                    .collect();
                match organize::plan_software(&chosen, &PathBuf::from(self.dest.trim())) {
                    Ok(p) => plan = Some(p),
                    Err(e) => env.actions.push(Action::Error(e.to_string())),
                }
            }
        });
        plan
    }

    pub fn dialog(&mut self, ctx: &egui::Context, elevated: bool, actions: &mut Vec<Action>) {
        self.uninstall.dialog(ctx, elevated, actions);
        self.startup.dialog(ctx);
    }

    pub fn dialog_open(&self) -> bool {
        self.uninstall.dialog_open() || self.startup.dialog_open()
    }

    pub fn finish(&self) {
        self.uninstall.finish();
    }

    /// 移动或卸载之后，列表需要重新盘点。
    pub fn invalidate(&mut self) {
        self.survey.lock().items = None;
        self.checked.clear();
    }
}

fn can_move(it: &Item) -> bool {
    it.path.is_some()
        && !matches!(it.kind, Kind::Installed | Kind::Store)
        && it.advice.verdict != Verdict::Fixed
}
