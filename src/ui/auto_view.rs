//! 整理页的“新下载的文件自动归类”开关。

use super::task::Task;
use super::{Action, Env, theme};
use crate::autosort::{self, INTERVAL, State};
use crate::platform;
use chrono::{DateTime, Local};
use eframe::egui::{self, Align, Button, ComboBox, Frame, Layout, Margin, Spinner, Ui};
use std::time::{Duration, Instant};

const WAITS: &[(u32, &str)] = &[
    (5, "5 分钟"),
    (10, "10 分钟"),
    (30, "30 分钟"),
    (60, "1 小时"),
    (24 * 60, "1 天"),
];

enum Done {
    Switched(bool, Result<(), String>),
    Sorted(Result<usize, String>),
}

#[derive(Default)]
pub struct AutoView {
    task: Option<Task<Done>>,
    /// 后台也会改写，隔几秒重新读取。
    state: Option<(Instant, State)>,
}

fn time(secs: u64) -> String {
    let t = DateTime::from_timestamp(secs as i64, 0).unwrap_or_default();
    let t = t.with_timezone(&Local);
    if t.date_naive() == Local::now().date_naive() {
        t.format("今天 %H:%M").to_string()
    } else {
        t.format("%m-%d %H:%M").to_string()
    }
}

impl AutoView {
    /// 返回 true 表示有文件被移动，整理记录要重新读取。
    pub fn show(&mut self, ui: &mut Ui, env: &mut Env<'_>) -> bool {
        let mut moved = self.collect(env);
        if env.config.auto.source().is_none() {
            return moved;
        }
        let stale = |(at, _): &(Instant, State)| at.elapsed() > Duration::from_secs(5);
        if self.state.as_ref().is_none_or(stale) {
            let new = State::load();
            // 后台刚归类过，整理记录也要刷新。
            let old = self.state.as_ref().map(|s| s.1.last_sorted);
            moved |= old.is_some_and(|t| t != new.last_sorted);
            self.state = Some((Instant::now(), new));
        }
        let before = env.config.auto.clone();
        let fill = ui.visuals().extreme_bg_color;
        let frame = Frame::new().fill(fill).corner_radius(10);
        frame
            .inner_margin(Margin::symmetric(14, 10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                self.header(ui, env);
                let name = match &env.config.auto.folder {
                    Some(f) => f.file_name().unwrap_or(f.as_os_str()).to_string_lossy(),
                    None => "下载".into(),
                }
                .into_owned();
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    ui.weak(format!("“{name}”里的新文件，下载完过"));
                    let auto = &mut env.config.auto;
                    let label = WAITS.iter().find(|w| w.0 == auto.minutes);
                    let label =
                        label.map_or_else(|| format!("{} 分钟", auto.minutes), |w| w.1.into());
                    ComboBox::from_id_salt("auto-wait")
                        .selected_text(label)
                        .width(84.0)
                        .show_ui(ui, |ui| {
                            for (n, label) in WAITS {
                                ui.selectable_value(&mut auto.minutes, *n, *label);
                            }
                        });
                    ui.weak("，按左边的整理方式和名称规则归类。已有的文件不动。");
                });
                if env.config.auto.on {
                    self.details(ui, env);
                }
            });
        if env.config.auto != before {
            env.actions.push(Action::SaveConfig);
        }
        ui.add_space(12.0);
        moved
    }

    fn header(&mut self, ui: &mut Ui, env: &mut Env<'_>) {
        ui.horizontal(|ui| {
            let on = env.config.auto.on;
            let free = self.task.is_none() && cfg!(windows);
            if theme::switch(ui, on, free).clicked() {
                self.switch(ui.ctx(), env, !on);
            }
            ui.label(theme::title("新下载的文件自动归类", 15.0));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if self.task.is_some() {
                    ui.add(Spinner::new().size(16.0));
                } else if on
                    && ui
                        .add(Button::new("立即归类"))
                        .on_hover_text("不等了，现在就把打开这个功能之后下载的文件归类")
                        .clicked()
                {
                    let c = env.config.clone();
                    self.task = Some(Task::spawn(ui.ctx(), "", 0, move |_| {
                        Done::Sorted(autosort::run(&c, true).map_err(|e| e.to_string()))
                    }));
                }
            });
        });
    }

    fn details(&mut self, ui: &mut Ui, env: &mut Env<'_>) {
        ui.horizontal(|ui| {
            let auto = &mut env.config.auto;
            if ui.button("更改位置…").clicked()
                && let Some(p) = platform::pick_folder(auto.target().as_deref())
            {
                auto.dest = (Some(&p) != auto.source().as_ref()).then_some(p);
            }
            let to = auto.target().unwrap_or_default();
            let text = format!("放到 {}", to.display());
            ui.add(egui::Label::new(text).truncate());
        });
        ui.checkbox(&mut env.config.auto.notify, "归类之后在右下角提醒我");
        let state = self.state.as_ref().map(|s| s.1.clone());
        let state = state.unwrap_or_default();
        let mut line = if state.last_run == 0 {
            format!("每 {INTERVAL} 分钟检查一次，不用一直开着 autofix。")
        } else {
            format!("上次检查 {}", time(state.last_run))
        };
        if state.last_sorted > 0 {
            line += &format!(
                "，最近一次在 {} 归类了 {} 个",
                time(state.last_sorted),
                state.last_count
            );
        }
        ui.weak(line);
        if let Some(e) = &state.error {
            ui.colored_label(ui.visuals().warn_fg_color, format!("没有全部成功：{e}"));
        }
    }

    fn switch(&mut self, ctx: &egui::Context, env: &mut Env<'_>, on: bool) {
        let mut next = env.config.clone();
        next.auto.on = on;
        if on {
            next.auto.since = autosort::now();
        }
        // 先保存设置再登记，后台第一次运行时读到的就是新的设置。
        if let Err(e) = next.save() {
            env.actions
                .push(Action::Error(format!("设置没有保存成功：{e}")));
            return;
        }
        *env.config = next;
        self.task = Some(Task::spawn(ctx, "", 0, move |_| {
            Done::Switched(on, autosort::schedule(on))
        }));
    }

    fn collect(&mut self, env: &mut Env<'_>) -> bool {
        let Some(done) = Task::take(&mut self.task) else {
            return false;
        };
        self.state = None;
        let done = done.unwrap_or_else(|| Done::Sorted(Err("内部错误，没有完成".into())));
        match done {
            Done::Switched(true, Err(e)) => {
                env.config.auto.on = false;
                env.actions.push(Action::SaveConfig);
                env.actions.push(Action::Error(e));
                false
            }
            // 设置已经关掉，就算计划任务没删掉，它运行时也会直接退出。
            Done::Switched(false, _) => {
                env.actions
                    .push(Action::Toast("已关闭，不会再自动归类".into()));
                false
            }
            Done::Switched(true, Ok(())) => {
                let text = "已打开。autofix 不用一直开着，归类之后可以在这里撤销";
                env.actions.push(Action::Toast(text.into()));
                false
            }
            Done::Sorted(Ok(0)) => {
                env.actions
                    .push(Action::Toast("没有需要归类的新文件".into()));
                false
            }
            Done::Sorted(Ok(n)) => {
                env.actions
                    .push(Action::Toast(format!("归类了 {n} 个文件")));
                true
            }
            Done::Sorted(Err(e)) => {
                env.actions.push(Action::Error(e));
                false
            }
        }
    }
}
