use super::*;
use egui::{Color32, Sense, Stroke, StrokeKind};

const LIMIT: usize = 256;
const OTHER: Color32 = Color32::from_rgb(68, 75, 91);
const COLORS: [Color32; 8] = [
    Color32::from_rgb(140, 77, 52),
    Color32::from_rgb(48, 97, 113),
    Color32::from_rgb(89, 77, 128),
    Color32::from_rgb(44, 106, 93),
    Color32::from_rgb(61, 82, 125),
    Color32::from_rgb(133, 65, 88),
    Color32::from_rgb(77, 102, 68),
    Color32::from_rgb(122, 97, 56),
];

// Split the longer side near half the cumulative weight. The sorted tail is
// represented by one tile; neither layout nor hit testing walks the whole directory.
fn split(rect: Rect, sums: &[f64], tiles: &mut [Rect]) {
    if tiles.len() == 1 {
        tiles[0] = rect;
        return;
    }
    let last = sums[tiles.len()];
    let middle = (sums[0] + last) * 0.5;
    let mut k = sums.partition_point(|&s| s < middle).min(tiles.len() - 1);
    if k > 1 && middle - sums[k - 1] < sums[k] - middle {
        k -= 1;
    }
    let fraction = ((sums[k] - sums[0]) / (last - sums[0])) as f32;
    let axis = usize::from(rect.height() > rect.width());
    let (mut a, mut b) = (rect, rect);
    a.max[axis] = rect.min[axis] + fraction * rect.size()[axis];
    b.min[axis] = a.max[axis];
    let (left, right) = tiles.split_at_mut(k);
    split(a, &sums[..=k], left);
    split(b, &sums[k..], right);
}

#[derive(Default, Clone, Copy)]
pub(super) struct Focus {
    directory: usize,
    first: usize,
    remaining: u64,
}

#[derive(Default)]
struct Interaction {
    select: Option<(usize, usize)>,
    zoom: Option<Focus>,
    locate: Option<(PathBuf, bool)>,
    load: Vec<(usize, usize, usize)>,
}

impl TreeView {
    // Group offsets refer to the old sort order. Keep valid directory zooms only.
    pub(super) fn reset_focus(&mut self) {
        self.trail
            .retain(|f| f.first == 0 && self.branches.contains_key(&f.directory));
        if self.focus.first != 0 || !self.branches.contains_key(&self.focus.directory) {
            self.focus = self.trail.pop().unwrap_or_default();
        }
    }
    fn draw_branch(
        &self,
        ui: &mut egui::Ui,
        map: Rect,
        focus: Focus,
        action: &mut Interaction,
        color: usize,
    ) {
        let id = focus.directory;
        let branch = &self.branches[&id];
        let rows = &branch.rows[focus.first..];
        let total = if focus.first == 0 {
            branch.stats.allocated
        } else {
            focus.remaining
        };
        if branch.loading || rows.is_empty() || rows[0].stats.allocated == 0 {
            if map.width() > 120. && map.height() > 24. {
                ui.painter().text(
                    map.center(),
                    Align2::CENTER_CENTER,
                    if branch.loading {
                        "正在读取…"
                    } else {
                        "没有占用空间的项目"
                    },
                    FontId::proportional(14.),
                    ui.visuals().weak_text_color(),
                );
            }
            return;
        }
        // Always expose some real entries, even when every file is smaller than a pixel.
        let mut sums = [0.; LIMIT + 2];
        let mut used = 0u64;
        let mut n = 0;
        for entry in rows.iter().take(LIMIT) {
            let weight = entry.stats.allocated;
            if weight == 0 || (n > 0 && weight as f64 * (map.area() as f64) < total as f64 * 90.) {
                break;
            }
            used = used.saturating_add(weight);
            sums[n + 1] = used as f64;
            n += 1;
        }
        let mut count = n;
        if rows.get(n).is_some_and(|e| e.stats.allocated > 0) && total > used {
            count += 1;
            sums[count] = total as f64;
        }
        let mut tiles = [Rect::NOTHING; LIMIT + 1];
        split(map, &sums[..=count], &mut tiles[..count]);
        for (i, tile) in tiles[..count].iter().enumerate() {
            let rect = tile.shrink(1.5);
            if !rect.is_positive() {
                continue;
            }
            let row = i + focus.first;
            let painter = ui.painter_at(rect);
            if i == n {
                let response =
                    ui.interact(rect, ui.scope_id().with(("group", id, row)), Sense::click());
                painter.rect_filled(rect, crate::theme::RADIUS, OTHER);
                if rect.width() > 50. && rect.height() > 20. {
                    painter.text(
                        rect.left_center() + vec2(6., 0.),
                        Align2::LEFT_CENTER,
                        format!("其余 {} 项 · {}", rows.len() - n, size(total - used)),
                        FontId::proportional(13.),
                        Color32::WHITE,
                    );
                }
                if response.clicked() {
                    action.zoom = Some(Focus {
                        directory: id,
                        first: row,
                        remaining: total - used,
                    });
                }
                response.on_hover_text("点击查看其余项目，合并区域不能删除");
                continue;
            }
            let entry = &rows[i];
            let child = entry.id;
            let nested = child.is_some() && rect.width() >= 76. && rect.height() >= 58.;
            let index = (color + i) % COLORS.len();
            let fill = COLORS[index];
            painter.rect_filled(
                rect,
                crate::theme::RADIUS,
                if nested {
                    fill.gamma_multiply(0.55)
                } else {
                    fill
                },
            );
            let mut header = rect;
            if nested {
                header.max.y = rect.top() + 24.;
                painter.rect_filled(header, crate::theme::RADIUS, fill);
            }
            let response = ui.interact(
                header,
                ui.scope_id().with(("disk-tile", id, row)),
                Sense::click(),
            );
            let selected = self.selected == Some((id, row));
            let hovered = response.hovered();
            if response.clicked() || response.secondary_clicked() {
                action.select = Some((id, row));
            }
            let path = || branch.path.join(&entry.path);
            if response.double_clicked() {
                if let Some(directory) = child {
                    action.zoom = Some(Focus {
                        directory,
                        ..Default::default()
                    });
                } else {
                    action.locate = Some((path(), false));
                }
            }
            entry_menu(response, entry, path, &mut action.locate);
            if header.width() >= 34. && header.height() >= 18. {
                let large = !nested && rect.width() >= 165. && rect.height() >= 90.;
                let pad = if large { 7. } else { 5. };
                let label = entry.path.to_string_lossy();
                let mut text = header;
                if nested && header.width() >= 140. {
                    text.max.x -= 78.;
                    painter.text(
                        header.right_center() - vec2(6., 0.),
                        Align2::RIGHT_CENTER,
                        size(entry.stats.allocated),
                        FontId::proportional(12.),
                        Color32::WHITE,
                    );
                }
                let pos = if nested {
                    header.left_center() + vec2(6., 0.)
                } else {
                    header.min + vec2(pad, pad)
                };
                ui.painter_at(text).text(
                    pos,
                    if nested {
                        Align2::LEFT_CENTER
                    } else {
                        Align2::LEFT_TOP
                    },
                    label,
                    FontId::proportional(if large { 18. } else { 13. }),
                    Color32::WHITE,
                );
                if !nested && header.height() >= 48. && header.width() >= 65. {
                    painter.text(
                        header.left_bottom() + vec2(pad, -pad),
                        Align2::LEFT_BOTTOM,
                        size(entry.stats.allocated),
                        FontId::proportional(if large { 20. } else { 12. }),
                        Color32::WHITE,
                    );
                }
                if large {
                    painter.text(
                        pos + vec2(0., 24.),
                        Align2::LEFT_TOP,
                        format!("{:.1}%", entry.stats.allocated as f64 * 100. / sums[count]),
                        FontId::proportional(14.),
                        Color32::from_white_alpha(210),
                    );
                }
            }
            if nested && let Some(directory) = child {
                let inner = Rect::from_min_max(
                    pos2(rect.left() + 2., header.bottom() + 1.),
                    rect.max - vec2(2., 2.),
                );
                if self.branches.contains_key(&directory) {
                    self.draw_branch(
                        ui,
                        inner,
                        Focus {
                            directory,
                            ..Default::default()
                        },
                        action,
                        index + 1,
                    );
                } else {
                    action.load.push((id, row, directory));
                }
            }
            if selected || hovered {
                painter.rect_stroke(
                    rect,
                    crate::theme::RADIUS,
                    Stroke::new(
                        if selected { 2.5 } else { 1.5 },
                        if selected {
                            Color32::from_rgb(255, 151, 95)
                        } else {
                            Color32::WHITE
                        },
                    ),
                    StrokeKind::Inside,
                );
            }
        }
    }
}

impl DiskUsage {
    pub(super) fn map_controls(&mut self, ui: &mut egui::Ui, enabled: bool, compact: bool) {
        let tree = &mut self.tree;
        if !tree.trail.is_empty() {
            if ui.button("上一级").clicked() {
                tree.focus = tree.trail.pop().unwrap();
                tree.selected = None;
            }
            if ui
                .button(if compact {
                    "根目录"
                } else {
                    "回到根目录"
                })
                .clicked()
            {
                tree.focus = Focus::default();
                tree.trail.clear();
                tree.selected = None;
            }
        }
        let can_delete = enabled && tree.selected.is_some();
        let delete = ui
            .add_enabled(
                can_delete,
                egui::Button::new(
                    egui::RichText::new("永久删除").color(ui.visuals().error_fg_color),
                ),
            )
            .on_hover_text("Delete · 不经过回收站，确认后永久删除")
            .clicked()
            || (can_delete
                && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Delete)));
        if delete && let Some((parent, row)) = tree.selected {
            let branch = &tree.branches[&parent];
            let path = branch.path.join(&branch.rows[row].path);
            match crate::files::file_identity(&path) {
                Ok(identity) => {
                    self.confirmation = Some(Confirmation {
                        parent,
                        row,
                        path,
                        identity,
                    })
                }
                Err(error) => self.notice = error,
            }
        }
    }

    pub(super) fn map_status(&self) -> Option<String> {
        let tree = &self.tree;
        if let Some((parent, row)) = tree.selected {
            let branch = &tree.branches[&parent];
            let entry = &branch.rows[row];
            Some(format!(
                "{} {}   {}",
                if entry.id.is_some() {
                    "目录"
                } else {
                    "文件"
                },
                size(entry.stats.allocated),
                display_path(&branch.path.join(&entry.path))
            ))
        } else {
            tree.branches
                .get(&tree.focus.directory)
                .map(|branch| display_path(&branch.path))
        }
    }

    pub(super) fn treemap(&mut self, ui: &mut egui::Ui, height: f32) -> Option<(PathBuf, bool)> {
        let tree = &mut self.tree;
        let (map, _) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
        let mut action = Interaction::default();
        tree.draw_branch(ui, map, tree.focus, &mut action, 0);
        if let Some((id, row)) = action.select {
            if tree.pending.is_none() {
                self.notice.clear();
            }
            tree.selected = Some((id, row));
            if let Some(child) = tree.branches[&id].rows[row].id
                && action.zoom.is_some()
            {
                tree.load(id, row, child, self.session.as_ref().unwrap());
            }
            ui.ctx().request_repaint();
        }
        if let Some(focus) = action.zoom {
            tree.trail.push(tree.focus);
            tree.focus = focus;
            tree.selected = None;
            ui.ctx().request_repaint();
        } else if !action.load.is_empty() {
            let pending = tree.branches.values().filter(|b| b.loading).count();
            for (id, row, child) in action.load.into_iter().take(8usize.saturating_sub(pending)) {
                tree.load(id, row, child, self.session.as_ref().unwrap());
            }
        }
        action.locate
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn areas_match_allocations_without_overlap() {
        let mut tiles = [Rect::NOTHING; 5];
        for size in [vec2(720., 400.), vec2(400., 720.)] {
            let bounds = Rect::from_min_size(pos2(19., 17.), size);
            split(bounds, &[0., 50., 70., 85., 90., 100.], &mut tiles);
            for (i, fraction) in [0.5, 0.2, 0.15, 0.05, 0.1].into_iter().enumerate() {
                assert!((tiles[i].area() / bounds.area() - fraction).abs() < 0.00001);
                assert!(bounds.contains_rect(tiles[i]));
                assert!(
                    tiles[..i]
                        .iter()
                        .all(|r| !r.intersect(tiles[i]).is_positive())
                );
            }
        }
    }
}
