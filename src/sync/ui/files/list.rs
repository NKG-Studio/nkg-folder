use super::*;

impl Node {
    pub(super) fn availability_label(&self) -> Option<&'static str> {
        match self {
            Node::Local(i) if !i.is_dir => Some("仅删除本地副本"),
            Node::Cloud { entry, .. } if entry.hash.is_none() => Some("恢复此文件"),
            Node::Cloud { released: true, .. } => Some("取回本地"),
            _ => None,
        }
    }

    pub(super) fn availability(&self) -> FileOp {
        let path = self.path().to_owned();
        match self {
            Node::Cloud { entry, .. } if entry.hash.is_none() => FileOp::Undelete {
                path,
                entries: vec![entry.clone()],
            },
            Node::Cloud { .. } => FileOp::Fetch(path),
            _ => FileOp::Release(path),
        }
    }

    pub(super) fn is_database(&self) -> bool {
        !self.folder()
            && self
                .filename()
                .rsplit_once('.')
                .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("kdbx"))
    }

    fn menu(&self, ui: &mut Ui, writable: bool, ready: bool) -> Option<Command> {
        let mut command = None;
        let mut item = |ui: &mut Ui, label: &str, cmd| {
            if ui.button(label).clicked() {
                ui.close();
                command = Some(cmd);
            }
        };
        item(
            ui,
            if self.folder() {
                "打开目录"
            } else {
                "预览文件"
            },
            Command::Open,
        );
        if matches!(self, Node::Local(_)) {
            if self.is_database() {
                item(ui, "用 KeePass 打开", Command::KeePass);
            } else if self.folder() {
                item(ui, "在资源管理器中打开", Command::Launch);
            } else {
                item(ui, "用默认应用打开", Command::Launch);
            }
            item(ui, "复制到剪贴板  Ctrl+C", Command::Copy);
            if self.folder() && writable && ready {
                item(ui, "粘贴到此文件夹", Command::Paste);
            }
        }
        if ui.button("复制相对路径").clicked() {
            ui.ctx().copy_text(self.path().to_owned());
            ui.close();
        }
        if writable && !self.folder() {
            ui.separator();
            ui.add_enabled_ui(ready, |ui| {
                item(ui, "版本历史", Command::History);
                if matches!(self, Node::Cloud {entry, ..} if entry.hash.is_some()) {
                    item(ui, "添加到虚拟工作区", Command::Pin);
                }
                if let Some(label) = self.availability_label() {
                    item(ui, label, Command::Availability);
                }
                if matches!(self, Node::Local(_)) {
                    item(ui, "重命名…", Command::Rename);
                    item(ui, "删除并同步…", Command::Trash);
                }
            });
        }
        command
    }
}

impl Browser {
    pub(super) fn list(
        &mut self,
        ui: &mut Ui,
        ready: bool,
        drop_target: &mut Option<(Rect, Option<usize>)>,
    ) -> Option<(usize, Command)> {
        let items = self.items.as_ref()?;
        let bounds = ui.available_rect_before_wrap();
        if ui.input(|i| !i.raw.hovered_files.is_empty() || !i.raw.dropped_files.is_empty())
            && ui.rect_contains_pointer(bounds)
        {
            *drop_target = Some((bounds, None));
        }
        let show_time = ui.available_width() >= 495.;
        let show_size = self.source != Source::Trash && ui.available_width() >= 305.;
        let tail = 82. + if show_time { 128. } else { 0. } + if show_size { 70. } else { 0. };
        let ink = ui.visuals().weak_text_color();
        let (header, _) = ui.allocate_exact_size(vec2(ui.available_width(), 20.), Sense::hover());
        let head = |offset, text: &str| {
            ui.painter().text(
                header.right_center() - vec2(offset, 0.),
                Align2::RIGHT_CENTER,
                text,
                FontId::proportional(12.),
                ink,
            );
        };
        ui.painter().text(
            header.left_center() + vec2(6., 0.),
            Align2::LEFT_CENTER,
            format!("名称 · {} 项", self.tree.rows.len()),
            FontId::proportional(12.),
            ink,
        );
        head(10., "同步状态");
        if show_size {
            head(87., "大小");
        }
        if show_time {
            head(
                tail - 121.,
                if self.source == Source::Trash {
                    "删除时间"
                } else {
                    "修改时间"
                },
            );
        }
        if self.tree.rows.is_empty() {
            ui.add_space(22.);
            ui.vertical_centered(|ui| {
                ui.label(muted(if !self.search.trim().is_empty() {
                    "未找到匹配项"
                } else {
                    match self.source {
                        Source::Local => "此目录没有可同步的文件",
                        Source::Cloud => "云端暂无文件",
                        Source::Trash => "云端回收站为空",
                    }
                }));
            });
            return None;
        }
        let mut command = None;
        let searching = !self.search.trim().is_empty();
        let mut scroll = ScrollArea::vertical()
            .id_salt(("file-list", self.source, &self.dir, &self.search))
            .auto_shrink([false, false]);
        if std::mem::take(&mut self.reveal)
            && let Some(n) = self
                .tree
                .rows
                .iter()
                .position(|&(i, _)| Some(i) == self.selected)
        {
            scroll = scroll.vertical_scroll_offset(
                (n as f32 * (ROW_HEIGHT + ui.spacing().item_spacing.y)
                    - ui.available_height() * 0.5)
                    .max(0.),
            );
        }
        scroll
            .overlay(ui)
            .show_rows(ROW_HEIGHT, self.tree.rows.len(), |ui, range| {
                for n in range {
                    let (i, depth) = self.tree.rows[n];
                    let file = &items[i];
                    let path = file.path();
                    let badge = self.tree.badges[i];
                    let name = if searching {
                        relative(path, &self.dir).unwrap()
                    } else {
                        file.filename()
                    };
                    let depth =
                        depth.min(((ui.available_width() - tail - 90.).max(0.) / 16.) as usize);
                    let row = TreeRow {
                        name,
                        directory: file.folder(),
                        depth,
                        virtual_file: false,
                    };
                    let response = tree_row(
                        ui,
                        row,
                        self.selected == Some(i),
                        self.tree.expanded.contains(path) && !searching,
                        tail,
                    );
                    let right = response.rect.right_center();
                    let label = |offset, text: &str, color| {
                        ui.painter().text(
                            right - vec2(offset, 0.),
                            Align2::RIGHT_CENTER,
                            text,
                            FontId::proportional(12.),
                            color,
                        );
                    };
                    let color = badge.color(ui);
                    label(10., badge.label(), color);
                    ui.painter().circle_filled(right - vec2(67., 0.), 3., color);
                    if show_size && !file.folder() {
                        label(87., &bytes(file.size()), ink);
                    }
                    if show_time
                        && file.time() > 0
                        && let Some(t) = DateTime::from_timestamp(file.time(), 0)
                    {
                        label(
                            tail - 121.,
                            &t.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string(),
                            ink,
                        );
                    }
                    if drop_target.is_some() && file.folder() && response.contains_pointer() {
                        *drop_target = Some((response.rect, Some(i)));
                    }
                    if response.clicked() {
                        let on_arrow = response
                            .interact_pointer_pos()
                            .is_some_and(|p| p.x < response.rect.left() + depth as f32 * 16. + 21.);
                        let action = if file.folder() && on_arrow && !searching {
                            Command::Expand
                        } else if !file.folder() && self.source == Source::Local {
                            if response.double_clicked() && self.selected == Some(i) {
                                if file.is_database() {
                                    Command::KeePass
                                } else {
                                    Command::Launch
                                }
                            } else {
                                Command::PreviewOnClick
                            }
                        } else if !file.folder() || response.double_clicked() || on_arrow {
                            Command::Open
                        } else {
                            Command::Select
                        };
                        command = Some((i, action));
                    }
                    response.context_menu(|ui| {
                        if let Some(action) = file.menu(ui, self.offline.is_none(), ready) {
                            command = Some((i, action));
                        }
                    });
                    response.on_hover_ui(|ui| {
                        ui.label(path);
                        ui.colored_label(color, badge.label());
                        if file.folder() {
                            ui.weak("单击箭头展开，双击打开目录");
                        } else if self.source != Source::Trash {
                            ui.weak(bytes(file.size()));
                            if self.source == Source::Local {
                                ui.weak("单击预览，双击打开 · Ctrl+C 复制文件");
                            }
                        }
                    });
                }
            });
        command
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nkg_client::browser::Item;

    #[test]
    fn explorer_drop_uses_folder_or_current_directory_without_moving_sources() {
        let ctx = Context::default();
        let items = vec![Node::Local(Item {
            path: "notes/art".into(),
            is_dir: true,
            size: 0,
            time: 0,
        })];
        let mut browser = Browser {
            dir: "notes".into(),
            items: Some(items),
            ..Default::default()
        };
        let items = browser.items.as_ref().unwrap();
        browser.tree.index(items, browser.sort);
        browser.tree.annotate(items, Source::Local, false, None);
        browser.filter();
        let mut point = Pos2::ZERO;
        let mut jobs = Vec::new();
        for dest in [Some("notes/art"), Some("notes"), None] {
            for drop in [false, true] {
                let mut input = RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(620., 370.))),
                    events: vec![egui::Event::PointerMoved(point)],
                    ..Default::default()
                };
                if drop {
                    input.modifiers.shift = true;
                    for path in ["C:/source.txt", "C:/game-dev-study-4"] {
                        input.dropped_files.push(DroppedFile {
                            path: Some(path.into()),
                            ..Default::default()
                        });
                    }
                }
                let _ = ctx.run_ui(input, |ui| {
                    if !drop {
                        point = ui.cursor().min
                            + vec2(90., if dest == Some("notes/art") { 37. } else { 160. });
                    }
                    let mut target = None;
                    browser.list(ui, true, &mut target);
                    if let Some(job) = browser.copy_job(ui, target, None, true).unwrap() {
                        jobs.push(job);
                    }
                });
            }
            let Some(Job::Copy { sources, dir }) = jobs.pop() else {
                panic!("expected copy")
            };
            assert!(jobs.is_empty());
            assert_eq!(dir, dest.unwrap_or("notes"));
            assert_eq!(
                sources,
                [
                    std::path::PathBuf::from("C:/source.txt"),
                    "C:/game-dev-study-4".into()
                ]
            );
            if dest == Some("notes") {
                browser.tree.rows.clear();
            }
        }
    }
}
