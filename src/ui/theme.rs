//! 字体、配色和尺寸。

use crate::category::Category;
use crate::config::Theme;
use eframe::egui::{
    self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Stroke, TextStyle,
    ThemePreference, Visuals, vec2,
};
use std::path::PathBuf;
use std::sync::Arc;

/// 每个分类固定一种颜色，顺序与 [`Category::ALL`] 一致。两套颜色都经过色觉障碍可辨性校验，
/// 相近的颜色靠方块上的名称、提示和图例高亮来区分。
const LIGHT: [u32; 9] = [
    0x257de0, 0xf47230, 0x00b894, 0xf2a600, 0xee7fac, 0x008a17, 0x6a4ce2, 0xec4647, 0xa8a8a8,
];
const DARK: [u32; 9] = [
    0x338ced, 0xe76624, 0x00a888, 0xd28e05, 0xe24d8b, 0x0aac23, 0x9887ef, 0xeb6263, 0x6e6e6e,
];

fn hex(v: u32) -> Color32 {
    Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
}

pub fn category_color(c: Category, dark: bool) -> Color32 {
    hex(if dark { DARK } else { LIGHT }[c as usize])
}

/// 在彩色底上选对比度更高的黑或白。
pub fn ink_on(bg: Color32) -> Color32 {
    let lin = |v: u8| (v as f32 / 255.0).powf(2.2);
    let l = 0.2126 * lin(bg.r()) + 0.7152 * lin(bg.g()) + 0.0722 * lin(bg.b());
    if (l + 0.05) / 0.05 > 1.05 / (l + 0.05) {
        hex(0x191919)
    } else {
        Color32::WHITE
    }
}

pub fn accent(dark: bool) -> Color32 {
    hex(if dark { 0x338ced } else { 0x2370cd })
}

/// 占比条、滑轨等的底色。
pub fn track(dark: bool) -> Color32 {
    hex(if dark { 0x3a3a3a } else { 0xdcdcdc })
}

/// 空间图里文件夹的底色，按层级深浅交替。
pub fn folder_fill(depth: u8, dark: bool) -> Color32 {
    let steps: [u32; 3] = if dark {
        [0x2b2b2b, 0x353535, 0x404040]
    } else {
        [0xececec, 0xe0e0e0, 0xd4d4d4]
    };
    hex(steps[depth as usize % 3])
}

fn system_fonts() -> Vec<PathBuf> {
    let mut list = Vec::new();
    if cfg!(windows) {
        let dir = PathBuf::from(std::env::var_os("SystemRoot").unwrap_or("C:\\Windows".into()))
            .join("Fonts");
        // 微软雅黑，其后是等线、黑体、宋体，供精简版系统使用。
        for f in [
            "msyh.ttc",
            "msyh.ttf",
            "Deng.ttf",
            "simhei.ttf",
            "simsun.ttc",
        ] {
            list.push(dir.join(f));
        }
    }
    list.push("/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc".into());
    list.push("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc".into());
    list
}

fn bold_font() -> Option<PathBuf> {
    let dir = PathBuf::from(std::env::var_os("SystemRoot")?).join("Fonts");
    ["msyhbd.ttc", "msyhbd.ttf", "Dengb.ttf"]
        .iter()
        .map(|f| dir.join(f))
        .find(|p| p.exists())
}

const BOLD: &str = "bold";

/// 小节标题。
pub fn title(text: impl Into<String>, size: f32) -> egui::RichText {
    egui::RichText::new(text).font(FontId::new(size, FontFamily::Name(BOLD.into())))
}

/// 填充强调色的主要按钮。
pub fn primary(ui: &mut egui::Ui, enabled: bool, text: &str, width: f32) -> egui::Response {
    let fill = accent(ui.visuals().dark_mode);
    let text = egui::RichText::new(text).size(15.0).color(ink_on(fill));
    ui.add_enabled_ui(enabled, |ui| {
        ui.add_sized(vec2(width, 36.0), egui::Button::new(text).fill(fill))
    })
    .inner
}

/// 开关。只画出状态，由调用的地方决定点了之后做什么。
pub fn switch(ui: &mut egui::Ui, on: bool, enabled: bool) -> egui::Response {
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, r) = ui.allocate_exact_size(vec2(36.0, 20.0), sense);
    r.widget_info(|| egui::WidgetInfo::selected(egui::Role::Switch, enabled, on, ""));
    let v = ui.visuals();
    let dark = v.dark_mode;
    let (mut fill, mut knob) = if on {
        (accent(dark), Color32::WHITE)
    } else {
        (track(dark), v.weak_text_color())
    };
    if !enabled {
        fill = fill.gamma_multiply(0.5);
        knob = knob.gamma_multiply(0.7);
    }
    let how = ui.ctx().animate_bool_responsive(r.id, on);
    let x = egui::lerp((rect.left() + 10.0)..=(rect.right() - 10.0), how);
    let p = ui.painter();
    p.rect_filled(rect, 10.0, fill);
    p.circle_filled(egui::pos2(x, rect.center().y), 7.0, knob);
    if enabled {
        r.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        r
    }
}

/// 对话框四周留出足够的空白。
pub fn dialog(ctx: &egui::Context, id: &str) -> egui::Modal {
    egui::Modal::new(egui::Id::unique(id))
        .frame(egui::Frame::popup(&ctx.global_style()).inner_margin(20))
}

/// 表格会记住每列的宽度。窗口宽度明显变化时换一个编号，让各列重新按比例分配，
/// 否则窗口缩小后右边的列会跑到外面。
pub fn table_id(name: &'static str, width: f32) -> impl std::hash::Hash + std::fmt::Debug {
    (name, (width / 80.0) as i32)
}

/// 对话框底部靠右的一排按钮。限定高度，内容变少时对话框才会跟着变矮。
pub fn buttons(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    ui.add_space(8.0);
    let size = vec2(ui.available_width(), 36.0);
    let layout = egui::Layout::right_to_left(egui::Align::Center);
    ui.allocate_ui_with_layout(size, layout, add);
}

pub fn install(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    if let Some(data) = system_fonts().iter().find_map(|p| std::fs::read(p).ok()) {
        fonts
            .font_data
            .insert("cjk".into(), Arc::new(FontData::from_owned(data)));
        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .insert(0, "cjk".into());
        fonts
            .families
            .entry(FontFamily::Monospace)
            .or_default()
            .push("cjk".into());
    }
    // 标题用真正的粗体；找不到时退回常规字体。
    let mut bold = fonts.families[&FontFamily::Proportional].clone();
    if let Some(data) = bold_font().and_then(|p| std::fs::read(p).ok()) {
        fonts
            .font_data
            .insert("cjk-bold".into(), Arc::new(FontData::from_owned(data)));
        bold.insert(0, "cjk-bold".into());
    }
    fonts.families.insert(FontFamily::Name(BOLD.into()), bold);
    ctx.set_fonts(fonts);

    for theme in [egui::Theme::Light, egui::Theme::Dark] {
        let dark = theme == egui::Theme::Dark;
        ctx.set_visuals_of(theme, visuals(dark));
        ctx.style_mut_of(theme, |s| {
            for (style, size) in [
                (TextStyle::Heading, 18.0),
                (TextStyle::Body, 14.0),
                (TextStyle::Button, 14.0),
                (TextStyle::Small, 12.0),
            ] {
                s.text_styles.insert(style, FontId::proportional(size));
            }
            s.text_styles
                .insert(TextStyle::Monospace, FontId::monospace(13.0));
            s.spacing.item_spacing = vec2(8.0, 6.0);
            s.spacing.button_padding = vec2(10.0, 5.0);
            s.spacing.interact_size.y = 28.0;
            s.interaction.selectable_labels = false;
        });
    }
}

pub fn apply(ctx: &egui::Context, theme: Theme) {
    ctx.set_theme(match theme {
        Theme::System => ThemePreference::System,
        Theme::Light => ThemePreference::Light,
        Theme::Dark => ThemePreference::Dark,
    });
}

fn visuals(dark: bool) -> Visuals {
    let mut v = if dark {
        Visuals::dark()
    } else {
        Visuals::light()
    };
    let (bg, raised, line, text, field) = if dark {
        (0x191919, 0x2c2c2c, 0x3a3a3a, 0xefefef, 0x232323)
    } else {
        (0xffffff, 0xf0f0f0, 0xdcdcdc, 0x191919, 0xf6f6f6)
    };
    let radius = CornerRadius::same(6);
    v.panel_fill = hex(bg);
    v.window_fill = hex(bg);
    v.extreme_bg_color = hex(field);
    v.faint_bg_color = hex(if dark { 0x1f1f1f } else { 0xf8f8f8 });
    v.window_stroke = Stroke::new(1.0, hex(line));
    v.window_corner_radius = CornerRadius::same(10);
    v.menu_corner_radius = CornerRadius::same(8);
    v.weak_text_color = Some(hex(if dark { 0x9c9c9c } else { 0x666666 }));
    v.warn_fg_color = hex(if dark { 0xf18a59 } else { 0xb45309 });
    v.error_fg_color = hex(if dark { 0xeb6263 } else { 0xc62828 });
    v.selection.bg_fill = accent(dark).gamma_multiply(if dark { 0.45 } else { 0.25 });
    v.selection.stroke = Stroke::new(1.0, hex(text));
    for w in [
        &mut v.widgets.noninteractive,
        &mut v.widgets.inactive,
        &mut v.widgets.hovered,
        &mut v.widgets.active,
        &mut v.widgets.open,
    ] {
        w.corner_radius = radius;
        w.fg_stroke = Stroke::new(1.0, hex(text));
        w.expansion = 0.0;
    }
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, hex(line));
    v.widgets.inactive.weak_bg_fill = hex(raised);
    // 勾选框和单选按钮用描边勾勒，与禁用状态区分开。
    v.widgets.inactive.bg_fill = hex(bg);
    v.widgets.inactive.bg_stroke = Stroke::new(1.0, hex(if dark { 0x5a5a5a } else { 0xc2c2c2 }));
    let hover = hex(if dark { 0x383838 } else { 0xe4e4e4 });
    v.widgets.hovered.weak_bg_fill = hover;
    v.widgets.hovered.bg_fill = hover;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, hex(if dark { 0x555555 } else { 0xb8b8b8 }));
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_readable_on_every_category() {
        let lin = |v: u8| (v as f32 / 255.0).powf(2.2);
        let lum = |c: Color32| 0.2126 * lin(c.r()) + 0.7152 * lin(c.g()) + 0.0722 * lin(c.b());
        for dark in [false, true] {
            for c in Category::ALL {
                let bg = category_color(c, dark);
                let (a, b) = (lum(bg) + 0.05, lum(ink_on(bg)) + 0.05);
                assert!(a.max(b) / a.min(b) >= 4.0, "{c:?} {dark}");
            }
        }
    }
}
