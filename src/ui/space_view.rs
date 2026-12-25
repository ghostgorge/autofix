use super::search_view::chip;
use super::{Action, Env, elided, empty_state, file_menu, format, theme};
use crate::category::Category;
use crate::engine::Phase;
use crate::index::{Id, Index, NONE};
use crate::treemap::{self, HEADER, Kind, Rect, Tile};
use eframe::egui::{
    self, Align2, Button, Color32, CornerRadius, FontId, Key, PointerButton, RichText, ScrollArea,
    Sense, Slider, Stroke, StrokeKind, Ui, pos2, vec2,
};
use std::path::PathBuf;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};

#[derive(PartialEq, Clone, Copy)]
struct LayoutKey {
    generation: u64,
    at: Option<Id>,
    size: (i32, i32),
    depth: u8,
}

pub struct SpaceView {
    /// 当前文件夹；`None` 为全部磁盘。用路径记录，重新扫描后仍然有效。
    path: Option<PathBuf>,
    at: Option<Id>,
    resolved_for: u64,
    depth: u8,
    highlight: Option<Category>,
    selected: Option<Id>,
    /// 打开右键菜单时指向的条目。
    menu_for: Option<Id>,
    tiles: Vec<Tile>,
    list: Vec<Id>,
    key: Option<LayoutKey>,
    revision: u64,
    computed: Instant,
}

impl Default for SpaceView {
    fn default() -> Self {
        SpaceView {
            path: None,
            at: None,
            resolved_for: 0,
            depth: 6,
            highlight: None,
            selected: None,
            menu_for: None,
            tiles: Vec::new(),
            list: Vec::new(),
            key: None,
            revision: 0,
            computed: Instant::now(),
        }
    }
}

impl SpaceView {
    pub fn go_to(&mut self, path: Option<PathBuf>) {
        self.path = path;
        self.resolved_for = 0;
        self.selected = None;
    }

    fn enter(&mut self, ix: &Index, id: Option<Id>) {
        self.path = id.map(|i| ix.path(i));
        self.at = id;
        self.selected = None;
    }

    fn up(&mut self, ix: &Index) {
        if let Some(id) = self.at {
            let from = id;
            let parent = ix.get(id).parent;
            let target = if parent == NONE { None } else { Some(parent) };
            // 只有一个磁盘时，“全部”那一层没有意义。
            if target.is_some() || ix.roots().len() > 1 {
                self.enter(ix, target);
                self.selected = Some(from);
            }
        }
    }

    pub fn status(&self, ui: &mut Ui) {
        ui.weak("双击文件夹进入　Backspace 返回上一级　右键更多操作");
    }

    pub fn show(&mut self, ui: &mut Ui, env: &mut Env<'_>, keys: bool) {
        let shared = env.shared.clone();
        let ix = shared.index.read();
        let generation = shared.generation.load(Relaxed);
        if self.resolved_for != generation || self.at.is_some_and(|i| ix.alive(i).is_none()) {
            self.at = self.path.as_deref().and_then(|p| {
                // 文件夹被删掉时退到仍然存在的上级。
                p.ancestors().find_map(|a| ix.lookup(a))
            });
            if self.at.is_none() && ix.roots().len() == 1 {
                self.at = Some(ix.roots()[0]);
            }
            self.resolved_for = generation;
            self.selected = None;
        }
        if ix.is_empty() {
            let scanning = shared.status.lock().phase != Phase::Ready;
            if scanning {
                empty_state(ui, "正在统计空间占用", "扫描完成后显示");
            } else {
                empty_state(
                    ui,
                    "还没有可显示的内容",
                    "在右上角“设置”里选择要索引的磁盘或文件夹",
                );
            }
            return;
        }
        if keys
            && ui.input(|i| {
                i.key_pressed(Key::Backspace) || i.pointer.button_pressed(PointerButton::Extra1)
            })
        {
            self.up(&ix);
        }

        self.toolbar(ui, &ix, env);
        ui.add_space(4.0);
        let area = ui.available_rect_before_wrap();
        let side = (area.width() * 0.28).clamp(220.0, 340.0);
        let (left, right) = area.split_left_right_at_x(area.left() + side);
        let right = egui::Rect::from_min_max(right.min + vec2(10.0, 0.0), right.max);
        self.compute(&ix, right, generation, shared.revision.load(Relaxed));

        let mut goto = None;
        ui.scope_builder(egui::UiBuilder::new().max_rect(left), |ui| {
            self.side_list(ui, &ix, env, &mut goto);
        });
        self.map(ui, &ix, right, env, &mut goto);
        if let Some(id) = goto {
            self.enter(&ix, Some(id));
        }
        ui.advance_cursor_after_rect(area);
    }

    fn compute(&mut self, ix: &Index, area: egui::Rect, generation: u64, revision: u64) {
        let key = LayoutKey {
            generation,
            at: self.at,
            size: (area.width() as i32, area.height() as i32),
            depth: self.depth,
        };
        // 文件一直在变，布局最多每两秒更新一次，免得画面跳动。
        let stale = revision != self.revision && self.computed.elapsed() > Duration::from_secs(2);
        if self.key == Some(key) && !stale {
            return;
        }
        let (parent, items): (Id, Vec<Id>) = match self.at {
            Some(id) => (id, ix.children(id).collect()),
            None => (NONE, ix.roots().to_vec()),
        };
        let rect = Rect {
            x: area.left(),
            y: area.top(),
            w: area.width(),
            h: area.height(),
        };
        self.tiles = treemap::layout(ix, &items, parent, rect, self.depth);
        self.list = items;
        self.list
            .sort_unstable_by_key(|&i| (std::cmp::Reverse(ix.get(i).counted_size()), i));
        self.key = Some(key);
        self.revision = revision;
        self.computed = Instant::now();
    }

    fn toolbar(&mut self, ui: &mut Ui, ix: &Index, env: &mut Env<'_>) {
        ui.horizontal(|ui| {
            let can_up = self
                .at
                .is_some_and(|i| ix.get(i).parent != NONE || ix.roots().len() > 1);
            if ui.add_enabled(can_up, Button::new("上一级")).clicked() {
                self.up(ix);
            }
            let mut chain = Vec::new();
            let mut cur = self.at;
            while let Some(id) = cur {
                chain.push(id);
                cur = Some(ix.get(id).parent).filter(|&p| p != NONE);
            }
            chain.reverse();
            let mut goto = None;
            ui.spacing_mut().item_spacing.x = 2.0;
            if ix.roots().len() > 1 && ui.add(Button::new("全部磁盘").frame(false)).clicked() {
                goto = Some(None);
            }
            // 层级很深时省略中间部分。
            let skip = chain.len().saturating_sub(5);
            for (i, &id) in chain.iter().enumerate() {
                if i > 0 && i <= skip {
                    if i == 1 {
                        ui.weak("› …");
                    }
                    continue;
                }
                if i > 0 || ix.roots().len() > 1 {
                    ui.weak("›");
                }
                let name = ix.name(id);
                let max = if i == 0 { 60 } else { 28 };
                let short: String = if name.chars().count() > max {
                    name.chars().take(max - 1).chain(['…']).collect()
                } else {
                    name.to_owned()
                };
                if ui
                    .add(Button::new(short).frame(false))
                    .on_hover_text(name)
                    .clicked()
                {
                    goto = Some(Some(id));
                }
            }
            if let Some(g) = goto {
                self.enter(ix, g);
            }
        });
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let dark = ui.visuals().dark_mode;
            for c in Category::ALL {
                let on = self.highlight == Some(c);
                if chip(ui, on, c.label(), Some(theme::category_color(c, dark)))
                    .on_hover_text("点击后只突出显示这一类")
                    .clicked()
                {
                    self.highlight = if on { None } else { Some(c) };
                }
            }
            ui.add_space(12.0);
            ui.weak("细节");
            ui.spacing_mut().slider_width = 90.0;
            ui.visuals_mut().widgets.inactive.bg_fill = theme::track(dark);
            ui.add(Slider::new(&mut self.depth, 1..=12).show_value(false))
                .on_hover_text("展开多少层文件夹");
            // 剩余空间只在看某个磁盘时有意义。
            let drive = self
                .at
                .filter(|&i| ix.get(i).parent == NONE)
                .map(|i| ix.name(i));
            if let Some(d) = env.drives.iter().find(|d| Some(d.root.as_str()) == drive) {
                ui.add_space(12.0);
                ui.weak(format!(
                    "剩余 {} / 共 {}",
                    format::size(d.free),
                    format::size(d.total)
                ));
            }
        });
    }

    /// 与图对应的列表，方便按名称查看和精确比较大小。
    fn side_list(&mut self, ui: &mut Ui, ix: &Index, env: &mut Env<'_>, goto: &mut Option<Id>) {
        let total: u64 = self.list.iter().map(|&i| ix.get(i).counted_size()).sum();
        ui.horizontal(|ui| {
            ui.label(theme::title(format::size(total), 15.0));
            ui.weak(format!("{} 项", format::count(self.list.len())));
        });
        let row = 34.0;
        let area = ScrollArea::vertical()
            .id_salt("space-list")
            .auto_shrink(false);
        area.show_rows(ui, row, self.list.len(), |ui, range| {
            for i in range {
                let id = self.list[i];
                let e = ix.get(id);
                let width = ui.available_width() - 6.0;
                let (rect, r) = ui.allocate_exact_size(vec2(width, row), Sense::click());
                r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, ix.name(id)));
                let v = ui.visuals();
                let fill = if self.selected == Some(id) {
                    v.selection.bg_fill
                } else if r.hovered() {
                    v.widgets.inactive.weak_bg_fill
                } else {
                    Color32::TRANSPARENT
                };
                let (text, weak, track) = (
                    v.text_color(),
                    v.weak_text_color(),
                    theme::track(v.dark_mode),
                );
                ui.painter().rect_filled(rect, 5.0, fill);
                let size = elided(ui, &format::size(e.counted_size()), 12.0, weak, 90.0);
                let size_x = rect.right() - 6.0 - size.size().x;
                let name = elided(ui, ix.name(id), 13.0, text, size_x - rect.left() - 14.0);
                ui.painter()
                    .galley(pos2(size_x, rect.top() + 5.0), size, weak);
                ui.painter().galley(rect.min + vec2(6.0, 4.0), name, text);
                let bar = egui::Rect::from_min_size(
                    pos2(rect.left() + 6.0, rect.bottom() - 7.0),
                    vec2(rect.width() - 12.0, 3.0),
                );
                let part = e.counted_size() as f32 / total.max(1) as f32;
                let color = if e.is_dir() {
                    theme::accent(ui.visuals().dark_mode)
                } else {
                    theme::category_color(e.category(), ui.visuals().dark_mode)
                };
                ui.painter().rect_filled(bar, 1.5, track);
                let filled = egui::Rect::from_min_size(bar.min, vec2(bar.width() * part, 3.0));
                ui.painter().rect_filled(filled, 1.5, color);
                if r.clicked() {
                    self.selected = Some(id);
                }
                if r.double_clicked() {
                    if e.is_dir() {
                        *goto = Some(id);
                    } else {
                        env.actions.push(Action::Reveal(ix.path(id)));
                    }
                }
                if r.secondary_clicked() {
                    self.selected = Some(id);
                }
                r.context_menu(|ui| file_menu(ui, ix, &[id], env.actions));
            }
        });
    }

    fn map(
        &mut self,
        ui: &mut Ui,
        ix: &Index,
        area: egui::Rect,
        env: &mut Env<'_>,
        goto: &mut Option<Id>,
    ) {
        let r = ui.interact(area, ui.scope_id().with("treemap"), Sense::click());
        if self.tiles.is_empty() {
            ui.painter().text(
                area.center(),
                Align2::CENTER_CENTER,
                "这个文件夹里没有占用空间的内容",
                FontId::proportional(14.0),
                ui.visuals().weak_text_color(),
            );
            return;
        }
        let hovered = r
            .hover_pos()
            .and_then(|p| self.tiles.iter().rposition(|t| t.rect.contains(p.x, p.y)));
        let painter = ui.painter_at(area);
        for (i, t) in self.tiles.iter().enumerate() {
            self.paint(ui, &painter, ix, t, hovered == Some(i));
        }
        // 选中框最后画，避免被里面的内容盖住。
        if let Some(sel) = self.selected
            && let Some(t) = self.tiles.iter().find(|t| tile_id(t) == Some(sel))
        {
            let color = ui.visuals().strong_text_color();
            painter.rect_stroke(
                to_egui(t.rect),
                2.0,
                Stroke::new(2.0, color),
                StrokeKind::Inside,
            );
        }

        let Some(tile) = hovered.map(|i| self.tiles[i]) else {
            r.context_menu(|ui| self.menu(ui, ix, env));
            return;
        };
        let target = tile_id(&tile);
        if r.clicked() {
            self.selected = target;
        }
        if r.double_clicked() {
            match tile.kind {
                Kind::Folder(id) | Kind::Closed(id) => *goto = Some(id),
                Kind::File(id) => *goto = Some(ix.get(id).parent),
                Kind::Rest { parent, .. } if parent != NONE => *goto = Some(parent),
                Kind::Rest { .. } => {}
            }
        }
        if r.secondary_clicked() {
            self.menu_for = target;
            self.selected = target;
        }
        r.context_menu(|ui| self.menu(ui, ix, env));
        if !r.context_menu_opened() {
            let total = self.at.map_or_else(
                || ix.roots().iter().map(|&i| ix.get(i).size).sum(),
                |i| ix.get(i).size,
            );
            r.on_hover_ui_at_pointer(|ui| tooltip(ui, ix, &tile, total));
        }
    }

    fn menu(&self, ui: &mut Ui, ix: &Index, env: &mut Env<'_>) {
        match self.menu_for {
            Some(id) => file_menu(ui, ix, &[id], env.actions),
            None => {
                ui.weak("这里是合并显示的小文件，双击进入文件夹查看");
            }
        }
    }

    fn paint(&self, ui: &Ui, painter: &egui::Painter, ix: &Index, t: &Tile, hot: bool) {
        let dark = ui.visuals().dark_mode;
        let rect = to_egui(t.rect);
        // 相邻方块之间留一条缝，颜色相同也能分清。
        let gap = if rect.width().min(rect.height()) > 6.0 {
            1.0
        } else {
            0.5
        };
        let rect = rect.shrink(gap);
        let (id, mut fill, is_folder) = match t.kind {
            Kind::File(id) => {
                let c = ix.get(id).category();
                let color = if self.highlight.is_none_or(|h| h == c) {
                    theme::category_color(c, dark)
                } else {
                    theme::folder_fill(t.depth + 1, dark)
                };
                (Some(id), color, false)
            }
            Kind::Folder(id) | Kind::Closed(id) => {
                (Some(id), theme::folder_fill(t.depth, dark), true)
            }
            Kind::Rest { .. } => (None, theme::folder_fill(t.depth + 1, dark), true),
        };
        if hot {
            fill = fill.lerp_to_gamma(if dark { Color32::WHITE } else { Color32::BLACK }, 0.12);
        }
        let radius = CornerRadius::same(if rect.width() > 24.0 { 3 } else { 1 });
        painter.rect_filled(rect, radius, fill);
        let header = matches!(t.kind, Kind::Folder(_));
        if rect.width() < 34.0 || rect.height() < 14.0 {
            return;
        }
        let ink = if is_folder {
            ui.visuals().text_color()
        } else {
            theme::ink_on(fill)
        };
        let name = match (id, t.kind) {
            (Some(id), _) => ix.name(id).to_owned(),
            (None, Kind::Rest { count, .. }) => {
                format!("其他 {} 项", format::count(count as usize))
            }
            _ => return,
        };
        let size = match t.kind {
            Kind::Rest { size, .. } => size,
            _ => id.map_or(0, |i| ix.get(i).counted_size()),
        };
        let width = rect.width() - 8.0;
        let at = rect.min + vec2(4.0, 1.0);
        if header {
            let size = elided(ui, &format::size(size), 11.0, ink, width);
            let room = width - size.size().x - 8.0;
            if room > 30.0 {
                let y = rect.top() + (HEADER - size.size().y) / 2.0;
                painter.galley(pos2(rect.right() - 4.0 - size.size().x, y), size, ink);
                painter.galley(at, elided(ui, &name, 12.0, ink, room), ink);
            } else {
                painter.galley(at, elided(ui, &name, 12.0, ink, width), ink);
            }
            return;
        }
        painter.galley(at, elided(ui, &name, 12.0, ink, width), ink);
        if rect.height() > 32.0 {
            let g = elided(ui, &format::size(size), 11.0, ink, width);
            painter.galley(at + vec2(0.0, 15.0), g, ink);
        }
    }
}

fn to_egui(r: Rect) -> egui::Rect {
    egui::Rect::from_min_size(pos2(r.x, r.y), vec2(r.w, r.h))
}

fn tile_id(t: &Tile) -> Option<Id> {
    match t.kind {
        Kind::File(id) | Kind::Folder(id) | Kind::Closed(id) => Some(id),
        Kind::Rest { .. } => None,
    }
}

fn tooltip(ui: &mut Ui, ix: &Index, t: &Tile, total: u64) {
    ui.set_max_width(420.0);
    if let Kind::Rest { count, size, .. } = t.kind {
        ui.strong(format!("其他 {} 项", format::count(count as usize)));
        ui.label(format!(
            "合计 {}，占 {}",
            format::size(size),
            format::percent(size, total)
        ));
        ui.weak("太小而合并显示，双击进入文件夹查看");
        return;
    }
    let Some(id) = tile_id(t) else { return };
    let e = ix.get(id);
    ui.label(RichText::new(ix.name(id)).strong());
    let size = e.counted_size();
    ui.label(format!(
        "{}，占 {}",
        format::size(size),
        format::percent(size, total)
    ));
    let kind = if e.is_dir() {
        "文件夹"
    } else {
        e.category().label()
    };
    ui.weak(format!("{kind}　{}", format::time(e.mtime)));
    ui.weak(ix.dir_string(id));
}
