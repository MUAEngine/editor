// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Maifee Ul Asad
//
// Author: Maifee Ul Asad

//! The bridge from `mua-gui`'s draw commands to `mua-sprite`'s quads.
//!
//! `mua-gui` links no graphics API by design: it emits a command list and
//! declines to own a glyph atlas. `mua-sprite` draws quads and has a bitmap
//! font. Neither knows about the other, and this is the hundred lines that
//! join them — which is where it belongs, because a UI toolkit that depended
//! on a renderer would stop being testable without one.

use mua_gui::{Color, DrawCommand, Rect, TextMeasure};
use mua_sprite::{Font, SpriteBatch};

/// Tells `mua-gui` how wide the bitmap font's text is.
///
/// Without this the layout measures every string as its character count, and
/// every panel is sized for a font nobody is using.
pub struct BitmapMetrics {
    font: Font,
    /// Points per pixel of glyph height, so a `size` in gui terms maps to a
    /// whole-number sprite scale.
    scale: f32,
}

impl BitmapMetrics {
    /// Metrics for a font drawn at `scale`.
    #[must_use]
    pub fn new(font: Font, scale: f32) -> Self {
        Self { font, scale }
    }

    /// The scale text is drawn at.
    #[must_use]
    pub const fn scale(&self) -> f32 {
        self.scale
    }

    /// The font.
    #[must_use]
    pub const fn font(&self) -> &Font {
        &self.font
    }
}

impl TextMeasure for BitmapMetrics {
    fn width(&self, text: &str, _size: f32) -> f32 {
        // The bitmap font has one size. `size` is ignored rather than scaled,
        // because pretending to honour it would make layout depend on a number
        // that changes nothing — and that is harder to debug than a font that
        // is honestly fixed.
        self.font.measure(text, self.scale).0
    }

    fn line_height(&self, _size: f32) -> f32 {
        self.font.line_height(self.scale)
    }
}

fn rgba(color: Color) -> [u8; 4] {
    [color.r, color.g, color.b, color.a]
}

/// Draws one frame of GUI commands into a sprite batch.
///
/// Returns how many quads it added.
///
/// Clipping is **honoured by rejecting whole quads** that fall outside the
/// clip rectangle, not by splitting them. A label that overhangs its panel is
/// therefore dropped rather than trimmed — visible, and far better than
/// drawing it across the viewport, which is what no clipping at all would do.
/// Proper clipping needs a scissor rectangle in the RHI, which is its own
/// piece of work.
pub fn draw(batch: &mut SpriteBatch, metrics: &BitmapMetrics, commands: &[DrawCommand]) -> usize {
    let before = batch.quad_count();
    let mut clips: Vec<Rect> = Vec::new();

    for command in commands {
        match command {
            DrawCommand::PushClip(rect) => clips.push(*rect),
            DrawCommand::PopClip => {
                clips.pop();
            }
            DrawCommand::Rect { rect, color, radius } => {
                // Rounded corners are drawn square. The sprite batch has no
                // rounded quad, and faking one with several quads would cost
                // more than the corner is worth at this size.
                let _ = radius;
                if visible(rect, clips.last()) {
                    batch.rect(rect.x, rect.y, rect.width, rect.height, rgba(*color));
                }
            }
            DrawCommand::Border { rect, color, thickness } => {
                if visible(rect, clips.last()) {
                    batch.border(rect.x, rect.y, rect.width, rect.height, *thickness, rgba(*color));
                }
            }
            DrawCommand::Text { x, y, text, color, size } => {
                let _ = size;
                let width = metrics.width(text, 0.0);
                let height = metrics.line_height(0.0);
                let bounds = Rect { x: *x, y: *y, width, height };
                if visible(&bounds, clips.last()) {
                    batch.text(metrics.font(), text, *x, *y, metrics.scale(), rgba(*color));
                }
            }
            // `DrawCommand` is #[non_exhaustive]: a command added later must
            // be skipped here rather than silently mapped to something close,
            // which would draw the wrong thing and look like a layout bug.
            _ => {}
        }
    }
    batch.quad_count() - before
}

/// `true` when `rect` overlaps the clip, or there is no clip.
fn visible(rect: &Rect, clip: Option<&Rect>) -> bool {
    let Some(clip) = clip else {
        return true;
    };
    rect.x < clip.x + clip.width
        && rect.x + rect.width > clip.x
        && rect.y < clip.y + clip.height
        && rect.y + rect.height > clip.y
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metrics() -> BitmapMetrics {
        BitmapMetrics::new(Font::built_in(), 2.0)
    }

    #[test]
    fn measuring_uses_the_bitmap_font_not_the_character_count() {
        // Without this the layout sizes every panel for a font nobody is
        // using, and the text overflows every box it is in.
        let m = metrics();
        let width = m.width("HELLO", 0.0);
        assert!(width > 5.0, "five characters at scale 2 is wider than 5 pixels: {width}");
        assert!((width - Font::built_in().measure("HELLO", 2.0).0).abs() < 1e-5);
        assert!(m.line_height(0.0) > 10.0);
    }

    #[test]
    fn commands_become_quads() {
        let m = metrics();
        let mut batch = SpriteBatch::new();
        let added = draw(
            &mut batch,
            &m,
            &[
                DrawCommand::Rect {
                    rect: Rect { x: 0.0, y: 0.0, width: 10.0, height: 10.0 },
                    color: Color { r: 255, g: 0, b: 0, a: 255 },
                    radius: 0.0,
                },
                DrawCommand::Text {
                    x: 0.0,
                    y: 0.0,
                    text: "AB".to_owned(),
                    color: Color { r: 255, g: 255, b: 255, a: 255 },
                    size: 12.0,
                },
            ],
        );
        // One rectangle plus one quad per visible glyph.
        assert_eq!(added, 3);
        assert_eq!(batch.quad_count(), 3);
    }

    #[test]
    fn a_border_is_four_quads() {
        let mut batch = SpriteBatch::new();
        let added = draw(
            &mut batch,
            &metrics(),
            &[DrawCommand::Border {
                rect: Rect { x: 0.0, y: 0.0, width: 40.0, height: 20.0 },
                color: Color { r: 255, g: 255, b: 255, a: 255 },
                thickness: 1.0,
            }],
        );
        assert_eq!(added, 4);
    }

    #[test]
    fn a_quad_outside_the_clip_is_dropped() {
        // Not trimmed — the sprite batch has no scissor. Dropping it is
        // visible; drawing it across the viewport is not.
        let mut batch = SpriteBatch::new();
        let added = draw(
            &mut batch,
            &metrics(),
            &[
                DrawCommand::PushClip(Rect { x: 0.0, y: 0.0, width: 100.0, height: 100.0 }),
                DrawCommand::Rect {
                    rect: Rect { x: 500.0, y: 500.0, width: 10.0, height: 10.0 },
                    color: Color { r: 255, g: 0, b: 0, a: 255 },
                    radius: 0.0,
                },
                DrawCommand::Rect {
                    rect: Rect { x: 10.0, y: 10.0, width: 10.0, height: 10.0 },
                    color: Color { r: 0, g: 255, b: 0, a: 255 },
                    radius: 0.0,
                },
                DrawCommand::PopClip,
            ],
        );
        assert_eq!(added, 1, "only the one inside the clip");
    }

    #[test]
    fn a_quad_straddling_the_clip_edge_is_kept() {
        // Dropping it would make a scrolled list lose its first and last rows.
        let mut batch = SpriteBatch::new();
        let added = draw(
            &mut batch,
            &metrics(),
            &[
                DrawCommand::PushClip(Rect { x: 0.0, y: 0.0, width: 100.0, height: 100.0 }),
                DrawCommand::Rect {
                    rect: Rect { x: 95.0, y: 10.0, width: 20.0, height: 10.0 },
                    color: Color { r: 255, g: 0, b: 0, a: 255 },
                    radius: 0.0,
                },
                DrawCommand::PopClip,
            ],
        );
        assert_eq!(added, 1);
    }

    #[test]
    fn popping_more_clips_than_were_pushed_does_not_panic() {
        // A panel that returns early leaves the stack unbalanced, and the UI
        // should keep drawing rather than take the editor down.
        let mut batch = SpriteBatch::new();
        draw(&mut batch, &metrics(), &[DrawCommand::PopClip, DrawCommand::PopClip]);
        assert_eq!(batch.quad_count(), 0);
    }
}
