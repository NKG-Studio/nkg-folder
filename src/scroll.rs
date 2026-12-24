use egui::{Id, LayerId, Rect, ScrollArea, Sense, Ui, scroll_area::ScrollAreaOutput};
use std::time::Duration;

const EDGE: f32 = 12.;
const HOLD: f64 = 0.45;

fn visibility(ui: &Ui, id: Id, near: bool, moving: bool) -> f32 {
    let now = ui.input(|i| i.time);
    let until = if moving {
        ui.data_mut(|d| d.insert_temp(id, now + HOLD));
        now + HOLD
    } else {
        ui.data(|d| d.get_temp::<f64>(id)).unwrap_or(0.)
    };
    if !near && until > now {
        ui.ctx()
            .request_repaint_after(Duration::from_secs_f64(until - now));
    }
    let show = near || until > now;
    ui.ctx()
        .animate_bool_with_time(id, show, if show { 0.12 } else { 0.22 })
}

// Leave hit testing, wheel consumption, dragging and virtual rows to egui.
// The previous viewport bounds keep adjacent lists independent even if they
// share a parent Ui and one of them is shorter than the available height.
fn fading<R>(
    ui: &mut Ui,
    draw: impl FnOnce(&mut Ui) -> ScrollAreaOutput<R>,
) -> ScrollAreaOutput<R> {
    let id = ui.next_auto_id().with("scroll-fade");
    let previous = ui.data(|d| d.get_temp::<(Rect, egui::Vec2)>(id));
    let (rect, overflow) = previous.unwrap_or((ui.available_rect_before_wrap(), egui::Vec2::ZERO));
    let over = ui.rect_contains_pointer(rect);
    let (near, moving) = ui.input(|i| {
        let near = over
            && i.pointer.hover_pos().is_some_and(|p| {
                (overflow.y > 0. && p.x >= rect.right() - EDGE)
                    || (overflow.x > 0. && p.y >= rect.bottom() - EDGE)
            });
        (near, over && i.smooth_scroll_delta() != egui::Vec2::ZERO)
    });
    let alpha = visibility(ui, id.with("handle"), near, moving);
    let original = ui.spacing().scroll;
    let dragging = ui.ctx().dragged_id().is_some();
    let style = &mut ui.spacing_mut().scroll;
    style.dormant_handle_opacity = original.active_handle_opacity * alpha;
    style.active_handle_opacity = style.dormant_handle_opacity;
    if !dragging {
        style.interact_handle_opacity *= alpha;
    }
    let out = draw(ui);
    ui.spacing_mut().scroll = original;
    let bounds = (out.inner_rect, out.content_size - out.inner_rect.size());
    if previous != Some(bounds) {
        ui.data_mut(|d| d.insert_temp(id, bounds));
    }
    out
}

pub(crate) struct Overlay<'a> {
    area: ScrollArea,
    ui: &'a mut Ui,
}

pub(crate) trait Floating {
    fn overlay(self, ui: &mut Ui) -> Overlay<'_>;
}

impl Floating for ScrollArea {
    fn overlay(self, ui: &mut Ui) -> Overlay<'_> {
        Overlay { area: self, ui }
    }
}

impl Overlay<'_> {
    pub fn show<R>(self, draw: impl FnOnce(&mut Ui) -> R) -> ScrollAreaOutput<R> {
        fading(self.ui, |ui| self.area.show(ui, draw))
    }

    pub fn show_rows<R>(
        self,
        height: f32,
        len: usize,
        draw: impl FnOnce(&mut Ui, std::ops::Range<usize>) -> R,
    ) -> ScrollAreaOutput<R> {
        fading(self.ui, |ui| self.area.show_rows(ui, height, len, draw))
    }

    pub fn show_viewport<R>(self, draw: impl FnOnce(&mut Ui, Rect) -> R) -> ScrollAreaOutput<R> {
        fading(self.ui, |ui| self.area.show_viewport(ui, draw))
    }
}

#[derive(Clone, Copy)]
pub(crate) struct TabBounds {
    pub rect: Rect,
    pub clipped: Rect,
    pub layer: LayerId,
}

#[cfg(test)]
#[test]
fn scrolling_or_approaching_the_edge_reveals_an_overlay_without_reflow() {
    use egui::{Event, PointerButton, RawInput, Shape, pos2, vec2};
    let ctx = egui::Context::default();
    crate::theme::Theme::Resa.apply(&ctx);
    let screen = Rect::from_min_size(egui::Pos2::ZERO, vec2(340., 240.));
    let mut time = 0.;
    let mut frame = |events| {
        time += 1. / 60.;
        let mut offset = 0.;
        let output = crate::test_frame(
            &ctx,
            RawInput {
                time: Some(time),
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ui| {
                let out = ScrollArea::vertical()
                    .auto_shrink([false; 2])
                    .overlay(ui)
                    .show(|ui| ui.set_min_height(1200.));
                assert_eq!(out.inner_rect, screen);
                offset = out.state.clamped_offset().y;
            },
        );
        let alpha = output
            .shapes
            .iter()
            .filter_map(|item| match &item.shape {
                Shape::Rect(r) if r.rect.width() <= 8. && r.rect.height() >= 20. => {
                    Some(r.fill.a())
                }
                _ => None,
            })
            .max()
            .unwrap_or(0);
        (offset, alpha)
    };
    let edge = pos2(337., 22.);
    let button = |pos, pressed| Event::PointerButton {
        pos,
        pressed,
        button: PointerButton::Primary,
        modifiers: Default::default(),
    };
    frame(vec![Event::PointerMoved(screen.center())]);
    for _ in 0..20 {
        assert_eq!(frame(vec![]).1, 0);
    }
    frame(vec![Event::PointerMoved(edge)]);
    let early = frame(vec![]).1;
    for _ in 0..12 {
        frame(vec![]);
    }
    assert!(frame(vec![]).1 > early);
    frame(vec![button(edge, true)]);
    frame(vec![Event::PointerMoved(screen.center())]);
    let (offset, alpha) = frame(vec![]);
    assert!(offset > 0. && alpha > 0);
    frame(vec![button(screen.center(), false)]);
    for _ in 0..30 {
        frame(vec![]);
    }
    assert_eq!(frame(vec![]).1, 0);
    frame(vec![Event::MouseWheel {
        source: egui::MouseWheelSource::Unknown,
        unit: egui::MouseWheelUnit::Point,
        delta: vec2(0., -40.),
        modifiers: Default::default(),
        phase: egui::TouchPhase::Move,
    }]);
    for _ in 0..15 {
        frame(vec![]);
    }
    let (rolled, alpha) = frame(vec![]);
    assert!(rolled > offset && alpha > 0);
    for _ in 0..90 {
        frame(vec![]);
    }
    assert_eq!(frame(vec![]).1, 0);
}

// egui_dock's built-in bar reserves a row. Use the existing margin below the
// tabs instead, leaving wheel scrolling and tab movement to DockArea.
pub(crate) fn tabs(ui: &mut Ui, dock: &mut egui_dock::DockState<crate::model::Pane>) {
    for (path, leaf) in dock.iter_leaves_mut() {
        let (Some(first), Some(last)) = (leaf.tabs.first(), leaf.tabs.last()) else {
            continue;
        };
        let bounds = |pane: &crate::model::Pane| {
            ui.data(|d| d.get_temp::<TabBounds>(Id::unique(("tab-bounds", pane.id))))
        };
        let (Some(first), Some(last)) = (bounds(first), bounds(last)) else {
            continue;
        };
        let width = last.rect.right() - first.rect.left();
        let visible = last.clipped.right() - first.clipped.left();
        let overflow = width - visible;
        if leaf.collapsed || first.layer != last.layer || visible <= 0. || overflow <= 1. {
            continue;
        }
        let track = Rect::from_min_size(first.clipped.left_bottom(), egui::vec2(visible, 6.));
        let id = ui.scope_id().with(("tab-scroll", path));
        let mut strip = ui.new_child(egui::UiBuilder::new().layer_id(first.layer).max_rect(track));
        strip.set_clip_rect(track);
        let style = ui.spacing().scroll;
        let length = (visible * visible / width)
            .max(style.handle_min_length)
            .min(visible);
        let travel = visible - length;
        if travel <= 0. {
            continue;
        }
        let thumb = |offset: f32| {
            Rect::from_min_size(
                track.left_top() + egui::vec2(travel * (-offset / overflow).clamp(0., 1.), 0.),
                egui::vec2(length, track.height()),
            )
        };
        let handle = strip.interact(thumb(leaf.scroll), id, Sense::drag());
        let hover = strip.rect_contains_pointer(track);
        let over_tabs = ui.ctx().rect_contains_pointer(
            first.layer,
            Rect::from_min_max(first.clipped.left_top(), last.clipped.right_bottom()),
        );
        let scroll = ui.input(|i| i.smooth_scroll_delta());
        let delta = scroll.x + scroll.y;
        let old = leaf.scroll;
        if handle.dragged() {
            leaf.scroll -= handle.drag_delta().x * overflow / travel;
        } else if hover {
            leaf.scroll += delta;
        }
        leaf.scroll = leaf.scroll.clamp(-overflow, 0.);
        if old != leaf.scroll {
            ui.ctx().request_repaint();
        }
        let active = handle.hovered() || handle.dragged();
        let alpha = visibility(
            ui,
            id,
            active || hover || over_tabs,
            delta != 0. && (over_tabs || hover),
        );
        if alpha > 0. {
            let opacity = if active {
                style.interact_handle_opacity
            } else {
                style.active_handle_opacity
            };
            strip.painter().rect_filled(
                thumb(leaf.scroll).shrink2(egui::vec2(0., if active { 0. } else { 1. })),
                3.,
                ui.visuals().text_color().gamma_multiply(alpha * opacity),
            );
        }
    }
}
