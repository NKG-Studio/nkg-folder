use eframe::{
    egui::{self, Shape, layers::ShapeIdx},
    egui_glow::CallbackFn,
    glow::{self, HasContext},
};
use std::sync::Arc;

// The dock and sidebar sit directly on the smooth gradient. Only floating
// surfaces can cover text or icons, so only those need an actual blur pass.
pub(crate) struct Frost {
    texture: glow::Texture,
    framebuffer: glow::Framebuffer,
    callback: Arc<CallbackFn>,
}

impl Frost {
    pub(crate) fn new(gl: &glow::Context) -> Option<Self> {
        if gl.version().major < 3 || gl.version().is_embedded {
            return None;
        }
        // SAFETY: eframe makes the app's context current at creation, paint and exit.
        unsafe {
            let texture = gl.create_texture().ok()?;
            let Ok(framebuffer) = gl.create_framebuffer() else {
                gl.delete_texture(texture);
                return None;
            };
            let callback = Arc::new(CallbackFn::new(move |info, painter| {
                let r = info.viewport_in_pixels();
                let (w, h) = (r.width_px, r.height_px);
                if w < 16 || h < 16 {
                    return;
                }
                let gl = painter.gl();
                let (x, y) = (r.left_px, r.from_bottom_px);
                // Box-filter the current backdrop into a mip level, then linearly
                // reconstruct it. No CPU readback or extra full-window render.
                let level = if info.pixels_per_point >= 1.5 { 4 } else { 3 };
                gl.bind_texture(glow::TEXTURE_2D, Some(texture));
                gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAX_LEVEL, level);
                gl.copy_tex_image_2d(glow::TEXTURE_2D, 0, glow::RGBA8, x, y, w, h, 0);
                gl.generate_mipmap(glow::TEXTURE_2D);
                gl.bind_texture(glow::TEXTURE_2D, None);
                gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(framebuffer));
                gl.framebuffer_texture_2d(
                    glow::READ_FRAMEBUFFER,
                    glow::COLOR_ATTACHMENT0,
                    glow::TEXTURE_2D,
                    Some(texture),
                    level,
                );
                gl.blit_framebuffer(
                    0,
                    0,
                    w >> level,
                    h >> level,
                    x,
                    y,
                    x + w,
                    y + h,
                    glow::COLOR_BUFFER_BIT,
                    glow::LINEAR,
                );
                gl.bind_framebuffer(glow::READ_FRAMEBUFFER, painter.intermediate_fbo());
            }));
            Some(Self {
                texture,
                framebuffer,
                callback,
            })
        }
    }

    pub(crate) fn composite(&self, ctx: &egui::Context) {
        let layers = ctx.memory(|m| {
            m.layer_ids()
                .filter(|l| l.order != egui::Order::Background)
                .collect::<Vec<_>>()
        });
        let surface = ctx.style_of(ctx.theme()).visuals.window_fill;
        ctx.graphics_mut(|g| {
            for layer in layers {
                let Some(list) = g.get_mut(layer) else {
                    continue;
                };
                // egui paints a shadowed window or popup as [shadow, frame].
                // Leave the opaque fallback intact while the area is fading in.
                let index = list.all_entries().position(|s| {
                    matches!(&s.shape, Shape::Vec(parts)
                        if matches!(parts.last(), Some(Shape::Rect(r)) if r.fill == surface))
                });
                if let Some(index) = index {
                    list.mutate_shape(ShapeIdx(index), |s| {
                        if let Shape::Vec(parts) = &mut s.shape
                            && let Some(Shape::Rect(r)) = parts.last_mut()
                        {
                            r.fill = crate::theme::TINT;
                            let rect = r.rect.intersect(s.clip_rect).shrink(1.0);
                            parts.insert(
                                0,
                                Shape::Callback(egui::PaintCallback {
                                    rect,
                                    callback: self.callback.clone(),
                                }),
                            );
                        }
                    });
                }
            }
        });
    }

    pub(crate) fn destroy(self, gl: &glow::Context) {
        // SAFETY: on_exit runs with the creating context current.
        unsafe {
            gl.delete_framebuffer(self.framebuffer);
            gl.delete_texture(self.texture);
        }
    }
}
