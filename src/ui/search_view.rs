use super::{Action, Env, empty_state, file_menu, format, theme};
use crate::category::Category;
use crate::engine::Phase;
use crate::index::{Id, Index};
use crate::query::HELP;
use crate::search::{Filter, Request, Results, Searcher, SortBy};
use eframe::egui::{
    self, Align, Button, Color32, Grid, Key, Label, Layout, Modifiers, Popup, RichText, Sense,
    TextEdit, Ui, vec2,
};
use egui_extras::{Column, TableBuilder};
use std::collections::HashSet;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};

/// 表格一次最多显示的行数。再多滚动条也已经没有意义。
const MAX_ROWS: usize = 500_000;
const ROW_HEIGHT: f32 = 24.0;

pub struct SearchView {
    searcher: Searcher,
    request: Request,
    sent: Option<Request>,
    sent_at: Instant,
    /// 上次搜索时索引的状态，用来判断是否需要刷新结果。
    seen: (u64, u64, usize),
    results: Results,
    selected: HashSet<Id>,
    /// 键盘移动的当前行，也是 Shift 选择的起点。
    cursor: Option<usize>,
    scroll_to: Option<usize>,
    want_focus: bool,
}

impl SearchView {
    pub fn new(searcher: Searcher) -> Self {
        SearchView {
            searcher,
            request: Request {
                text: String::new(),
                filter: Filter::All,
                sort: SortBy::Name,
                descending: false,
            },
            sent: None,
            sent_at: Instant::now(),
            seen: (0, 0, 0),
            results: Results::default(),
            selected: HashSet::new(),
            cursor: None,
            scroll_to: None,
            want_focus: true,
        }
    }

    pub fn search_for(&mut self, text: String) {
        self.request.text = text;
        self.want_focus = true;
    }

    pub fn focus(&mut self) {
        self.want_focus = true;
    }

    pub fn status(&self, ui: &mut Ui) {
        let r = &self.results;
        let mut text = format!(
            "{} 项　共 {}　用时 {} 毫秒",
            format::count(r.ids.len()),
            format::size(r.total_size),
            r.elapsed.as_millis()
        );
        if r.ids.len() > MAX_ROWS {
            text.push_str(&format!(
                "　（列表只显示前 {} 项）",
                format::count(MAX_ROWS)
            ));
        }
        if self.selected.len() > 1 {
            text = format!("已选 {} 项　{text}", format::count(self.selected.len()));
        }
        ui.weak(text);
    }

    pub fn show(&mut self, ui: &mut Ui, env: &mut Env<'_>, keys: bool) {
        self.search_box(ui);
        self.refresh(ui, env);
        ui.add_space(4.0);

        let shared = env.shared.clone();
        let ix = shared.index.read();
        if shared.generation.load(Relaxed) != self.results.generation {
            // 索引刚被替换，旧结果的编号已失效，新结果马上就到。
            ui.request_repaint_after(Duration::from_millis(30));
            return;
        }
        if self.results.ids.is_empty() {
            self.nothing(ui, env, &ix);
            return;
        }
        if keys {
            self.keyboard(ui, &ix, env.actions);
        }
        self.table(ui, &ix, env.actions);
    }

    fn search_box(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            let edit = TextEdit::singleline(&mut self.request.text)
                .hint_text("输入文件名，例如：报告 2026　*.pdf　size:>100mb　dm:今天")
                .font(egui::FontId::proportional(16.0))
                .margin(egui::Margin::symmetric(12, 8))
                .desired_width(ui.available_width() - 36.0 - 8.0);
            let r = ui.add(edit);
            if self.want_focus {
                r.request_focus();
                self.want_focus = false;
            }
            // 回车用来打开选中的文件，输入框不应因此失去焦点。
            if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                r.request_focus();
            }
            if r.has_focus() && ui.input(|i| i.key_pressed(Key::Escape)) {
                self.request.text.clear();
            }
            let b = ui.add(Button::new(RichText::new("?").size(16.0)).min_size(vec2(36.0, 36.0)));
            Popup::menu(&b).show(|ui| {
                ui.set_min_width(430.0);
                ui.label(theme::title("可以这样搜索", 14.0));
                Grid::new("help")
                    .num_columns(2)
                    .spacing([20.0, 5.0])
                    .show(ui, |ui| {
                        for (example, meaning) in HELP {
                            let r = ui.add(
                                Label::new(RichText::new(*example).monospace())
                                    .sense(Sense::click()),
                            );
                            if r.on_hover_text("点击填入搜索框").clicked() {
                                self.request.text = (*example).to_owned();
                                self.want_focus = true;
                                ui.close();
                            }
                            ui.weak(*meaning);
                            ui.end_row();
                        }
                    });
            });
        });
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let dark = ui.visuals().dark_mode;
            let mut chip = |ui: &mut Ui, f: Filter, label: &str, color: Option<Color32>| {
                let on = self.request.filter == f;
                if chip(ui, on, label, color).clicked() {
                    self.request.filter = f;
                }
            };
            chip(ui, Filter::All, "全部", None);
            chip(ui, Filter::Folders, "文件夹", None);
            for c in Category::ALL {
                chip(
                    ui,
                    Filter::Kind(c),
                    c.label(),
                    Some(theme::category_color(c, dark)),
                );
            }
            if let Some(e) = &self.results.error {
                ui.add_space(8.0);
                ui.colored_label(ui.visuals().warn_fg_color, e);
            }
        });
    }

    /// 输入变化时立即搜索；索引变化时限频刷新。
    fn refresh(&mut self, ui: &Ui, env: &Env<'_>) {
        let shared = env.shared;
        let latest = self.searcher.results();
        if latest.serial != self.results.serial {
            if latest.generation != self.results.generation {
                self.selected.clear();
            }
            self.cursor = self.cursor.filter(|&c| c < latest.ids.len());
        }
        self.results = latest;

        let seen = (
            shared.generation.load(Relaxed),
            shared.revision.load(Relaxed),
            shared.index.read().len(),
        );
        let edited = self.sent.as_ref() != Some(&self.request);
        let replaced = seen.0 != self.seen.0;
        let changed = seen != self.seen;
        let interval = Duration::from_millis(1200);
        if edited || replaced || (changed && self.sent_at.elapsed() > interval) {
            if edited {
                self.selected.clear();
                self.cursor = None;
                self.scroll_to = Some(0);
            }
            self.searcher.submit(self.request.clone());
            self.sent = Some(self.request.clone());
            self.sent_at = Instant::now();
            self.seen = seen;
        } else if changed {
            ui.request_repaint_after(interval);
        }
    }

    fn nothing(&self, ui: &mut Ui, env: &Env<'_>, ix: &Index) {
        let scanning = env.shared.status.lock().phase != Phase::Ready;
        if ix.is_empty() && !scanning {
            empty_state(
                ui,
                "还没有可搜索的内容",
                "在右上角“设置”里选择要索引的磁盘或文件夹",
            );
        } else if scanning {
            empty_state(ui, "正在建立索引", "找到的文件会陆续出现在这里");
        } else {
            empty_state(
                ui,
                "没有找到匹配的文件",
                "试试更短的词，或把上方的分类切回“全部”",
            );
        }
    }

    fn keyboard(&mut self, ui: &Ui, ix: &Index, actions: &mut Vec<Action>) {
        let rows = self.results.ids.len().min(MAX_ROWS);
        let page = (ui.available_height() / ROW_HEIGHT) as isize - 2;
        let typing = ui.ctx().memory(|m| m.focused().is_some());
        let step = ui.input_mut(|i| {
            let mut step = None;
            for (key, by) in [
                (Key::ArrowDown, 1),
                (Key::ArrowUp, -1),
                (Key::PageDown, page.max(1)),
                (Key::PageUp, -page.max(1)),
            ] {
                if i.consume_key(Modifiers::NONE, key) {
                    step = Some(by);
                }
            }
            step
        });
        if let Some(by) = step {
            let next = match self.cursor {
                Some(c) => c.saturating_add_signed(by).min(rows - 1),
                None => 0,
            };
            self.cursor = Some(next);
            self.selected = HashSet::from([self.results.ids[next]]);
            self.scroll_to = Some(next);
        }
        let (enter, delete, copy) = ui.input(|i| {
            (
                i.key_pressed(Key::Enter),
                i.key_pressed(Key::Delete),
                i.events.iter().any(|e| matches!(e, egui::Event::Copy)),
            )
        });
        if enter && let Some(c) = self.cursor {
            actions.push(Action::Open(ix.path(self.results.ids[c])));
        }
        // 正在输入文字时，删除键和复制键属于输入框。
        if !typing && !self.selected.is_empty() {
            if delete {
                actions.push(Action::Trash(self.paths(ix)));
            }
            if copy {
                actions.push(Action::CopyPaths(self.paths(ix)));
            }
        }
    }

    fn paths(&self, ix: &Index) -> Vec<std::path::PathBuf> {
        self.selected
            .iter()
            .filter(|&&i| ix.alive(i).is_some())
            .map(|&i| ix.path(i))
            .collect()
    }

    fn table(&mut self, ui: &mut Ui, ix: &Index, actions: &mut Vec<Action>) {
        let dark = ui.visuals().dark_mode;
        let ids = self.results.ids.clone();
        let rows = ids.len().min(MAX_ROWS);
        let width = ui.available_width();
        let mut table = TableBuilder::new(ui)
            .id_salt(theme::table_id("search-table", width))
            .striped(true)
            .resizable(true)
            .sense(Sense::click())
            .cell_layout(Layout::left_to_right(Align::Center))
            .column(Column::initial(width * 0.36).at_least(120.0).clip(true))
            .column(Column::remainder().at_least(120.0).clip(true))
            .column(Column::initial(90.0).at_least(60.0).clip(true))
            .column(Column::initial(135.0).at_least(60.0).clip(true))
            .auto_shrink(false);
        if let Some(row) = self.scroll_to.take() {
            table = table.scroll_to_row(row, None).animate_scrolling(false);
        }
        let table = table.header(28.0, |mut header| {
            for (by, label) in [
                (SortBy::Name, "名称"),
                (SortBy::Path, "所在文件夹"),
                (SortBy::Size, "大小"),
                (SortBy::Modified, "修改时间"),
            ] {
                header.col(|ui| {
                    let arrow = match (self.request.sort == by, self.request.descending) {
                        (false, _) => "",
                        (true, false) => " ↑",
                        (true, true) => " ↓",
                    };
                    let text = theme::title(format!("{label}{arrow}"), 13.0);
                    if ui.add(Button::new(text).frame(false)).clicked() {
                        if self.request.sort == by {
                            self.request.descending = !self.request.descending;
                        } else {
                            self.request.sort = by;
                            // 看大小和时间时，通常想先看最大和最新的。
                            self.request.descending = matches!(by, SortBy::Size | SortBy::Modified);
                        }
                        ui.request_repaint();
                    }
                });
            }
        });
        table.body(|body| {
            body.rows(ROW_HEIGHT, rows, |mut row| {
                let i = row.index();
                let id = ids[i];
                let e = ix.get(id);
                let gone = e.is_deleted();
                row.set_selected(self.selected.contains(&id));
                row.col(|ui| {
                    let (r, _) = ui.allocate_exact_size(vec2(12.0, 12.0), Sense::hover());
                    if e.is_dir() {
                        folder_glyph(ui, r);
                    } else {
                        let c = theme::category_color(e.category(), dark);
                        ui.painter().rect_filled(r.shrink(1.0), 3.0, c);
                    }
                    let mut text = RichText::new(ix.name(id));
                    if gone {
                        text = text.strikethrough().weak();
                    }
                    ui.add(Label::new(text).truncate().selectable(false));
                });
                row.col(|ui| {
                    ui.add(
                        Label::new(RichText::new(ix.dir_string(id)).weak())
                            .truncate()
                            .selectable(false),
                    );
                });
                row.col(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.add_space(6.0);
                        ui.label(format::size(e.size));
                    });
                });
                row.col(|ui| {
                    ui.weak(format::time(e.mtime));
                });
                let r = row.response();
                if r.clicked() {
                    let m = r.ctx.input(|i| i.modifiers);
                    self.click(i, &ids, m);
                }
                if r.double_clicked() && !gone {
                    actions.push(Action::Open(ix.path(id)));
                }
                if r.secondary_clicked() && !self.selected.contains(&id) {
                    self.click(i, &ids, Modifiers::NONE);
                }
                r.context_menu(|ui| {
                    let mut chosen: Vec<Id> = self.selected.iter().copied().collect();
                    chosen.sort_unstable();
                    file_menu(ui, ix, &chosen, actions);
                });
            });
        });
    }

    fn click(&mut self, row: usize, ids: &[Id], m: Modifiers) {
        match self.cursor {
            Some(from) if m.shift => {
                let (a, b) = (from.min(row), from.max(row));
                self.selected = ids[a..=b].iter().copied().collect();
                return;
            }
            _ if m.command => {
                if !self.selected.remove(&ids[row]) {
                    self.selected.insert(ids[row]);
                }
            }
            _ => self.selected = HashSet::from([ids[row]]),
        }
        self.cursor = Some(row);
    }
}

fn folder_glyph(ui: &Ui, r: egui::Rect) {
    let color = ui.visuals().weak_text_color();
    let body = egui::Rect::from_min_max(r.min + vec2(0.0, 3.0), r.max - vec2(0.0, 1.0));
    let tab = egui::Rect::from_min_size(r.min + vec2(0.0, 1.0), vec2(6.0, 4.0));
    ui.painter().rect_filled(tab, 1.0, color);
    ui.painter().rect_filled(body, 1.5, color);
}

/// 可切换的小标签，前面可带一个色块。
pub fn chip(ui: &mut Ui, on: bool, label: &str, color: Option<Color32>) -> egui::Response {
    let font = egui::FontId::proportional(13.0);
    let v = ui.visuals();
    let (text, fill) = if on {
        (v.strong_text_color(), v.selection.bg_fill)
    } else {
        (v.text_color(), v.widgets.inactive.weak_bg_fill)
    };
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, text);
    let dot = if color.is_some() { 15.0 } else { 0.0 };
    let (rect, r) =
        ui.allocate_exact_size(vec2(galley.size().x + dot + 20.0, 26.0), Sense::click());
    r.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, on, label));
    let fill = if r.hovered() && !on {
        ui.visuals().widgets.hovered.weak_bg_fill
    } else {
        fill
    };
    ui.painter().rect_filled(rect, 13.0, fill);
    if let Some(c) = color {
        let at = egui::Rect::from_center_size(
            egui::pos2(rect.left() + 15.0, rect.center().y),
            vec2(9.0, 9.0),
        );
        ui.painter().rect_filled(at, 2.5, c);
    }
    let at = egui::pos2(
        rect.left() + 10.0 + dot,
        rect.center().y - galley.size().y / 2.0,
    );
    ui.painter().galley(at, galley, text);
    r
}
