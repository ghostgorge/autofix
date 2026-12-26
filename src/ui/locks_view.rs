//! “谁在占用”弹窗：查出打开着文件的程序，帮用户关掉它。

use super::task::Task;
use super::uninstall_view::Icons;
use super::{Action, theme};
use crate::locks::{self, Holder, Kind, Report};
use crate::platform;
use eframe::egui::{self, Button, Label, RichText, ScrollArea, Spinner, Ui};
use std::path::PathBuf;

enum Done {
    Found(Report),
    /// 关闭之后又重新查了一遍。第一项是没有成功的原因。
    Closed(Option<String>, Report),
}

#[derive(Default)]
pub struct LocksView {
    open: bool,
    paths: Vec<PathBuf>,
    report: Option<Report>,
    task: Option<Task<Done>>,
    note: Option<String>,
    /// 点过一次“强制结束”，再点一次才执行。
    sure: Option<u32>,
    icons: Icons,
}

impl LocksView {
    /// `paths` 为空时让用户选择。
    pub fn show_for(&mut self, ctx: &egui::Context, paths: Vec<PathBuf>, note: Option<String>) {
        self.open = true;
        self.paths = paths;
        self.report = None;
        self.sure = None;
        self.note = note;
        if self.paths.is_empty() {
            self.stop();
        } else {
            self.check(ctx);
        }
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    fn stop(&mut self) {
        if let Some(t) = self.task.take() {
            t.cancel();
        }
    }

    fn check(&mut self, ctx: &egui::Context) {
        self.stop();
        let paths = self.paths.clone();
        self.task = Some(Task::spawn(ctx, "", 0, move |p| {
            Done::Found(locks::find(&paths, p))
        }));
    }

    fn act(&mut self, ctx: &egui::Context, h: Holder, force: bool) {
        self.sure = None;
        self.note = None;
        let paths = self.paths.clone();
        self.task = Some(Task::spawn(ctx, "", 0, move |p| {
            let result = if force {
                locks::kill(&h).map(|()| true)
            } else {
                locks::close(&h)
            };
            let note = match result {
                Ok(true) => None,
                Ok(false) => Some(format!(
                    "{} 还没有退出，看看它是不是在询问要不要保存",
                    h.name
                )),
                Err(e) => Some(format!("{}：{e}", h.name)),
            };
            Done::Closed(note, locks::find(&paths, p))
        }));
    }

    fn collect(&mut self, ctx: &egui::Context) {
        let Some(done) = Task::take(&mut self.task) else {
            return;
        };
        let report = match done {
            Some(Done::Found(r)) => r,
            Some(Done::Closed(note, r)) => {
                self.note = note;
                r
            }
            None => {
                self.note = Some("内部错误，没有查完".into());
                Report::default()
            }
        };
        let sources = report.holders.iter().filter_map(icon_of).collect();
        let load = self.icons.loader(ctx.clone());
        std::thread::spawn(move || load(sources));
        self.report = Some(report);
    }

    pub fn show(&mut self, ctx: &egui::Context, elevated: bool, actions: &mut Vec<Action>) {
        if !self.open {
            return;
        }
        self.collect(ctx);
        let mut close = false;
        let response = theme::dialog(ctx, "locks").show(ctx, |ui| {
            ui.set_width(600.0);
            ui.label(theme::title("谁在占用", 18.0));
            if self.paths.is_empty() {
                self.choose(ui);
            } else {
                for p in self.paths.iter().take(3) {
                    let text = p.to_string_lossy();
                    ui.add(Label::new(RichText::new(&*text).weak()).truncate())
                        .on_hover_text(&*text);
                }
                if self.paths.len() > 3 {
                    ui.weak(format!("……以及另外 {} 项", self.paths.len() - 3));
                }
                ui.add_space(8.0);
                self.body(ui, elevated, actions);
            }
            if let Some(note) = &self.note {
                ui.add_space(4.0);
                ui.colored_label(ui.visuals().warn_fg_color, note);
            }
            theme::buttons(ui, |ui| {
                close = ui.button("关闭").clicked();
                if self.paths.is_empty() {
                    return;
                }
                let idle = self.task.is_none();
                if ui.add_enabled(idle, Button::new("重新检查")).clicked() {
                    self.note = None;
                    self.check(ui.ctx());
                }
                if cfg!(windows) && ui.add_enabled(idle, Button::new("查别的…")).clicked() {
                    self.paths.clear();
                    self.report = None;
                    self.note = None;
                }
                let free = |r: &Report| r.holders.is_empty() && !r.gone && !r.unsupported;
                if self.report.as_ref().is_some_and(free)
                    && ui.add_enabled(idle, Button::new("移到回收站…")).clicked()
                {
                    actions.push(Action::Trash(self.paths.clone()));
                    close = true;
                }
            });
        });
        if close || response.should_close() {
            self.open = false;
            self.stop();
        }
    }

    fn choose(&mut self, ui: &mut Ui) {
        ui.label("文件或文件夹提示“正在使用”，删不掉、移不走？选中它，看看是哪个软件打开着。");
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let mut picked = None;
            if theme::primary(ui, true, "选择文件…", 120.0).clicked() {
                picked = platform::pick_file();
            }
            if ui
                .add_sized([120.0, 36.0], Button::new("选择文件夹…"))
                .clicked()
            {
                picked = platform::pick_folder(None);
            }
            if let Some(p) = picked {
                self.paths = vec![p];
                self.check(ui.ctx());
            }
        });
        ui.weak("在搜索结果、空间图和资源管理器里，也可以用右键菜单直接查。");
    }

    fn body(&mut self, ui: &mut Ui, elevated: bool, actions: &mut Vec<Action>) {
        if self.task.is_some() {
            ui.horizontal(|ui| {
                ui.add(Spinner::new().size(18.0));
                ui.label(if self.report.is_some() {
                    "正在关闭，然后重新检查"
                } else {
                    "正在检查"
                });
            });
            return;
        }
        let Some(report) = self.report.take() else {
            return;
        };
        if report.gone {
            ui.label("它已经不在了，可能刚被移动或删除。");
        } else if report.holders.is_empty() && report.unsupported {
            ui.label("这个位置不支持查询，例如网络位置和部分移动设备。");
        } else if report.holders.is_empty() {
            ui.label(RichText::new("现在没有程序占用它").size(16.0));
            if !elevated && cfg!(windows) {
                ui.weak("现在是普通权限，可能看不到以管理员身份运行的程序。");
            }
        } else {
            ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
                for h in &report.holders {
                    self.row(ui, h, actions);
                    ui.separator();
                }
            });
            if report.unsupported {
                ui.weak("这个磁盘只能查出从里面运行的程序，可能还有别的程序打开着它。");
            }
        }
        if report.partial {
            ui.weak("里面的文件太多，只检查了一部分。可以选更里面的文件夹再查一次。");
        }
        self.report = Some(report);
    }

    fn row(&mut self, ui: &mut Ui, h: &Holder, actions: &mut Vec<Action>) {
        let (mut close, mut force) = (false, false);
        let warn = ui.visuals().warn_fg_color;
        ui.horizontal(|ui| {
            self.icons.show(ui, &h.name, icon_of(h).as_ref());
            ui.label(theme::title(&h.name, 15.0));
            ui.weak(&h.publisher);
        });
        ui.indent(h.id, |ui| {
            let first = h.files.first().map(|p| p.to_string_lossy());
            let more = match h.files.len() {
                0 | 1 => String::new(),
                n => format!("{n} 项，例如 "),
            };
            let first = first.unwrap_or_default();
            ui.add(Label::new(RichText::new(format!("打开着　{more}{first}")).weak()).truncate())
                .on_hover_ui(|ui| {
                    for p in h.files.iter().take(20) {
                        ui.label(p.to_string_lossy());
                    }
                });
            match &h.kind {
                Kind::System => {
                    ui.label("系统正在使用它。稍等一会儿再试，或者重启电脑。");
                    return;
                }
                Kind::Explorer => {
                    ui.label("资源管理器正开着它。关掉相关的文件夹窗口和预览窗格，再重新检查。");
                    return;
                }
                _ => {}
            }
            ui.horizontal(|ui| {
                let service = matches!(h.kind, Kind::Service(_));
                if service {
                    close = ui.button("停止这个服务").clicked();
                } else if h.window {
                    close = ui
                        .button("关闭这个程序")
                        .on_hover_text("和点它右上角的 × 一样，有没保存的内容它会提醒")
                        .clicked();
                }
                if self.sure == Some(h.id) {
                    let text = RichText::new("确定结束").color(theme::ink_on(warn));
                    force = ui.add(Button::new(text).fill(warn)).clicked();
                    ui.colored_label(warn, "没保存的内容会丢失");
                } else if ui.button("强制结束…").clicked() {
                    self.sure = Some(h.id);
                }
                if let Some(p) = &h.program
                    && ui.button("打开所在位置").clicked()
                {
                    actions.push(Action::Reveal(p.clone()));
                }
            });
        });
        if close || force {
            self.act(ui.ctx(), h.clone(), force);
        }
    }
}

fn icon_of(h: &Holder) -> Option<String> {
    Some(format!("{},0", h.program.as_ref()?.display()))
}
