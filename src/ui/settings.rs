use super::{Action, Env, format, theme};
use crate::config::Theme;
use eframe::egui::{self, Align, Grid, Layout, ScrollArea, TextEdit};
use std::path::Path;

#[derive(Default)]
pub struct SettingsView {
    pub open: bool,
    new_root: String,
}

impl SettingsView {
    pub fn show(&mut self, ctx: &egui::Context, env: &mut Env<'_>) {
        if !self.open {
            return;
        }
        let before = env.config.clone();
        let mut close = false;
        let response = theme::dialog(ctx, "settings").show(ctx, |ui| {
            ui.set_width(520.0);
            ui.label(theme::title("设置", 18.0));
            ui.add_space(8.0);
            ScrollArea::vertical().max_height(460.0).show(ui, |ui| {
                self.locations(ui, env);
                ui.add_space(12.0);
                if cfg!(windows) {
                    ui.label(theme::title("系统", 14.0));
                    ui.checkbox(&mut env.config.elevate, "启动时获取管理员权限")
                        .on_hover_text(
                            "扫描更快，也能清理系统目录里的垃圾。每次启动时 Windows 会弹窗确认。\n关闭后以普通权限运行，搜索和整理不受影响。",
                        );
                    let mut menu = env.config.context_menu;
                    if ui
                        .checkbox(&mut menu, "在资源管理器的文件夹右键菜单里显示")
                        .changed()
                    {
                        match crate::platform::set_context_menu(menu) {
                            Ok(()) => env.config.context_menu = menu,
                            Err(e) => env.actions.push(Action::Error(e)),
                        }
                    }
                    ui.add_space(12.0);
                }
                if !env.config.keep.is_empty() {
                    ui.label(theme::title("清理时始终保留", 14.0));
                    let mut remove = None;
                    for (i, p) in env.config.keep.iter().enumerate() {
                        ui.horizontal(|ui| {
                            if ui.small_button("移除").clicked() {
                                remove = Some(i);
                            }
                            ui.add(egui::Label::new(p.to_string_lossy()).truncate());
                        });
                    }
                    if let Some(i) = remove {
                        env.config.keep.remove(i);
                    }
                    ui.add_space(12.0);
                }

                ui.label(theme::title("外观", 14.0));
                ui.horizontal(|ui| {
                    for (t, label) in [
                        (Theme::System, "跟随系统"),
                        (Theme::Light, "浅色"),
                        (Theme::Dark, "深色"),
                    ] {
                        ui.radio_value(&mut env.config.theme, t, label);
                    }
                });
                ui.add_space(12.0);

                ui.label(theme::title("上次扫描", 14.0));
                let status = env.shared.status.lock().clone();
                Grid::new("scan-info")
                    .num_columns(3)
                    .spacing([20.0, 4.0])
                    .show(ui, |ui| {
                        for r in &status.roots {
                            ui.label(&r.path);
                            ui.label(if r.fast {
                                "极速（文件表）"
                            } else {
                                "普通（逐个文件夹）"
                            });
                            ui.label(format!("{:.1} 秒", r.seconds));
                            ui.end_row();
                        }
                    });
                for r in &status.roots {
                    if let Some(e) = &r.error {
                        ui.colored_label(ui.visuals().warn_fg_color, format!("{}：{e}", r.path));
                    }
                }
                if !env.elevated && env.drives.iter().any(|d| d.fs == "NTFS") {
                    ui.weak("以管理员身份运行时会使用极速模式。");
                }
            });
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.weak(concat!("autofix ", env!("CARGO_PKG_VERSION")));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    close = ui.button("完成").clicked();
                });
            });
        });
        if *env.config != before {
            env.actions.push(Action::SaveConfig);
        }
        if close || response.should_close() {
            self.open = false;
        }
    }

    fn locations(&mut self, ui: &mut egui::Ui, env: &mut Env<'_>) {
        ui.label(theme::title("索引位置", 14.0));
        let current = env.config.roots.clone().unwrap_or_else(|| {
            env.drives
                .iter()
                .filter(|d| d.fixed)
                .map(|d| d.root.clone())
                .collect()
        });
        let mut next = current.clone();
        for d in env.drives {
            let mut on = current.contains(&d.root);
            let name = if d.label.is_empty() {
                "本地磁盘"
            } else {
                &d.label
            };
            let text = format!(
                "{} {name}　{}　共 {}，剩余 {}",
                d.root,
                d.fs,
                format::size(d.total),
                format::size(d.free)
            );
            if ui.checkbox(&mut on, text).changed() {
                next.retain(|r| r != &d.root);
                if on {
                    next.push(d.root.clone());
                }
            }
        }
        for r in current
            .iter()
            .filter(|r| !env.drives.iter().any(|d| &d.root == *r))
        {
            ui.horizontal(|ui| {
                ui.label(r);
                if ui.small_button("移除").clicked() {
                    next.retain(|x| x != r);
                }
            });
        }
        ui.horizontal(|ui| {
            ui.add(
                TextEdit::singleline(&mut self.new_root)
                    .hint_text("其他文件夹或网络位置")
                    .desired_width(300.0),
            );
            if cfg!(windows)
                && ui.button("浏览…").clicked()
                && let Some(p) = crate::platform::pick_folder(None)
            {
                self.new_root = p.to_string_lossy().into_owned();
            }
            if ui.button("添加").clicked() {
                let path = self.new_root.trim().to_owned();
                if !Path::new(&path).is_absolute() || !Path::new(&path).is_dir() {
                    env.actions
                        .push(Action::Error(format!("找不到文件夹“{path}”")));
                } else if next.contains(&path) {
                    env.actions
                        .push(Action::Toast("这个位置已经在列表里了".into()));
                } else {
                    next.push(path);
                    self.new_root.clear();
                }
            }
        });
        if next != current {
            env.config.roots = Some(next);
        }
    }
}
