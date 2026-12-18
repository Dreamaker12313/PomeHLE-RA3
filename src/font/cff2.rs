// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! CFF2 ends a glyph without an endchar operator. ttf-parser 0.15.2
//! closes contours at the next move but can leave the last contour open.
//! A missing edge leaves a winding contribution in every subsequent row.

use ab_glyph_rasterizer::{point, Point, Rasterizer};
use rusttype::{OutlineBuilder, PositionedGlyph};

struct Outline {
    raster: Rasterizer,
    start: Option<Point>,
    pen: Point,
}

impl Outline {
    fn new(width: usize, height: usize) -> Self {
        Self {
            raster: Rasterizer::new(width, height),
            start: None,
            pen: point(0., 0.),
        }
    }

    fn finish(mut self) -> Rasterizer {
        self.close();
        self.raster
    }
}

impl OutlineBuilder for Outline {
    fn move_to(&mut self, x: f32, y: f32) {
        self.close();
        self.pen = point(x, y);
        self.start = Some(self.pen);
    }

    fn line_to(&mut self, x: f32, y: f32) {
        let end = point(x, y);
        self.raster.draw_line(self.pen, end);
        self.pen = end;
    }

    fn quad_to(&mut self, x: f32, y: f32, x1: f32, y1: f32) {
        let end = point(x1, y1);
        self.raster.draw_quad(self.pen, point(x, y), end);
        self.pen = end;
    }

    fn curve_to(&mut self, x: f32, y: f32, x1: f32, y1: f32, x2: f32, y2: f32) {
        let end = point(x2, y2);
        self.raster
            .draw_cubic(self.pen, point(x, y), point(x1, y1), end);
        self.pen = end;
    }

    fn close(&mut self) {
        if let Some(start) = self.start.take() {
            self.raster.draw_line(self.pen, start);
            self.pen = start;
        }
    }
}

pub(super) fn draw(glyph: &PositionedGlyph<'_>, pixel: impl FnMut(u32, u32, f32)) {
    let Some(bounds) = glyph.pixel_bounding_box() else {
        return;
    };
    let mut outline = Outline::new(bounds.width() as usize, bounds.height() as usize);
    if glyph.build_outline(&mut outline) {
        outline.finish().for_each_pixel_2d(pixel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn implicit_close_matches_explicit_close_and_leaves_lower_rows_clear() {
        for explicit in [false, true] {
            let mut outline = Outline::new(8, 8);
            for x in [1., 5.] {
                outline.move_to(x, 1.);
                outline.line_to(x + 2., 1.);
                outline.line_to(x + 2., 4.);
                outline.line_to(x, 4.);
                if explicit {
                    outline.close();
                }
            }
            outline.finish().for_each_pixel_2d(|x, y, coverage| {
                let inside = (1..4).contains(&y) && matches!(x, 1 | 2 | 5 | 6);
                assert_eq!(coverage, if inside { 1. } else { 0. });
            });
        }
    }
}
