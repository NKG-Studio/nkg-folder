use crate::scroll::Floating;
use crate::theme;
use anyhow::{Context as _, Result, bail, ensure};
use egui::{
    Align, Color32, ColorImage, FontId, Frame, Label, Layout, Rect, RichText, ScrollArea, Sense,
    Stroke, TextFormat, TextureHandle, TextureOptions, Ui, Vec2, Visuals, pos2, text::LayoutJob,
    vec2,
};
use egui_phosphor::regular as icon;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader};
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use std::{io::Cursor, sync::Arc};

pub const IMAGE_LIMIT: usize = 24 << 20;
pub const TEXT_LIMIT: usize = 256 << 10;
const MAX_PIXELS: u64 = 24_000_000;
const TEXTURE_SIDE: u32 = 2048;
// Even a minified file with no line breaks must have bounded layout work per visible block.
const BLOCK_BYTES: usize = 2048;

enum Kind {
    Image(ImageFormat),
    Markdown,
    Text,
    Code,
}

fn kind(path: &str) -> Option<Kind> {
    let name = path.rsplit(['/', '\\']).next()?.to_ascii_lowercase();
    Some(match name.rsplit('.').next()? {
        "png" => Kind::Image(ImageFormat::Png),
        "jpg" | "jpeg" | "jpe" | "jfif" => Kind::Image(ImageFormat::Jpeg),
        "gif" => Kind::Image(ImageFormat::Gif),
        "webp" => Kind::Image(ImageFormat::WebP),
        "bmp" => Kind::Image(ImageFormat::Bmp),
        "md" | "markdown" | "mdx" | "mdown" | "mkd" => Kind::Markdown,
        "txt" | "text" | "rst" | "org" | "readme" | "license" | "changelog" => Kind::Text,
        "json" | "jsonc" | "jsonl" | "yaml" | "yml" | "toml" | "ini" | "conf" | "cfg" | "xml"
        | "svg" | "html" | "htm" | "css" | "less" | "scss" | "js" | "mjs" | "cjs" | "ts"
        | "jsx" | "tsx" | "vue" | "svelte" | "rs" | "py" | "go" | "java" | "kt" | "swift"
        | "cpp" | "cc" | "c" | "h" | "hpp" | "cs" | "php" | "lua" | "rb" | "sql" | "sh"
        | "bash" | "bat" | "cmd" | "ps1" | "log" | "csv" | "tsv" | "tex" | "env" | "gitignore"
        | "gitattributes" | "dockerfile" | "makefile" | "editorconfig" => Kind::Code,
        _ => return None,
    })
}

pub fn is_image(path: &str) -> bool {
    matches!(kind(path), Some(Kind::Image(_)))
}

pub fn supported(path: &str) -> bool {
    kind(path).is_some()
}

pub struct Content(View);

enum View {
    Picture(Picture),
    Document(Document),
}

pub fn decode(path: &str, mut bytes: Vec<u8>, full_size: u64) -> Result<Content> {
    let kind =
        kind(path).context("暂不支持预览此文件格式，可预览 Markdown、文本、代码和常用图片。")?;
    if let Kind::Image(format) = kind {
        ensure!(
            full_size <= IMAGE_LIMIT as u64 && bytes.len() <= IMAGE_LIMIT,
            "图片超过 24 MB，无法预览。"
        );
        ensure!(!bytes.is_empty(), "图片文件为空。");
        ensure!(
            bytes.len() as u64 == full_size,
            "图片内容不完整，请刷新后重试。"
        );
        return Ok(Content(View::Picture(Picture::decode(bytes, format)?)));
    }

    let truncated = bytes.len() > TEXT_LIMIT || full_size > bytes.len() as u64;
    bytes.truncate(TEXT_LIMIT);
    let text = match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(err) if truncated && err.utf8_error().error_len().is_none() => {
            let end = err.utf8_error().valid_up_to();
            let mut bytes = err.into_bytes();
            bytes.truncate(end);
            String::from_utf8(bytes)?
        }
        Err(_) => bail!("文件为二进制或非 UTF-8 编码，无法按文本预览。"),
    };
    ensure!(
        !text.chars().any(|c| c.is_control() && !c.is_whitespace()),
        "文件包含二进制内容，无法按文本预览。"
    );
    let markdown =
        matches!(kind, Kind::Markdown).then(|| markdown(text.trim_start_matches('\u{feff}')));
    let mut ends = Vec::new();
    let mut start = 0;
    for line in text.split_inclusive('\n') {
        for part in chunks(line) {
            start += part.len();
            ends.push(start);
        }
    }
    Ok(Content(View::Document(Document {
        text,
        ends,
        truncated,
        prose: matches!(kind, Kind::Text),
        rendered: markdown.as_ref().is_some_and(|blocks| !blocks.is_empty()),
        markdown,
        rows: Rows::default(),
    })))
}

fn chunks(mut s: &str) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        if s.is_empty() {
            return None;
        }
        let mut end = s.len().min(BLOCK_BYTES);
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        let (part, rest) = s.split_at(end);
        s = rest;
        Some(part)
    })
}

impl Content {
    pub fn show(&mut self, ui: &mut Ui) {
        let size = ui.available_size();
        ui.allocate_ui_with_layout(size, Layout::top_down(Align::Min), |ui| {
            ui.set_min_size(size);
            ui.set_clip_rect(ui.clip_rect().intersect(ui.max_rect()));
            match &mut self.0 {
                View::Picture(image) => image.show(ui),
                View::Document(doc) => doc.show(ui),
            }
        });
    }
}

enum Pixels {
    Decoded(Arc<ColorImage>),
    Uploaded(TextureHandle),
}

struct Picture {
    pixels: Pixels,
    size: Vec2,
    zoom: Option<f32>,
    gif: bool,
}

impl Picture {
    fn decode(bytes: Vec<u8>, format: ImageFormat) -> Result<Self> {
        let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(32768);
        limits.max_image_height = Some(32768);
        limits.max_alloc = Some(128 << 20);
        reader.limits(limits);
        let mut decoder = reader
            .into_decoder()
            .context("无法读取图片，请确认尺寸、格式与扩展名。")?;
        let (w, h) = decoder.dimensions();
        ensure!(
            w > 0
                && h > 0
                && u64::from(w) * u64::from(h) <= MAX_PIXELS
                && decoder.total_bytes() <= 128 << 20,
            "图片分辨率过高或尺寸无效，最多可预览 2400 万像素。"
        );
        let orientation = decoder.orientation().ok();
        // The static decoder reads only the first frame of a GIF.
        let mut image = DynamicImage::from_decoder(decoder).context("图片已损坏或无法解码。")?;
        if w.max(h) > TEXTURE_SIDE {
            image = image.thumbnail(TEXTURE_SIDE, TEXTURE_SIDE);
        }
        let mut size = vec2(w as f32, h as f32);
        if let Some(orientation) = orientation {
            // EXIF orientations 5–8 transpose the source axes, even if rounding made
            // the downscaled thumbnail square.
            if orientation.to_exif() >= 5 {
                size = vec2(size.y, size.x);
            }
            image.apply_orientation(orientation);
        }
        let rgba = image.into_rgba8();
        let pixels = ColorImage::from_rgba_unmultiplied(
            [rgba.width() as usize, rgba.height() as usize],
            rgba.as_raw(),
        );
        Ok(Self {
            pixels: Pixels::Decoded(Arc::new(pixels)),
            size,
            zoom: None,
            gif: format == ImageFormat::Gif,
        })
    }

    fn show(&mut self, ui: &mut Ui) {
        if let Pixels::Decoded(image) = &self.pixels {
            self.pixels = Pixels::Uploaded(ui.ctx().load_texture(
                "preview",
                image.clone(),
                TextureOptions::LINEAR,
            ));
        }
        let Pixels::Uploaded(texture) = &self.pixels else {
            unreachable!()
        };
        let mut step = 1.;
        ui.horizontal(|ui| {
            if ui.selectable_label(self.zoom.is_none(), "适应").clicked() {
                self.zoom = None;
            }
            if ui.button(icon::MINUS).on_hover_text("缩小").clicked() {
                step = 0.8;
            }
            if ui
                .selectable_label(self.zoom == Some(1.), "100%")
                .on_hover_text("按原始尺寸显示")
                .clicked()
            {
                self.zoom = Some(1.);
            }
            if ui.button(icon::PLUS).on_hover_text("放大").clicked() {
                step = 1.25;
            }
            let dimensions = format!(
                "{} × {}{}",
                self.size.x,
                self.size.y,
                if self.gif { " · 首帧" } else { "" }
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add(Label::new(RichText::new(&dimensions).size(12.).weak()).truncate())
                    .on_hover_text(dimensions);
            });
        });
        ui.add_space(5.);
        let area = ui.available_size();
        let fit = ((area.x - 24.) / self.size.x)
            .min((area.y - 24.) / self.size.y)
            .clamp(0.001, 1.);
        if step != 1. {
            self.zoom = Some((self.zoom.unwrap_or(fit) * step).clamp(0.001, 8.));
        }
        let size = self.size * self.zoom.unwrap_or(fit);
        ScrollArea::both()
            .id_salt("preview-image")
            .auto_shrink([false; 2])
            .min_scrolled_height(0.)
            .overlay(ui)
            .show_viewport(|ui, viewport| {
                let (rect, _) = ui.allocate_exact_size(size.max(viewport.size()), Sense::hover());
                ui.painter()
                    .rect_filled(rect, theme::RADIUS, ui.visuals().text_edit_bg_color());
                ui.painter().image(
                    texture.id(),
                    Rect::from_center_size(rect.center(), size),
                    Rect::from_min_max(pos2(0., 0.), pos2(1., 1.)),
                    Color32::WHITE,
                );
            });
    }
}

struct Document {
    text: String,
    ends: Vec<usize>,
    truncated: bool,
    prose: bool,
    markdown: Option<Vec<Block>>,
    rendered: bool,
    rows: Rows,
}

impl Document {
    fn show(&mut self, ui: &mut Ui) {
        if self.text.trim_start_matches('\u{feff}').is_empty() {
            ui.centered_and_justified(|ui| ui.weak("文件为空"));
            return;
        }
        ui.horizontal(|ui| {
            if self.markdown.is_some() {
                let old = self.rendered;
                ui.selectable_value(&mut self.rendered, true, "阅读");
                ui.selectable_value(&mut self.rendered, false, "源码");
                if old != self.rendered {
                    self.rows = Rows::default();
                }
            }
            if self.truncated {
                ui.colored_label(
                    ui.visuals().hyperlink_color,
                    RichText::new("仅显示开头").size(12.),
                );
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let hint = if self.truncated {
                    "复制已加载的文本"
                } else {
                    "复制原文"
                };
                if ui.button(icon::COPY).on_hover_text(hint).clicked() {
                    ui.ctx().copy_text(self.text.clone());
                }
            });
        });
        ui.add_space(5.);
        if let Some(blocks) = &self.markdown
            && self.rendered
        {
            self.rows.show(ui, blocks.len(), |ui, i| blocks[i].show(ui));
        } else {
            self.rows.show(ui, self.ends.len(), |ui, i| {
                let start = if i == 0 { 0 } else { self.ends[i - 1] };
                let line = self.text[start..self.ends[i]].trim_end_matches(['\r', '\n']);
                let font = if self.prose {
                    FontId::proportional(14.)
                } else {
                    FontId::monospace(13.)
                };
                ui.add(Label::new(RichText::new(line).font(font)).wrap());
                ui.add_space(3.);
            });
        }
    }
}

// Wrapped paragraphs have variable heights. Estimate unvisited rows and correct the
// cumulative offsets only when a visible row is measured, never layout the whole file.
#[derive(Default)]
struct Rows {
    offsets: Vec<f32>,
    width: f32,
}

impl Rows {
    fn show(&mut self, ui: &mut Ui, count: usize, mut row: impl FnMut(&mut Ui, usize)) {
        let mut scroll = ScrollArea::vertical()
            .id_salt("preview-text")
            .auto_shrink([false; 2])
            .min_scrolled_height(0.);
        if self.offsets.is_empty() {
            scroll = scroll.vertical_scroll_offset(0.);
        }
        scroll.overlay(ui).show_viewport(|ui, viewport| {
            ui.spacing_mut().item_spacing.y = 0.;
            let offsets = &mut self.offsets;
            if self.width != ui.available_width() || offsets.is_empty() {
                self.width = ui.available_width();
                offsets.clear();
                offsets.extend((0..=count).map(|i| i as f32 * 20.));
            }
            let mut i = offsets
                .partition_point(|&y| y <= viewport.top())
                .saturating_sub(1);
            let mut y = offsets[i];
            ui.add_space(y);
            let mut correction = 0.;
            while i < count && y < viewport.bottom() {
                let start = ui.next_widget_position().y;
                row(ui, i);
                y += (ui.next_widget_position().y - start).max(1.);
                i += 1;
                correction = y - offsets[i];
                offsets[i] = y;
            }
            if correction != 0. {
                for offset in &mut offsets[i + 1..] {
                    *offset += correction;
                }
            }
            ui.set_min_height(offsets[count]);
        });
    }
}

// Keep semantic styles on the reader thread; resolve colors for visible spans
// at paint time so changing the host theme also updates an open preview.
struct Span {
    end: usize,
    heading: usize,
    inline_code: bool,
    strong: bool,
    italics: bool,
    strike: bool,
    link: bool,
}

impl Span {
    fn format(&self, visuals: &Visuals, code: bool) -> TextFormat {
        let mut fmt = TextFormat::simple(FontId::proportional(14.), visuals.text_color());
        if code || self.inline_code {
            fmt.font_id = FontId::monospace(13.);
            if self.inline_code {
                fmt.background = visuals.faint_bg_color;
            }
        } else if self.heading != 0 {
            fmt.font_id.size = [22., 19., 17., 16., 15., 14.][self.heading - 1];
            fmt.color = if self.heading <= 2 {
                visuals.hyperlink_color
            } else {
                visuals.strong_text_color()
            };
        }
        if self.strong {
            fmt.color = visuals.strong_text_color();
            fmt.extra_letter_spacing = 0.45;
        }
        fmt.italics = self.italics;
        if self.link {
            fmt.color = visuals.hyperlink_color;
            fmt.underline = Stroke::new(1., fmt.color);
        }
        if self.strike {
            fmt.strikethrough = Stroke::new(1., visuals.weak_text_color());
        }
        fmt
    }
}

#[derive(Default)]
struct Block {
    text: String,
    spans: Vec<Span>,
    depth: usize,
    quote: bool,
    code: bool,
}

impl Block {
    fn show(&self, ui: &mut Ui) {
        if self.text.is_empty() {
            ui.separator();
            return;
        }
        let inset = (self.depth.min(4) * 12) as i8;
        let mut frame = Frame::NONE.outer_margin(egui::Margin {
            left: inset,
            bottom: 7,
            ..Default::default()
        });
        if self.code || self.quote {
            let fill = if self.code {
                ui.visuals().text_edit_bg_color()
            } else {
                ui.visuals().hyperlink_color.gamma_multiply(0.07)
            };
            frame = frame
                .fill(fill)
                .inner_margin(8)
                .corner_radius(theme::RADIUS);
        }
        let rect = frame
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                let mut job = LayoutJob {
                    text: String::with_capacity(self.text.len()),
                    sections: Vec::with_capacity(self.spans.len()),
                    ..Default::default()
                };
                let mut start = 0;
                for span in &self.spans {
                    let format = span.format(ui.visuals(), self.code);
                    job.append(&self.text[start..span.end], 0., format);
                    start = span.end;
                }
                ui.add(Label::new(job).wrap());
            })
            .response
            .rect;
        if self.quote {
            ui.painter().vline(
                rect.left() + 1.,
                rect.y_range(),
                Stroke::new(2., ui.visuals().hyperlink_color),
            );
        }
    }
}

#[derive(Default)]
struct Markdown {
    blocks: Vec<Block>,
    current: Block,
    lists: Vec<Option<u64>>,
    quote: usize,
    code: bool,
    heading: usize,
    strong: usize,
    emphasis: usize,
    strike: usize,
    link: usize,
}

impl Markdown {
    fn flush(&mut self) {
        if self.current.text.is_empty() {
            return;
        }
        self.current.depth = self.lists.len().saturating_sub(1);
        self.current.quote = self.quote > 0;
        self.current.code = self.code;
        self.blocks.push(std::mem::take(&mut self.current));
    }

    fn append(&mut self, text: &str, inline_code: bool) {
        for part in chunks(text) {
            if self.current.text.len() + part.len() > BLOCK_BYTES {
                self.flush();
            }
            self.current.text.push_str(part);
            self.current.spans.push(Span {
                end: self.current.text.len(),
                heading: self.heading,
                inline_code,
                strong: self.strong > 0,
                italics: self.emphasis > 0,
                strike: self.strike > 0,
                link: self.link > 0,
            });
        }
    }
}

// Links and images are deliberately just styled text. Neither destinations nor raw
// HTML are passed to a browser, a URL handler, or egui's image loaders.
fn markdown(text: &str) -> Vec<Block> {
    let mut md = Markdown::default();
    let options =
        Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS | Options::ENABLE_TABLES;
    for event in Parser::new_ext(text, options) {
        match event {
            Event::Start(tag) => match tag {
                Tag::Heading { level, .. } => {
                    md.flush();
                    md.heading = level as usize;
                }
                Tag::BlockQuote(_) => {
                    md.flush();
                    md.quote += 1;
                }
                Tag::CodeBlock(_) => {
                    md.flush();
                    md.code = true;
                }
                Tag::List(start) => {
                    md.flush();
                    md.lists.push(start);
                }
                Tag::Item => {
                    md.flush();
                    if let Some(Some(n)) = md.lists.last_mut() {
                        let marker = format!("{n}.  ");
                        *n = n.saturating_add(1);
                        md.append(&marker, false);
                    } else {
                        md.append("•  ", false);
                    }
                }
                Tag::Strong => md.strong += 1,
                Tag::Emphasis => md.emphasis += 1,
                Tag::Strikethrough => md.strike += 1,
                Tag::Link { .. } => md.link += 1,
                Tag::Image { .. } => {
                    md.link += 1;
                    md.append("〔图片 ", false);
                }
                Tag::TableCell if !md.current.text.is_empty() => md.append("  │  ", false),
                _ => {}
            },
            Event::End(tag) => match tag {
                TagEnd::Heading(_) => {
                    md.flush();
                    md.heading = 0;
                }
                TagEnd::BlockQuote(_) => {
                    md.flush();
                    md.quote -= 1;
                }
                TagEnd::CodeBlock => {
                    md.flush();
                    md.code = false;
                }
                TagEnd::List(_) => {
                    md.flush();
                    md.lists.pop();
                }
                TagEnd::Paragraph
                | TagEnd::Item
                | TagEnd::TableHead
                | TagEnd::TableRow
                | TagEnd::HtmlBlock => md.flush(),
                TagEnd::Strong => md.strong -= 1,
                TagEnd::Emphasis => md.emphasis -= 1,
                TagEnd::Strikethrough => md.strike -= 1,
                TagEnd::Link => md.link -= 1,
                TagEnd::Image => {
                    md.append("〕", false);
                    md.link -= 1;
                }
                _ => {}
            },
            Event::Text(s) => md.append(&s, false),
            Event::Html(s) | Event::InlineHtml(s) | Event::Code(s) => md.append(&s, true),
            Event::SoftBreak | Event::HardBreak => md.append("\n", false),
            Event::Rule => {
                md.flush();
                md.blocks.push(Block::default());
            }
            Event::TaskListMarker(done) => md.append(if done { "[x] " } else { "[ ] " }, true),
            _ => {}
        }
    }
    md.flush();
    md.blocks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_incomplete_trailing_characters_at_a_prefix_boundary() {
        let mut bytes = vec![b'a'; TEXT_LIMIT - 1];
        bytes.extend_from_slice("猫".as_bytes());
        let Content(View::Document(doc)) =
            decode("notes/README.MD", bytes, TEXT_LIMIT as u64 + 2).unwrap()
        else {
            panic!()
        };
        assert!(doc.truncated);
        assert_eq!(doc.text.len(), TEXT_LIMIT - 1);
        assert!(decode("broken.txt", vec![b'a', 0xe7], 2).is_err());
        assert!(decode("broken.txt", vec![0xff, b'a'], 8).is_err());
        assert!(decode("binary.json", vec![b'{', 0, b'}'], 3).is_err());
    }

    #[test]
    fn preserves_source_order_without_rendering_destinations() {
        let blocks = markdown(
            "# 标题\n\n> 3. [笔记](file:///secret) ![预览](https://invalid.test/pixel)\n\n```rs\n**literal**\n```",
        );
        assert!(blocks[1].quote);
        assert_eq!(blocks[1].text, "3.  笔记 〔图片 预览〕");
        assert!(blocks[2].code);
        assert_eq!(blocks[2].text.trim(), "**literal**");
    }

    #[test]
    fn long_multibyte_source_rows_are_lossless_and_bounded() {
        let source = "你好".repeat(BLOCK_BYTES);
        let Content(View::Document(doc)) =
            decode("data.JSON", source.as_bytes().to_vec(), source.len() as u64).unwrap()
        else {
            panic!()
        };
        let mut start = 0;
        for end in doc.ends {
            assert!(end - start <= BLOCK_BYTES);
            assert!(source.is_char_boundary(end));
            start = end;
        }
        assert_eq!(start, source.len());
    }

    #[test]
    fn texture_is_bounded_independently_of_original_dimensions() {
        let width = TEXTURE_SIDE * 2;
        let mut bytes = Cursor::new(Vec::new());
        DynamicImage::new_rgba8(width, 2)
            .write_to(&mut bytes, ImageFormat::Png)
            .unwrap();
        let picture = Picture::decode(bytes.into_inner(), ImageFormat::Png).unwrap();
        assert_eq!(picture.size, vec2(width as f32, 2.));
        let Pixels::Decoded(image) = picture.pixels else {
            panic!()
        };
        assert_eq!(image.resolution(), [TEXTURE_SIDE as usize, 1]);
    }

    #[test]
    fn rejects_oversized_or_incomplete_images_before_decoding() {
        assert!(
            decode("shot.JPEG", vec![1], IMAGE_LIMIT as u64 + 1)
                .err()
                .unwrap()
                .to_string()
                .contains("24 MB")
        );
        assert!(
            decode("shot.png", vec![1], 9)
                .err()
                .unwrap()
                .to_string()
                .contains("不完整")
        );
    }
}
