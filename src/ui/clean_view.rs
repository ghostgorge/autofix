use super::task::Task;
use super::{Action, Env, disclosure, elided, format, theme};
use crate::chat;
use crate::clean::{self, Context, DUPLICATES, Group, Item, Outcome, Way};
use crate::config;
use crate::engine::Phase;
use crate::overview::{self, Overview};
use crate::platform;
use eframe::egui::{
    self, Align, Button, Checkbox, Label, Layout, RichText, ScrollArea, Sense, Ui, pos2, vec2,
};
use std::collections::HashSet;
use std::path::PathBuf;

/// 更小的重复文件清理了也腾不出多少空间，却要花很多时间读取。
const TWIN_MIN: u64 = 100 << 10;

enum Done {
    Scanned(Vec<Item>, Overview),
    Twins(Option<Item>),
    Cleaned(Outcome),
}

#[derive(Clone, Copy)]
enum Row {
    Group(Group),
    Item(usize),
    /// 还没有查找过重复文件。
    FindTwins,
    /// 一组重复文件的开头：(项目, 第一个文件, 个数)
    Twins(usize, usize, usize),
    File(usize, usize),
}

/// 每个项目的统计，勾选变化后才重新计算，文件很多时也不会卡。
#[derive(Clone, Copy, Default)]
struct Stat {
    total: (u64, u64),
    chosen: (u64, u64),
    state: Option<bool>,
}

pub struct CleanView {
    ctx: egui::Context,
    items: Vec<Item>,
    stats: Vec<Stat>,
    pub overview: Option<Overview>,
    task: Option<Task<Done>>,
    open: HashSet<&'static str>,
    confirm: bool,
    result: Option<(String, Vec<(PathBuf, String)>)>,
}

fn log_file() -> PathBuf {
    config::data_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("clean.jsonl")
}

fn describe(o: &Outcome) -> String {
    let mut parts = Vec::new();
    let n = |n: u64| format::count(n as usize);
    if o.deleted > 0 {
        parts.push(format!("释放了 {}", format::size(o.deleted_bytes)));
    }
    if o.trashed > 0 {
        parts.push(format!(
            "{} 个文件（{}）移到了回收站，清空回收站后才会腾出空间",
            n(o.trashed),
            format::size(o.trashed_bytes)
        ));
    }
    if parts.is_empty() {
        parts.push("没有清理任何文件".into());
    }
    if o.busy > 0 {
        parts.push(format!("{} 个正在使用或没有权限，已跳过", n(o.busy)));
    }
    if o.changed > 0 {
        parts.push(format!("{} 个在扫描之后有变化，没有动", n(o.changed)));
    }
    if !o.failed.is_empty() {
        parts.push(format!("{} 个没有成功", o.failed.len()));
    }
    if o.cancelled {
        parts.push("你中途取消了，其余保持原样".into());
    }
    parts.join("。")
}

impl CleanView {
    pub fn new(ctx: egui::Context) -> Self {
        CleanView {
            ctx,
            items: Vec::new(),
            stats: Vec::new(),
            overview: None,
            task: None,
            open: HashSet::new(),
            confirm: false,
            result: None,
        }
    }

    pub fn busy(&self) -> bool {
        self.task.is_some()
    }

    pub fn finish(&self) {
        if let Some(t) = &self.task {
            t.finish();
        }
    }

    pub fn dialog_open(&self) -> bool {
        self.confirm
    }

    fn recount(&mut self) {
        self.stats = self
            .items
            .iter()
            .map(|i| Stat {
                total: i.total(),
                chosen: i.chosen(),
                state: i.state(),
            })
            .collect();
    }

    pub fn scan(&mut self, env: &Env<'_>) {
        let (shared, keep) = (env.shared.clone(), env.config.keep.clone());
        self.task = Some(Task::spawn(
            &self.ctx,
            "正在检查可以清理的内容",
            0,
            move |p| {
                let ctx = Context::current(keep);
                let system = platform::environment();
                let items = clean::scan(&ctx, &shared.index, &system, p);
                let ix = shared.index.read();
                let folders = platform::common_folders()
                    .into_iter()
                    .take(2)
                    .collect::<Vec<_>>();
                Done::Scanned(
                    items,
                    overview::survey(&ix, &chat::all_bases(&ix), &folders),
                )
            },
        ));
    }

    pub fn find_twins(&mut self, env: &Env<'_>) {
        if self.busy() {
            return;
        }
        let (shared, keep) = (env.shared.clone(), env.config.keep.clone());
        self.task = Some(Task::spawn(
            &self.ctx,
            "正在逐个比较文件内容",
            0,
            move |p| {
                let ctx = Context::current(keep);
                let system = platform::environment();
                let item = clean::duplicates(&ctx, &shared.index, &system, TWIN_MIN, p);
                let cancelled = p.cancel.load(std::sync::atomic::Ordering::Relaxed);
                Done::Twins((!cancelled).then_some(item))
            },
        ));
    }

    /// 每一帧都调用，不管当前显示哪个页面。返回 true 表示磁盘上的文件有变动。
    pub fn poll(&mut self, env: &mut Env<'_>) -> bool {
        let ready = env.shared.status.lock().phase == Phase::Ready;
        if ready && self.overview.is_none() && self.task.is_none() {
            self.scan(env);
        }
        let Some(done) = Task::take(&mut self.task) else {
            return false;
        };
        let mut changed = false;
        match done {
            Some(Done::Scanned(mut items, overview)) => {
                // 查找重复文件很慢，结果保留到下次重新查找。
                items.extend(self.items.drain(..).filter(|i| i.id == DUPLICATES));
                self.items = items;
                self.overview = Some(overview);
            }
            Some(Done::Twins(Some(item))) => {
                self.items.retain(|i| i.id != DUPLICATES);
                self.items.push(item);
                self.open.insert(DUPLICATES);
            }
            Some(Done::Twins(None)) => {}
            Some(Done::Cleaned(outcome)) => {
                self.result = Some((describe(&outcome), outcome.failed));
                self.items.clear();
                self.scan(env);
                changed = true;
            }
            None => {
                self.overview.get_or_insert_default();
                env.actions
                    .push(Action::Error("内部错误，操作没有完成".into()));
            }
        }
        self.recount();
        changed
    }

    /// 可以放心清理的 (项数, 字节数)。
    pub fn safe(&self) -> (u64, u64) {
        let safe = self.items.iter().zip(&self.stats);
        safe.filter(|(i, _)| i.safe && i.blocked.is_none())
            .fold((0, 0), |(n, b), (_, s)| (n + s.total.0, b + s.total.1))
    }

    /// 缺少管理员权限而没有扫描的项目。
    pub fn needs_admin(&self) -> bool {
        self.items.iter().any(|i| i.admin && i.blocked.is_some())
    }

    pub fn sum(&self, ids: &[&str]) -> (u64, u64) {
        let all = self.items.iter().zip(&self.stats);
        all.filter(|(i, _)| ids.contains(&i.id))
            .fold((0, 0), |(n, b), (_, s)| (n + s.total.0, b + s.total.1))
    }

    /// 重复文件里多余的 (个数, 字节数)；还没有查找过时为空。
    pub fn twins(&self) -> Option<(u64, u64)> {
        let item = self.items.iter().find(|i| i.id == DUPLICATES)?;
        let extra = item.found.windows(2).filter(|w| w[0].tag == w[1].tag);
        Some(extra.fold((0, 0), |(n, b), w| (n + 1, b + w[1].size)))
    }

    /// 首页的一键清理：只勾选可以放心清理的，然后请用户确认。
    pub fn clean_safe(&mut self) {
        for i in &mut self.items {
            i.set(i.safe);
        }
        self.recount();
        self.confirm = true;
    }

    pub fn show_items(&mut self, ids: &[&'static str]) {
        self.open.extend(ids);
    }

    fn rows(&self) -> Vec<Row> {
        let mut rows = Vec::new();
        for g in [
            Group::System,
            Group::App,
            Group::Chat,
            Group::Personal,
            Group::Tools,
        ] {
            let start = rows.len();
            for (i, item) in self.items.iter().enumerate().filter(|(_, i)| i.group == g) {
                if item.id == DUPLICATES && item.found.is_empty() {
                    continue;
                }
                rows.push(Row::Item(i));
                if !self.open.contains(item.id) {
                    continue;
                }
                let mut k = 0;
                while k < item.found.len() {
                    if item.id == DUPLICATES {
                        let tag = item.found[k].tag;
                        let n = item.found[k..].iter().take_while(|f| f.tag == tag).count();
                        rows.push(Row::Twins(i, k, n));
                        rows.extend((k..k + n).map(|k| Row::File(i, k)));
                        k += n;
                    } else {
                        // 文件夹是跟着里面的文件一起处理的，不单独列出。
                        if !(item.found[k].dir && item.way == Way::Delete) {
                            rows.push(Row::File(i, k));
                        }
                        k += 1;
                    }
                }
            }
            if g == Group::Personal && self.overview.is_some() {
                rows.push(Row::FindTwins);
            }
            if rows.len() > start {
                rows.insert(start, Row::Group(g));
            }
        }
        rows
    }

    pub fn show(&mut self, ui: &mut Ui, env: &mut Env<'_>) {
        if let Some(t) = &self.task {
            t.show(ui);
            return;
        }
        if self.overview.is_none() {
            super::empty_state(ui, "等待索引完成", "完成后会自动检查可以清理的内容");
            return;
        }
        if let Some((text, failed)) = &self.result {
            ui.label(RichText::new(text).size(16.0));
            for (p, why) in failed.iter().take(5) {
                ui.add(
                    Label::new(RichText::new(format!("{why}　{}", p.display())).weak()).truncate(),
                );
            }
            ui.add_space(6.0);
        }
        if self.needs_admin() {
            ui.horizontal(|ui| {
                ui.colored_label(
                    ui.visuals().warn_fg_color,
                    "现在是普通权限，系统目录里的垃圾清理不了。",
                );
                if platform::can_elevate() && ui.button("获取管理员权限").clicked() {
                    env.actions.push(Action::Elevate);
                }
            });
        }
        let (count, bytes) = self
            .stats
            .iter()
            .fold((0, 0), |(n, b), s| (n + s.chosen.0, b + s.chosen.1));
        egui::Panel::bottom("clean-run")
            .frame(egui::Frame::NONE.inner_margin(egui::Margin::symmetric(0, 8)))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let label = match (count, bytes) {
                        (0, _) => "清理选中的内容".into(),
                        (n, 0) => format!("清理选中的 {} 项", format::count(n as usize)),
                        _ => format!("清理选中的 {}", format::size(bytes)),
                    };
                    if theme::primary(ui, count > 0, &label, 220.0).clicked() {
                        self.confirm = true;
                    }
                    if ui.button("恢复推荐的勾选").clicked() {
                        self.items.iter_mut().for_each(|i| i.set(i.safe));
                        self.recount();
                    }
                    if ui.button("重新检查").clicked() {
                        self.result = None;
                        self.scan(env);
                    }
                    if cfg!(windows)
                        && ui
                            .button("Windows 存储设置")
                            .on_hover_text("旧的系统文件、更新备份等由 Windows 自己清理更稳妥")
                            .clicked()
                    {
                        env.actions
                            .push(Action::Open("ms-settings:storagesense".into()));
                    }
                });
            });

        let rows = self.rows();
        let height = 30.0;
        let area = ScrollArea::vertical().id_salt("clean").auto_shrink(false);
        area.show_rows(ui, height, rows.len(), |ui, range| {
            for &row in &rows[range] {
                let size = vec2(ui.available_width() - 8.0, height);
                let (rect, r) = ui.allocate_exact_size(size, Sense::click());
                if r.hovered() && !matches!(row, Row::Group(_)) {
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
                    Row::Group(g) => {
                        child.label(theme::title(g.label(), 15.0));
                    }
                    Row::Item(i) => self.item_row(&mut child, i, &r, env),
                    Row::FindTwins => self.twins_row(&mut child, env),
                    Row::Twins(i, k, n) => {
                        let f = &self.items[i].found[k];
                        child.add_space(44.0);
                        child.weak(format!("{n} 份相同，每份 {}", format::size(f.size)));
                    }
                    Row::File(i, k) => self.file_row(&mut child, i, k, &r, env),
                }
            }
        });
    }

    fn item_row(&mut self, ui: &mut Ui, i: usize, r: &egui::Response, env: &mut Env<'_>) {
        // 重复文件显示能省出多少，保留的那一份不算。
        let extra = self.twins().filter(|_| self.items[i].id == DUPLICATES);
        let (item, stat) = (&mut self.items[i], self.stats[i]);
        let mut changed = false;
        if item.found.is_empty() {
            ui.add_space(22.0);
        } else {
            disclosure(ui, self.open.contains(item.id));
        }
        let official = matches!(item.way, Way::Official(_));
        ui.add_enabled_ui(item.blocked.is_none() && !official, |ui| {
            let mut on = stat.state == Some(true) && item.blocked.is_none();
            let part = stat.state.is_none();
            if ui
                .add(Checkbox::without_text(&mut on).indeterminate(part))
                .changed()
            {
                item.set(on);
                changed = true;
            }
        });
        ui.label(theme::title(&item.name, 14.0));
        if let Way::Official(page) = item.way
            && ui.button("去设置里清理").clicked()
        {
            env.actions.push(Action::Open(page.into()));
        }
        let v = ui.visuals();
        let (weak, warn) = (v.weak_text_color(), v.warn_fg_color);
        let total = match extra.unwrap_or(stat.total) {
            (0, 0) => String::new(),
            (n, _) if item.way == Way::RemoveDir => format!("{} 个", format::count(n as usize)),
            (_, b) => format::size(b),
        };
        let size = elided(ui, &total, 14.0, ui.visuals().text_color(), 100.0);
        let (left, right, mid) = (
            ui.cursor().left(),
            ui.max_rect().right(),
            ui.max_rect().center().y,
        );
        let size_x = right - size.size().x;
        ui.painter()
            .galley(pos2(size_x, mid - size.size().y / 2.0), size, weak);
        let (note, color) = match &item.blocked {
            Some(b) => (b.as_str(), warn),
            None => (item.note.as_str(), weak),
        };
        if size_x - 16.0 > left {
            let g = elided(ui, note, 13.0, color, size_x - 16.0 - left);
            ui.painter()
                .galley(pos2(left, mid - g.size().y / 2.0), g, color);
        }
        r.clone().on_hover_ui(|ui| {
            ui.set_max_width(420.0);
            ui.label(&item.note);
            if let Some(b) = &item.blocked {
                ui.colored_label(warn, b);
            }
            ui.weak(match item.way {
                Way::Delete => "直接删除，软件需要时会重新生成",
                Way::Trash => "移到回收站，可以还原",
                Way::RemoveDir => "删除空文件夹，里面有任何文件都会保留",
                Way::EmptyRecycleBin => "清空后不能还原",
                Way::Official(_) => "请使用 Windows 自带的清理功能",
            });
        });
        if r.clicked() && !item.found.is_empty() && !self.open.remove(item.id) {
            self.open.insert(item.id);
        }
        if changed {
            self.recount();
        }
    }

    fn twins_row(&mut self, ui: &mut Ui, env: &mut Env<'_>) {
        ui.add_space(22.0);
        let found = self.items.iter().find(|i| i.id == DUPLICATES);
        let (button, text) = match found {
            None => (
                "查找重复文件",
                "比较文件内容，只看 100 KB 以上的。文件多时需要几分钟。",
            ),
            Some(i) if i.found.is_empty() => ("重新查找重复文件", "没有发现重复文件。"),
            Some(_) => ("重新查找重复文件", ""),
        };
        if ui.button(button).clicked() {
            self.find_twins(env);
        }
        ui.weak(text);
    }

    fn file_row(&mut self, ui: &mut Ui, i: usize, k: usize, r: &egui::Response, env: &mut Env<'_>) {
        let item = &mut self.items[i];
        let (blocked, twins) = (item.blocked.is_some(), item.id == DUPLICATES);
        let f = &mut item.found[k];
        ui.add_space(44.0);
        let mut changed = false;
        ui.add_enabled_ui(!blocked, |ui| {
            changed = ui.add(Checkbox::without_text(&mut f.on)).changed();
        });
        let v = ui.visuals();
        let (text, weak) = (v.text_color(), v.weak_text_color());
        let shown = if f.dir {
            String::new()
        } else {
            format::size(f.size)
        };
        let size = elided(ui, &shown, 12.0, weak, 90.0);
        let (right, mid) = (ui.max_rect().right(), ui.max_rect().center().y);
        let size_x = right - size.size().x;
        ui.painter()
            .galley(pos2(size_x, mid - size.size().y / 2.0), size, weak);
        let left = ui.cursor().left();
        let name = f
            .path
            .file_name()
            .unwrap_or(f.path.as_os_str())
            .to_string_lossy();
        let room = size_x - 16.0 - left;
        if room > 60.0 {
            let g = elided(ui, &name, 13.0, text, room * 0.5);
            let next = left + g.size().x + 12.0;
            ui.painter()
                .galley(pos2(left, mid - g.size().y / 2.0), g, text);
            let dir = f.path.parent().unwrap_or(&f.path).to_string_lossy();
            let g = elided(ui, &dir, 12.0, weak, (size_x - 16.0 - next).max(20.0));
            ui.painter()
                .galley(pos2(next, mid - g.size().y / 2.0), g, weak);
        }
        let path = f.path.clone();
        r.clone().on_hover_text(path.to_string_lossy());
        if r.double_clicked() {
            env.actions.push(Action::Reveal(path.clone()));
        }
        let mut keep = false;
        r.context_menu(|ui| {
            if ui.button("打开").clicked() {
                env.actions.push(Action::Open(path.clone()));
                ui.close();
            }
            if ui.button("在资源管理器中显示").clicked() {
                env.actions.push(Action::Reveal(path.clone()));
                ui.close();
            }
            if ui.button("始终保留，以后不再列出").clicked() {
                keep = true;
                ui.close();
            }
        });
        if twins && changed {
            // 每组至少留一份：最后一份不让勾选。
            let tag = item.found[k].tag;
            if item.found.iter().filter(|f| f.tag == tag).all(|f| f.on) {
                item.found[k].on = false;
                env.actions.push(Action::Toast("每组至少要保留一份".into()));
            }
        }
        if keep {
            item.found.retain(|f| !platform::is_within(&f.path, &path));
            env.config.keep.push(path);
            env.actions.push(Action::SaveConfig);
        }
        if changed || keep {
            self.recount();
        }
    }

    pub fn confirm_dialog(&mut self, ctx: &egui::Context) {
        if !self.confirm {
            return;
        }
        let sum = |way: Way| {
            let all = self
                .items
                .iter()
                .zip(&self.stats)
                .filter(|(i, _)| i.way == way);
            all.fold((0, 0), |(n, b), (_, s)| (n + s.chosen.0, b + s.chosen.1))
        };
        let n = |n: u64| format::count(n as usize);
        let mut lines = Vec::new();
        for (way, text) in [
            (Way::Delete, "个缓存和临时文件直接删除"),
            (Way::RemoveDir, "个空文件夹直接删除"),
            (Way::Trash, "个个人文件移到回收站，可以还原"),
            (Way::EmptyRecycleBin, "项从回收站彻底清除，不能还原"),
        ] {
            let (count, bytes) = sum(way);
            if count > 0 {
                let size = if bytes > 0 {
                    format!("（{}）", format::size(bytes))
                } else {
                    String::new()
                };
                lines.push(format!("{} {text}{size}", n(count)));
            }
        }
        let (mut yes, mut close) = (false, false);
        let response = theme::dialog(ctx, "clean-confirm").show(ctx, |ui| {
            ui.set_max_width(460.0);
            if lines.is_empty() {
                ui.label(theme::title("没有可以放心清理的内容", 17.0));
            } else {
                ui.label(theme::title("开始清理？", 17.0));
            }
            for l in &lines {
                ui.label(l);
            }
            ui.weak("正在使用的文件会自动跳过。");
            ui.add_space(8.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if !lines.is_empty() {
                    yes = theme::primary(ui, true, "清理", 96.0).clicked();
                }
                close = ui.add(Button::new("取消")).clicked();
            });
        });
        if yes {
            self.confirm = false;
            self.result = None;
            let mut items = std::mem::take(&mut self.items);
            let total = self.stats.iter().map(|s| s.chosen.0 as usize).sum();
            self.stats.clear();
            self.task = Some(Task::spawn(&self.ctx, "正在清理", total, move |p| {
                clean::recheck(&mut items, &platform::running());
                let out = clean::execute(&items, p);
                let _ = clean::record(&log_file(), &items, &out);
                Done::Cleaned(out)
            }));
        } else if close || response.should_close() {
            self.confirm = false;
        }
    }

    pub fn last_cleaned(&self) -> Option<String> {
        let (time, bytes) = clean::history(&log_file())?;
        Some(format!(
            "上次清理：{}，累计释放 {}",
            time.format("%Y-%m-%d"),
            format::size(bytes)
        ))
    }
}

fn row_key(row: Row) -> (u8, usize, usize) {
    match row {
        Row::Group(g) => (0, g as usize, 0),
        Row::Item(i) => (1, i, 0),
        Row::FindTwins => (2, 0, 0),
        Row::Twins(i, k, _) => (3, i, k),
        Row::File(i, k) => (4, i, k),
    }
}
