//! Off-screen drawing in the framebuffer's pixel format, as `i14ui/fb.py`'s Canvas.
//!
//! Pixels are 4 bytes, R G B 0xFF, rows `stride` pixels apart (the framebuffer's
//! virtual width). Works without a device, for tests and screenshots.

use crate::font::Font;
use crate::input::Gesture;

/// Landscape is held with the phone's top edge on the left. Logical pixels
/// (x, y) are written clockwise to physical (logical_height - 1 - y, x).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Rotation {
    #[default]
    Portrait,
    Landscape90,
}

impl Rotation {
    /// Invert the display transform. Out-of-bounds touches stay outside.
    pub fn map_point(self, x: i32, y: i32, phys_w: i32, _phys_h: i32) -> (i32, i32) {
        match self {
            Self::Portrait => (x, y),
            Self::Landscape90 => (y, phys_w.saturating_sub(1).saturating_sub(x)),
        }
    }

    pub fn map_gesture(self, ev: Gesture, phys_w: i32, phys_h: i32) -> Gesture {
        let (x, y) = match ev {
            Gesture::Down(x, y) | Gesture::Move(x, y) | Gesture::Up(x, y) => {
                self.map_point(x, y, phys_w, phys_h)
            }
        };
        match ev {
            Gesture::Down(..) => Gesture::Down(x, y),
            Gesture::Move(..) => Gesture::Move(x, y),
            Gesture::Up(..) => Gesture::Up(x, y),
        }
    }
}

pub type Rgb = [u8; 3];

pub struct Canvas {
    pub w: i32,
    pub h: i32,
    /// Bytes per row.
    pub stride: usize,
    pub buf: Vec<u8>,
}

impl Canvas {
    /// `stride_px` is the row length in pixels (defaults to `width`).
    pub fn new(width: u32, height: u32, stride_px: Option<u32>) -> Self {
        let stride = (stride_px.unwrap_or(width).max(width) as usize)
            .checked_mul(4)
            .expect("canvas row too large");
        let len = stride
            .checked_mul(height as usize)
            .expect("canvas too large");
        Self {
            w: width as i32,
            h: height as i32,
            stride,
            buf: vec![0; len],
        }
    }

    /// Rotate into the top-left of `dst`, clipping to both visible areas and
    /// leaving destination padding untouched. Work in strips to keep the
    /// transposed writes within a small set of destination rows at a time.
    pub fn blit_rotated_90_cw(&self, dst: &mut Canvas) {
        if self.stride == 0 || dst.stride == 0 {
            return;
        }
        let width = (self.w.max(0) as usize)
            .min(self.stride / 4)
            .min(dst.h.max(0) as usize)
            .min(dst.buf.len() / dst.stride);
        let height = self.h.max(0) as usize;
        let y_start = height.saturating_sub((dst.w.max(0) as usize).min(dst.stride / 4));
        let y_end = height.min(self.buf.len() / self.stride);
        for start in (0..width).step_by(16) {
            let end = (start + 16).min(width);
            for y in y_start..y_end {
                let src = y * self.stride;
                let row = &self.buf[src + start * 4..src + end * 4];
                let dx = (height - 1 - y) * 4;
                for (i, pixel) in row.as_chunks::<4>().0.iter().enumerate() {
                    let offset = (start + i) * dst.stride + dx;
                    dst.buf[offset..offset + 4].copy_from_slice(pixel);
                }
            }
        }
    }

    fn px(color: Rgb) -> [u8; 4] {
        [color[0], color[1], color[2], 0xff]
    }

    pub fn fill(&mut self, x: i32, y: i32, w: i32, h: i32, color: Rgb) {
        let (x0, y0) = (x.max(0), y.max(0));
        let (x1, y1) = (
            self.w.min(x.saturating_add(w)),
            self.h.min(y.saturating_add(h)),
        );
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let p = Self::px(color);
        for yy in y0..y1 {
            let s = yy as usize * self.stride + x0 as usize * 4;
            for c in self.buf[s..s + (x1 - x0) as usize * 4]
                .as_chunks_mut::<4>()
                .0
            {
                c.copy_from_slice(&p);
            }
        }
    }

    /// Fills the whole buffer, row padding included.
    pub fn clear(&mut self, color: Rgb) {
        let p = Self::px(color);
        for c in self.buf.as_chunks_mut::<4>().0 {
            c.copy_from_slice(&p);
        }
    }

    /// Draws `s` with its top-left corner at (x, y), clipped to `maxw` pixels and
    /// the canvas; only whole characters are drawn. Returns the drawn width.
    #[allow(clippy::too_many_arguments)]
    pub fn text(
        &mut self,
        x: i32,
        y: i32,
        s: &str,
        font: &Font,
        color: Rgb,
        bg: Rgb,
        scale: usize,
        maxw: Option<i32>,
    ) -> i32 {
        let cw = (font.w * scale) as i32;
        let limit = match maxw {
            None => self.w - x,
            Some(m) => m.min(self.w - x),
        };
        if cw == 0 || x < 0 || limit < cw {
            return 0;
        }
        let n = s.chars().count().min((limit / cw) as usize);
        if n == 0 {
            return 0;
        }
        let (on, off) = (Self::px(color), Self::px(bg));
        let rows = ((font.h * scale) as i32).min(self.h - y);
        for (i, ch) in s.chars().take(n).enumerate() {
            let g = font.glyph(ch);
            let left = x as usize + i * cw as usize;
            for r in 0..rows.max(0) {
                let yy = y + r;
                if yy < 0 {
                    continue;
                }
                let gy = r as usize / scale;
                let row = &mut self.buf[yy as usize * self.stride + left * 4..][..cw as usize * 4];
                for (px, c) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    c.copy_from_slice(if g.pixel(px / scale, gy) { &on } else { &off });
                }
            }
        }
        n as i32 * cw
    }

    pub fn text_width(&self, s: &str, font: &Font, scale: usize) -> i32 {
        (s.chars().count() * font.w * scale) as i32
    }

    pub fn pixel(&self, x: i32, y: i32) -> Rgb {
        let s = y as usize * self.stride + x as usize * 4;
        [self.buf[s], self.buf[s + 1], self.buf[s + 2]]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::font::tests::tiny;

    #[test]
    fn fill_clips_to_canvas() {
        let mut c = Canvas::new(4, 3, Some(5));
        c.fill(-2, 1, 4, 10, [1, 2, 3]);
        assert_eq!(c.pixel(0, 1), [1, 2, 3]);
        assert_eq!(c.pixel(1, 2), [1, 2, 3]);
        assert_eq!(c.pixel(2, 1), [0, 0, 0]);
        assert_eq!(c.pixel(0, 0), [0, 0, 0]);
        assert_eq!(c.buf[c.stride + 3], 0xff, "alpha byte set");
        c.fill(10, 0, 5, 5, [9, 9, 9]); // fully outside: no panic, no change
    }

    #[test]
    fn text_draws_whole_characters_only() {
        let f = Font::parse(&tiny()).unwrap();
        let mut c = Canvas::new(20, 4, None);
        // 20 px wide, 8 px glyphs at x=1: two characters fit.
        assert_eq!(c.text(1, 0, "AAA", &f, [9, 9, 9], [1, 1, 1], 1, None), 16);
        assert_eq!(c.pixel(1, 0), [9, 9, 9]);
        assert_eq!(c.pixel(1, 1), [1, 1, 1]);
        assert_eq!(c.pixel(17, 0), [0, 0, 0], "third char clipped away");
        assert_eq!(c.text(-1, 0, "A", &f, [9, 9, 9], [1, 1, 1], 1, None), 0);
        assert_eq!(c.text(0, 0, "A", &f, [9, 9, 9], [1, 1, 1], 1, Some(7)), 0);
    }

    #[test]
    fn text_scales_and_clips_vertically() {
        let f = Font::parse(&tiny()).unwrap();
        let mut c = Canvas::new(16, 3, None);
        assert_eq!(c.text(0, -1, "A", &f, [9, 9, 9], [1, 1, 1], 2, None), 16);
        // scale 2: glyph rows 0,0,1,1; y=-1 skips the first, so canvas rows = glyph rows 0,1,1.
        assert_eq!(c.pixel(15, 0), [9, 9, 9]);
        assert_eq!(c.pixel(15, 1), [1, 1, 1]);
        assert_eq!(c.pixel(15, 2), [1, 1, 1]);
    }

    #[test]
    fn rotate_cw_pixels_and_inverse_touch() {
        // Cross a strip boundary, include padding on both sides, and vary alpha.
        let mut src = Canvas::new(19, 3, Some(23));
        let mut dst = Canvas::new(3, 19, Some(5));
        dst.buf.fill(0xaa);
        for y in 0..3 {
            for x in 0..19 {
                let offset = y * src.stride + x * 4;
                src.buf[offset..offset + 4].copy_from_slice(&[x as u8, y as u8, 9, 17]);
            }
        }
        src.blit_rotated_90_cw(&mut dst);
        for py in 0..19 {
            for px in 0..3 {
                let offset = py * dst.stride + px * 4;
                let (x, y) = (py as i32, 2 - px as i32);
                assert_eq!(&dst.buf[offset..offset + 4], &[x as u8, y as u8, 9, 17]);
                assert_eq!(
                    Rotation::Landscape90.map_point(px as i32, py as i32, 3, 19),
                    (x, y)
                );
            }
            assert_eq!(
                &dst.buf[py * dst.stride + 12..(py + 1) * dst.stride],
                &[0xaa; 8]
            );
        }
        for kind in [Gesture::Down, Gesture::Move, Gesture::Up] {
            let ev = kind(0, 18);
            assert_eq!(Rotation::Landscape90.map_gesture(ev, 3, 19), kind(18, 2));
            assert_eq!(Rotation::Portrait.map_gesture(ev, 3, 19), ev);
        }
        assert_eq!(Rotation::Landscape90.map_point(3, -1, 3, 19), (-1, -1));
    }

    #[test]
    fn rotated_blit_clips_without_touching_uncovered_pixels() {
        let mut src = Canvas::new(3, 2, None);
        src.fill(0, 1, 3, 1, [7, 8, 9]);
        let mut dst = Canvas::new(1, 4, None);
        src.blit_rotated_90_cw(&mut dst);
        assert_eq!(dst.pixel(0, 0), [7, 8, 9]);
        assert_eq!(dst.pixel(0, 2), [7, 8, 9]);
        assert_eq!(dst.pixel(0, 3), [0; 3]);
        let mut narrow = Canvas::new(20, 2, Some(1));
        assert_eq!(narrow.stride, 80);
        narrow.fill(0, 0, 20, 2, [255; 3]);
        narrow.blit_rotated_90_cw(&mut dst);
        assert_eq!(dst.pixel(0, 0), [255; 3]);
        assert_eq!(dst.pixel(0, 1), [255; 3]);
        src.blit_rotated_90_cw(&mut Canvas::new(0, 4, None));
    }
}
