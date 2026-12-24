pub(crate) mod files;
use crate::{
    scroll::Floating,
    sync::{App, Confirm, Job, Page},
    theme,
};
use chrono::{DateTime, Local};
use egui::*;
use egui_phosphor::regular as icon;
use std::sync::Arc;

const GAP: f32 = 5.;
const CONTROL: f32 = 28.;

fn muted(text: impl Into<String>) -> RichText {
    RichText::new(text).small().weak()
}

fn glyph(symbol: &str, color: Color32) -> RichText {
    RichText::new(symbol).size(17.).color(color)
}

fn heading(ui: &mut Ui, text: &str) {
    ui.heading(text);
}

fn section(ui: &mut Ui, symbol: &str, text: &str) {
    ui.horizontal(|ui| {
        ui.label(glyph(symbol, ui.visuals().hyperlink_color));
        ui.label(RichText::new(text).strong().size(15.));
    });
}

fn rule(ui: &mut Ui) {
    ui.add_space(3.);
    ui.separator();
    ui.add_space(3.);
}

fn field(ui: &mut Ui, label: &str, value: &mut String, hint: &'static str, password: bool) -> bool {
    let caption = ui.label(muted(label));
    ui.add(
        TextEdit::singleline(value)
            .hint_text(hint)
            .margin(Margin::symmetric(6, 5))
            .desired_width(ui.available_width())
            .password(password),
    )
    .labelled_by(caption.id)
    .changed()
}

fn bytes(size: u64) -> String {
    if size >= 1 << 20 {
        format!("{:.1} MB", size as f64 / 1048576.)
    } else if size >= 1024 {
        format!("{:.1} KB", size as f64 / 1024.)
    } else {
        format!("{size} B")
    }
}

fn nav(ui: &mut Ui, symbol: &str, text: &str, selected: bool, compact: bool) -> Response {
    let color = if selected {
        ui.visuals().hyperlink_color
    } else {
        ui.visuals().weak_text_color()
    };
    let icon = glyph(symbol, color);
    let button = if compact {
        Button::selectable(selected, icon)
    } else {
        Button::selectable(selected, (icon, text)).gap(9.)
    };
    ui.add(
        button
            .frame_when_inactive(selected)
            .min_size(vec2(ui.available_width(), 36.)),
    )
}

impl App {
    pub(crate) fn draw(&mut self, ui: &mut egui::Ui) {
        if self.quitting {
            ui.disable();
        }
        let compact = ui.available_width() < 764. || ui.available_height() < 390.;
        Panel::left("sync-navigation")
            .exact_size(if compact { 56. } else { 184. })
            .resizable(false)
            .frame(Frame::NONE.inner_margin(6))
            .show(ui, |ui| self.sidebar(ui, compact));
        Panel::top("sync-status")
            .exact_size(40.)
            .resizable(false)
            .frame(Frame::NONE.inner_margin(Margin::symmetric(10, 5)))
            .show(ui, |ui| self.toolbar(ui, compact));
        CentralPanel::default()
            .frame(Frame::NONE.inner_margin(if compact { 8 } else { 12 }))
            .show(ui, |ui| {
                self.messages(ui);
                match self.page {
                    Page::Settings => {
                        ScrollArea::vertical()
                            .id_salt("sync-settings")
                            .overlay(ui)
                            .show(|ui| self.settings(ui));
                    }
                    Page::Overview => self.overview(ui),
                    Page::Files => {
                        theme::glass(ui).inner_margin(10).show(ui, |ui| {
                            ui.set_min_size(ui.available_size());
                            self.file_manager(ui);
                        });
                    }
                    Page::History => self.history(ui),
                }
            });
        self.confirmation(ui.ctx());
    }

    fn toolbar(&mut self, ui: &mut Ui, compact: bool) {
        ui.horizontal_centered(|ui| {
            if self.busy() {
                ui.add(Spinner::new().size(14.).color(ui.visuals().hyperlink_color));
            } else {
                let color = if self.error.is_some() {
                    ui.visuals().error_fg_color
                } else if self.protected() {
                    ui.visuals().warn_fg_color
                } else if self.auto {
                    ui.visuals().hyperlink_color
                } else {
                    ui.visuals().weak_text_color()
                };
                let (r, _) = ui.allocate_exact_size(Vec2::splat(9.), Sense::hover());
                ui.painter().circle_filled(r.center(), 3.5, color);
            }
            ui.label(self.status());
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if self.auto || self.reviewed && !self.protected() {
                    let (symbol, label, hint, enabled) = if self.auto {
                        (icon::PAUSE, "暂停同步", "暂停同步", self.pending.is_none())
                    } else {
                        (
                            icon::PLAY,
                            "开启自动同步",
                            "立即同步，并在下次启动时继续自动同步",
                            self.can_sync(),
                        )
                    };
                    let button = if compact {
                        Button::new(symbol)
                    } else {
                        Button::new((symbol, label))
                    };
                    if ui
                        .add_enabled(enabled, button)
                        .on_hover_text(hint)
                        .clicked()
                    {
                        self.submit(Job::Auto(!self.auto));
                    }
                }
                let copy = if compact || self.reviewed {
                    Button::new(icon::COPY)
                } else {
                    Button::new((icon::COPY, "复制配置路径"))
                };
                if ui
                    .add(copy.frame_when_inactive(false))
                    .on_hover_ui(|ui| {
                        ui.label("复制配置路径");
                        ui.label(self.path.display().to_string());
                    })
                    .clicked()
                {
                    ui.ctx().copy_text(self.path.to_string_lossy().into_owned());
                }
            });
        });
    }

    fn sidebar(&mut self, ui: &mut Ui, compact: bool) {
        ui.add_space(5.);
        if !compact {
            ui.label(muted("  工作区"));
            ui.add_space(3.);
        }
        for (page, symbol, name) in [
            (Page::Overview, icon::ARROWS_CLOCKWISE, "同步概览"),
            (Page::Files, icon::FOLDER_OPEN, "文件管理"),
            (Page::History, icon::CLOCK_COUNTER_CLOCKWISE, "版本历史"),
            (Page::Settings, icon::GEAR_SIX, "同步设置"),
        ] {
            let enabled = page == Page::Settings
                || (page == Page::Files && self.profile.is_none())
                || self.profile.is_some() && !self.dirty();
            let response = ui
                .add_enabled_ui(enabled, |ui| {
                    nav(ui, symbol, name, self.page == page, compact)
                })
                .inner;
            let response = response.on_disabled_hover_text("请先保存或还原同步设置");
            if response.clicked() && self.page != page {
                if page == Page::Files {
                    self.files.invalidate();
                }
                self.files.history_preview = None;
                self.page = page;
            }
            if compact {
                response.on_hover_text(name);
            }
        }
        if nav(ui, icon::KEY, "KeePass 密码库", false, compact)
            .on_hover_text("打开本机 KeePass 2；密码仅在 KeePass 中输入")
            .clicked()
            && let Err(error) = crate::sync::windows::launch_keepass(None)
        {
            self.error = Some(error.to_string());
        }
        ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
            if nav(ui, icon::POWER, "退出程序", false, compact)
                .on_hover_text("停止后台任务并退出")
                .clicked()
            {
                self.quit();
            }
        });
    }

    #[cfg(windows)]
    fn autostart_option(&mut self, ui: &mut Ui) {
        if let Some(enabled) = &mut self.autostart {
            let response = ui
                .add_enabled(
                    *enabled || self.profile.is_some(),
                    Checkbox::new(enabled, "登录时启动"),
                )
                .on_hover_text("登录 Windows 时在托盘启动，使用当前配置文件")
                .on_disabled_hover_text("保存配置后可开启");
            if response.changed()
                && let Err(err) = crate::sync::windows::set_autostart(&self.path, *enabled)
            {
                *enabled = !*enabled;
                self.error = Some(format!("无法更改启动设置：{err}"));
            }
        }
    }

    fn messages(&mut self, ui: &mut Ui) {
        if let Some(error) = &self.error {
            let mut dismiss = false;
            let color = ui.visuals().error_fg_color;
            Frame::new()
                .fill(color.gamma_multiply(0.08))
                .inner_margin(6)
                .corner_radius(theme::RADIUS)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(glyph(icon::WARNING_CIRCLE, color));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            dismiss = ui.button(icon::X).on_hover_text("关闭").clicked();
                            if ui.button(icon::COPY).on_hover_text("复制错误").clicked() {
                                ui.ctx().copy_text(error.clone());
                            }
                            ui.add(Label::new(RichText::new(error).color(color)).truncate())
                                .on_hover_text(error);
                        });
                    });
                });
            if dismiss {
                self.error = None;
            }
        }
        if let Some(warning) = &self.watch_warning {
            ui.add(Label::new(muted(warning)).truncate())
                .on_hover_text(warning);
        }
    }

    fn settings(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            heading(ui, "同步设置");
            if self.dirty() {
                ui.label(muted("未保存"));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .add_enabled(!self.busy(), Button::new("还原设置"))
                        .clicked()
                    {
                        self.reset_draft();
                    }
                });
            }
        });
        ui.add_space(8.);
        ui.add_enabled_ui(!self.busy() && !self.auto, |ui| {
            section(ui, icon::FOLDER_SIMPLE, "本地文件夹");
            ui.horizontal(|ui| {
                let width = ui.available_width() - 120.;
                ui.add(
                    TextEdit::singleline(&mut self.root)
                        .hint_text("输入文件夹的完整路径")
                        .margin(Margin::symmetric(6, 5))
                        .desired_width(width),
                );
                if ui
                    .add_sized(
                        [ui.available_width(), CONTROL],
                        Button::new((icon::FOLDER_OPEN, "浏览…")),
                    )
                    .clicked()
                {
                    self.submit(Job::PickFolder);
                }
            });
            ui.label(muted(
                "同步此目录内的文件。可用根目录的 .nkgignore 排除不需要同步的内容。",
            ));
            rule(ui);
            section(ui, icon::CLOUD, "服务器连接");
            let spacing = ui.spacing().item_spacing.x;
            ui.spacing_mut().item_spacing.x = 14.;
            ui.columns(2, |cols| {
                if field(
                    &mut cols[0],
                    "服务器地址",
                    &mut self.draft.server,
                    "https://sync.example.com",
                    false,
                ) && self
                    .profile
                    .as_ref()
                    .is_some_and(|cfg| cfg.token == self.draft.token)
                {
                    self.draft.token.clear();
                }
                field(
                    &mut cols[1],
                    "同步库",
                    &mut self.draft.vault,
                    "英文字母、数字、- 或 _",
                    false,
                );
            });
            ui.add_space(2.);
            ui.columns(2, |cols| {
                field(
                    &mut cols[0],
                    "设备名（可选）",
                    &mut self.draft.device,
                    "留空使用本机名称",
                    false,
                );
                field(
                    &mut cols[1],
                    "访问令牌",
                    &mut self.draft.token,
                    "粘贴个人访问令牌",
                    true,
                );
            });
            ui.spacing_mut().item_spacing.x = spacing;
            ui.label(muted("多台电脑可共用同一令牌。设备名仅用于区分版本来源。"));
            rule(ui);
            ui.horizontal(|ui| {
                ui.label(glyph(icon::CLOCK, ui.visuals().hyperlink_color));
                ui.label(RichText::new("检查间隔").size(15.).strong());
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(muted("秒"));
                    ui.add(
                        DragValue::new(&mut self.draft.interval_secs)
                            .range(2..=86400)
                            .speed(1),
                    );
                });
            });
            ui.label(muted(
                "启用自动同步后定时检查云端，本地文件变动时提前检查。",
            ));
        });
        #[cfg(windows)]
        if self.autostart.is_some() {
            ui.add_space(GAP);
            self.autostart_option(ui);
        }
        rule(ui);
        if self.auto {
            ui.label(muted("暂停自动同步后可修改同步目录和连接设置。"));
        } else {
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(
                        !self.busy(),
                        theme::primary(ui, &format!("{}  保存并预览", icon::EYE))
                            .min_size(vec2(128., 32.)),
                    )
                    .clicked()
                {
                    let mut cfg = self.draft.clone();
                    cfg.root = self.root.trim().into();
                    cfg.server = cfg.server.trim().to_owned();
                    cfg.device = cfg.device.trim().to_owned();
                    cfg.vault = cfg.vault.trim().to_owned();
                    cfg.token = cfg.token.trim().to_owned();
                    self.submit(Job::Save(Box::new(cfg)));
                }
                ui.add_space(5.);
                ui.label(muted(
                    "仅检查变更，不执行同步。读取第三方云盘文件可能触发下载。",
                ));
            });
        }
    }

    fn overview(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            heading(ui, "同步概览");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if self.protected() {
                    if ui
                        .add_enabled(!self.busy(), theme::primary(ui, "确认批量删除…"))
                        .clicked()
                    {
                        self.confirm = Some(Confirm::Delete {
                            report: Arc::clone(&self.latest.as_ref().unwrap().data),
                            typed: String::new(),
                        });
                    }
                } else if self.reviewed
                    && ui
                        .add_enabled(
                            self.can_sync(),
                            theme::primary(ui, &format!("{}  立即同步", icon::ARROWS_CLOCKWISE)),
                        )
                        .clicked()
                {
                    self.submit(Job::Sync);
                }
                let button = if self.auto {
                    Button::new("暂停并预览")
                } else if self.reviewed {
                    Button::new("重新预览")
                } else {
                    theme::primary(ui, &format!("{}  预览变更", icon::EYE))
                };
                if ui.add_enabled(!self.busy(), button).clicked() {
                    self.submit(Job::Preview);
                }
            });
        });
        ui.horizontal(|ui| {
            ui.label(glyph(icon::FOLDER_OPEN, ui.visuals().weak_text_color()));
            ui.add(Label::new(muted(&self.root)).truncate());
        });
        ui.add_space(6.);
        if let Some(last) = &self.latest {
            let data = &last.data;
            ui.horizontal(|ui| {
                ui.label(muted(if last.preview {
                    "待同步变更"
                } else {
                    "上次同步"
                }));
                ui.label(muted(&last.at));
                if last.preview {
                    ui.colored_label(ui.visuals().hyperlink_color, "仅预览");
                }
            });
            ui.columns(4, |cols| {
                for (col, (name, symbol, count)) in cols.iter_mut().zip([
                    ("上传", icon::CLOUD_ARROW_UP, data.uploaded),
                    ("下载", icon::CLOUD_ARROW_DOWN, data.downloaded),
                    ("删除", icon::TRASH, data.deleted),
                    ("冲突", icon::WARNING, data.conflicts),
                ]) {
                    Frame::new()
                        .fill(col.visuals().faint_bg_color)
                        .corner_radius(theme::RADIUS)
                        .inner_margin(10)
                        .show(col, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                let color = if count > 0 {
                                    ui.visuals().hyperlink_color
                                } else {
                                    ui.visuals().weak_text_color()
                                };
                                ui.label(glyph(symbol, color));
                                ui.label(muted(name));
                            });
                            ui.label(RichText::new(count.to_string()).size(22.).strong());
                        });
                }
            });
            if self.protected() {
                ui.colored_label(
                    ui.visuals().warn_fg_color,
                    "已拦截批量删除，请核对下方预览。未经确认不会执行。",
                );
            }
        } else {
            ui.label(muted("先预览两端的变更，再选择立即同步或开启自动同步。"));
        }
        rule(ui);
        let preview = self.latest.as_ref().filter(|s| s.preview);
        ui.horizontal(|ui| {
            if preview.is_some() {
                ui.selectable_value(&mut self.show_preview, true, "变更预览");
            }
            ui.selectable_value(&mut self.show_preview, false, "同步记录");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if !self.show_preview {
                    ui.label(muted("本次运行 · 最近 500 条"));
                }
            });
        });
        let events = preview
            .filter(|_| self.show_preview)
            .map(|s| &s.data.events);
        let len = events.map_or(self.records.len(), Vec::len);
        if len == 0 {
            ui.add_space(20.);
            ui.vertical_centered(|ui| {
                ui.label(
                    RichText::new(if events.is_some() {
                        icon::CLOUD_CHECK
                    } else {
                        icon::LIST_BULLETS
                    })
                    .size(28.)
                    .weak(),
                );
                ui.label(muted(if events.is_some() {
                    "两端没有待同步的变更"
                } else {
                    "本次运行暂无同步记录"
                }));
            });
        }
        ScrollArea::vertical()
            .id_salt(("sync-activity", self.show_preview))
            .auto_shrink([false, false])
            .overlay(ui)
            .show_rows(CONTROL, len, |ui, rows| {
                for index in rows {
                    ui.horizontal(|ui| {
                        ui.set_height(CONTROL);
                        let text = if let Some(events) = events {
                            &events[index]
                        } else {
                            let (at, text) = &self.records[index];
                            ui.label(muted(at));
                            text
                        };
                        ui.add(Label::new(text.as_str()).truncate())
                            .on_hover_text(text);
                    });
                }
            });
    }

    fn history(&mut self, ui: &mut Ui) {
        if self.files.history_preview.is_some() {
            self.history_content(ui);
            return;
        }
        heading(ui, "版本历史");
        ui.add_space(7.);
        ui.label(muted(
            "输入文件相对于同步目录的路径，也可以查询已删除的文件。",
        ));
        ui.add_enabled_ui(!self.busy(), |ui| {
            ui.horizontal(|ui| {
                let width = ui.available_width() - 114.;
                let input = ui.add(
                    TextEdit::singleline(&mut self.query)
                        .hint_text("例如：笔记/读书.md")
                        .margin(Margin::symmetric(6, 5))
                        .desired_width(width),
                );
                if input.changed() {
                    self.versions = None;
                }
                let search = ui.add_enabled(
                    !self.query.trim().is_empty(),
                    theme::primary(ui, &format!("{}  查询", icon::MAGNIFYING_GLASS))
                        .min_size(vec2(ui.available_width(), CONTROL)),
                );
                if search.clicked()
                    || search.enabled()
                        && input.lost_focus()
                        && ui.input(|i| i.key_pressed(Key::Enter))
                {
                    self.query = self.query.trim().replace('\\', "/");
                    self.versions = None;
                    self.submit(Job::History(self.query.clone()));
                }
            });
        });
        rule(ui);
        let Some(entries) = &self.versions else {
            return;
        };
        let Some(latest) = entries.first() else {
            ui.label(muted("没有找到这个文件的历史版本。"));
            return;
        };
        ui.label(muted(format!(
            "共 {} 个版本  ·  恢复会在云端生成新版本，下次同步时更新本地。",
            entries.len()
        )));
        let ready = !self.busy();
        let mut preview = None;
        ScrollArea::vertical()
            .id_salt("sync-versions")
            .auto_shrink([false, false])
            .overlay(ui)
            .show_rows(CONTROL, entries.len(), |ui, rows| {
                for i in rows {
                    let version = &entries[i];
                    ui.horizontal(|ui| {
                        ui.add_sized(
                            [64., CONTROL],
                            Label::new(format!("#{}", version.rev)).truncate(),
                        );
                        if let Some(date) = DateTime::from_timestamp(version.time, 0) {
                            ui.label(muted(
                                date.with_timezone(&Local)
                                    .format("%Y-%m-%d %H:%M:%S")
                                    .to_string(),
                            ));
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if i == 0 {
                                ui.colored_label(ui.visuals().hyperlink_color, "当前");
                            } else if version.hash.is_some()
                                && ui.add_enabled(ready, Button::new("恢复")).clicked()
                            {
                                self.confirm = Some(Confirm::Restore {
                                    rev: version.rev,
                                    base: latest.rev,
                                });
                            }
                            if version.hash.is_some()
                                && ui.button(icon::EYE).on_hover_text("预览此版本").clicked()
                            {
                                preview = Some(version.clone());
                            }
                            ui.label(muted(if version.hash.is_some() {
                                bytes(version.size)
                            } else {
                                "已删除".into()
                            }));
                            ui.add(Label::new(version.device.as_str()).truncate());
                        });
                    });
                }
            });
        if let Some(version) = preview {
            self.open_version(ui.ctx(), version);
        }
    }

    fn confirmation(&mut self, ctx: &Context) {
        let Some(confirm) = &mut self.confirm else {
            return;
        };
        let mut job = None;
        let result = Modal::new(Id::unique("sync-confirmation")).show(ctx, |ui| {
            ui.set_width(380.);
            let (label, ready) = match confirm {
                Confirm::Delete { report, typed } => {
                    section(ui, icon::WARNING, "确认批量删除");
                    ui.label(format!("本次双向同步将删除 {} 个文件，删除可能传播到其他设备。请核对预览后输入删除数量。", report.deleted));
                    ui.add(
                        TextEdit::singleline(typed)
                            .hint_text("输入文件数量")
                            .margin(Margin::symmetric(6, 5))
                            .desired_width(ui.available_width()),
                    );
                    (
                        "仅本次允许删除并同步",
                        typed.trim() == report.deleted.to_string(),
                    )
                }
                Confirm::Restore { rev, base } => {
                    section(ui, icon::ARROW_COUNTER_CLOCKWISE, "恢复云端版本");
                    ui.label(&self.query);
                    ui.label(format!("将版本 #{rev} 的内容作为新版本发布，替代当前版本 #{base}。其他设备将在同步时收到此变更。"));
                    ("确认恢复", true)
                }
            };
            ui.add_space(6.);
            ui.horizontal(|ui| {
                if ui.button("取消").clicked() {
                    ui.close();
                }
                if ui
                    .add_enabled(
                        ready && !self.auto_running && self.pending.is_none() && !self.quitting,
                        theme::primary(ui, label),
                    )
                    .clicked()
                {
                    job = Some(match confirm {
                        Confirm::Delete { report, .. } => Job::ConfirmDeletes(Arc::clone(report)),
                        Confirm::Restore { rev, base } => Job::Restore {
                            rev: *rev,
                            base: *base,
                        },
                    });
                }
            });
        });
        if result.should_close() || job.is_some() {
            self.confirm = None;
        }
        if let Some(job) = job {
            self.submit(job);
        }
    }
}
