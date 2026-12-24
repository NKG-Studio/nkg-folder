use eframe::egui::{self, Color32, Stroke};
use serde::{Deserialize, Serialize};

pub(crate) const RADIUS: egui::CornerRadius = egui::CornerRadius::same(5);
pub(crate) const TINT: Color32 = Color32::from_rgba_unmultiplied_const(44, 48, 60, 178);
const INK: Color32 = Color32::from_rgb(23, 24, 29);

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Theme {
    #[default]
    Resa,
    Vscode,
    Mocha,
    Nord,
    Light,
}

impl Theme {
    pub const ALL: [Self; 5] = [
        Self::Resa,
        Self::Vscode,
        Self::Mocha,
        Self::Nord,
        Self::Light,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Resa => "Resa",
            Self::Vscode => "VS Code 深色",
            Self::Mocha => "Catppuccin Mocha",
            Self::Nord => "Nord",
            Self::Light => "浅色",
        }
    }

    pub fn apply(self, ctx: &egui::Context) {
        let (base, panel, surface, input, hover, selected, text, muted, accent, border) = match self
        {
            Self::Resa => (
                egui::Theme::Dark,
                0x2c303c,
                0x2c303c,
                0x1e212b,
                0x393e4b,
                0x503b35,
                0xebedf4,
                0xa5aab9,
                0xff975f,
                0xffffff,
            ),
            Self::Vscode => (
                egui::Theme::Dark,
                0x181818,
                0x1f1f1f,
                0x252526,
                0x303031,
                0x264f78,
                0xcccccc,
                0x92969d,
                0x4daafc,
                0x303033,
            ),
            Self::Mocha => (
                egui::Theme::Dark,
                0x181825,
                0x1e1e2e,
                0x242436,
                0x313244,
                0x45475a,
                0xcdd6f4,
                0x9399b2,
                0x89b4fa,
                0x313244,
            ),
            Self::Nord => (
                egui::Theme::Dark,
                0x292e39,
                0x2e3440,
                0x353d4b,
                0x434c5e,
                0x4c566a,
                0xe5e9f0,
                0xa4afc0,
                0x88c0d0,
                0x434c5e,
            ),
            Self::Light => (
                egui::Theme::Light,
                0xf3f3f3,
                0xffffff,
                0xf0f1f3,
                0xe4e8ed,
                0xcce4ff,
                0x252b33,
                0x626a76,
                0x0069b5,
                0xdce0e5,
            ),
        };
        let rgb = |n: u32| Color32::from_rgb((n >> 16) as u8, (n >> 8) as u8, n as u8);
        let mut style = egui::Style {
            visuals: if base == egui::Theme::Dark {
                egui::Visuals::dark()
            } else {
                egui::Visuals::light()
            },
            ..Default::default()
        };
        let v = &mut style.visuals;
        v.override_text_color = Some(rgb(text));
        v.weak_text_color = Some(rgb(muted));
        // Resa shares one uninterrupted backdrop across the workspace and sync pages.
        v.panel_fill = if self == Self::Resa {
            Color32::TRANSPARENT
        } else {
            rgb(panel)
        };
        v.window_fill = rgb(surface);
        v.text_edit_bg_color = Some(rgb(input));
        // egui_dock draws its own horizontal bar with extreme_bg_color and
        // WidgetVisuals::bg_fill; buttons use weak_bg_fill independently.
        v.extreme_bg_color = Color32::TRANSPARENT;
        v.faint_bg_color = rgb(text).gamma_multiply(0.04);
        v.hyperlink_color = rgb(accent);
        v.selection.bg_fill = rgb(selected);
        v.selection.stroke = Stroke::new(1.0, rgb(accent));
        v.window_stroke = Stroke::new(
            1.0,
            if self == Self::Resa {
                Color32::from_white_alpha(37)
            } else {
                rgb(border)
            },
        );
        v.window_corner_radius = RADIUS;
        v.menu_corner_radius = RADIUS;
        v.window_shadow = egui::epaint::Shadow {
            offset: [0, 3],
            blur: 12,
            spread: 0,
            color: Color32::from_black_alpha(if v.dark_mode { 48 } else { 20 }),
        };
        v.popup_shadow = v.window_shadow;
        v.text_cursor.stroke.color = rgb(accent);
        if v.dark_mode {
            v.error_fg_color = Color32::from_rgb(255, 135, 139);
            v.warn_fg_color = Color32::from_rgb(255, 204, 122);
        }
        for w in [
            &mut v.widgets.noninteractive,
            &mut v.widgets.inactive,
            &mut v.widgets.hovered,
            &mut v.widgets.active,
            &mut v.widgets.open,
        ] {
            w.corner_radius = RADIUS;
            w.expansion = 0.0;
            w.bg_stroke = v.window_stroke;
            w.fg_stroke = Stroke::new(1.0, rgb(text));
            w.bg_fill = rgb(input);
            w.weak_bg_fill = Color32::TRANSPARENT;
        }
        v.widgets.noninteractive.bg_fill = rgb(surface);
        v.widgets.inactive.weak_bg_fill = v.faint_bg_color;
        v.widgets.open.weak_bg_fill = rgb(selected);
        v.widgets.hovered.bg_stroke.color = rgb(accent).gamma_multiply(0.65);
        v.widgets.hovered.weak_bg_fill = rgb(hover);
        let scroll = &mut style.spacing.scroll;
        scroll.floating = true;
        scroll.foreground_color = true;
        scroll.bar_width = 7.0;
        scroll.floating_width = 5.0;
        scroll.floating_allocated_width = 5.0;
        scroll.handle_min_length = 20.0;
        scroll.dormant_background_opacity = 0.0;
        scroll.active_background_opacity = 0.0;
        scroll.interact_background_opacity = 0.0;
        scroll.dormant_handle_opacity = 0.35;
        scroll.active_handle_opacity = 0.48;
        scroll.interact_handle_opacity = 0.76;
        v.widgets.inactive.bg_fill = rgb(text).gamma_multiply(scroll.dormant_handle_opacity);
        v.widgets.hovered.bg_fill = rgb(text).gamma_multiply(scroll.interact_handle_opacity);
        v.widgets.active.bg_fill = v.widgets.hovered.bg_fill;
        v.widgets.active.weak_bg_fill = rgb(selected);
        v.widgets.active.bg_stroke.color = rgb(accent);
        style.spacing.item_spacing = egui::vec2(5.0, 4.0);
        style.spacing.button_padding = egui::vec2(7.0, 4.0);
        style.spacing.interact_size = egui::vec2(28.0, 28.0);
        style.spacing.window_margin = egui::Margin::same(7);
        style.spacing.menu_margin = egui::Margin::same(7);
        style.spacing.icon_width = 17.0;
        style
            .text_styles
            .insert(egui::TextStyle::Heading, egui::FontId::proportional(17.0));
        style
            .text_styles
            .insert(egui::TextStyle::Small, egui::FontId::proportional(12.0));
        for text_style in [egui::TextStyle::Body, egui::TextStyle::Button] {
            style
                .text_styles
                .insert(text_style, egui::FontId::proportional(14.0));
        }
        ctx.set_theme(base);
        ctx.set_style_of(base, style);
    }

    pub(crate) fn background(self, ui: &egui::Ui) {
        let rect = ui.ctx().viewport_rect();
        if self != Self::Resa {
            ui.painter()
                .rect_filled(rect, 0, ui.visuals().text_edit_bg_color());
            return;
        }
        // Keep colour in the body of the panes, not just behind the title bar.
        // Linear filtering between texel centres gives a continuous, low-light wash.
        let key = egui::Id::new("resa-backdrop");
        let texture = ui
            .data(|d| d.get_temp::<egui::TextureHandle>(key))
            .unwrap_or_else(|| {
                let rgb = Color32::from_rgb;
                let image = egui::ColorImage::new(
                    [3, 3],
                    vec![
                        rgb(19, 51, 56),
                        rgb(26, 40, 65),
                        rgb(40, 33, 55),
                        rgb(17, 43, 52),
                        rgb(23, 28, 44),
                        rgb(55, 34, 63),
                        rgb(43, 29, 42),
                        rgb(22, 24, 36),
                        rgb(18, 30, 42),
                    ],
                );
                let texture =
                    ui.ctx()
                        .load_texture("resa-backdrop", image, egui::TextureOptions::LINEAR);
                ui.data_mut(|d| d.insert_temp(key, texture.clone()));
                texture
            });
        let uv = egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1., 1.)).shrink(1. / 6.);
        ui.painter().image(texture.id(), rect, uv, Color32::WHITE);
    }
}

pub(crate) fn glass(ui: &egui::Ui) -> egui::Frame {
    let frame = egui::Frame::window(ui.style()).fill(ui.visuals().panel_fill);
    // A window shadow also darkens the entire interior of a transparent frame.
    if frame.fill == Color32::TRANSPARENT {
        frame.shadow(egui::epaint::Shadow::NONE)
    } else {
        frame
    }
}

pub(crate) fn accent_ink(ui: &egui::Ui) -> Color32 {
    if ui.visuals().dark_mode {
        INK
    } else {
        Color32::WHITE
    }
}

pub(crate) fn primary(ui: &egui::Ui, label: &str) -> egui::Button<'static> {
    egui::Button::new(egui::RichText::new(label).color(accent_ink(ui)))
        .fill(ui.visuals().hyperlink_color)
        .stroke(Stroke::NONE)
}

pub(crate) fn dock_style(ui: &egui::Ui) -> egui_dock::Style {
    let v = ui.visuals();
    let mut style = egui_dock::Style::from_egui(ui.style());
    style.tab_bar.height = 32.0;
    style.tab_bar.corner_radius = RADIUS;
    style.tab_bar.bg_fill = Color32::TRANSPARENT;
    style.tab.tab_body.bg_fill = Color32::TRANSPARENT;
    style.tab.tab_body.stroke = Stroke::NONE;
    style.tab.tab_body.inner_margin = egui::Margin::same(6);
    style.tab.inactive.bg_fill = Color32::TRANSPARENT;
    style.tab.inactive.outline_color = Color32::TRANSPARENT;
    style.tab.inactive.text_color = v.weak_text_color();
    style.tab.active.bg_fill = v.faint_bg_color;
    style.tab.focused.bg_fill = v.selection.bg_fill;
    style.tab.focused.text_color = v.hyperlink_color;
    style.tab.hovered.bg_fill = v.widgets.hovered.weak_bg_fill;
    style.separator.width = 6.0;
    style.separator.color_idle = Color32::TRANSPARENT;
    style.separator.color_hovered = v.hyperlink_color;
    style.separator.color_dragged = v.hyperlink_color;
    style
}
