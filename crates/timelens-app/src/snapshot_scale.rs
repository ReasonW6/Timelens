//! Shrinking a captured display while its rows are read, so a 4K or 8K desktop
//! is never held whole in this process: only the small result and the few rows
//! that still add to it.

use std::collections::VecDeque;

use anyhow::{Context, Result};
use image::RgbaImage;

/// The size an image gets so that neither side is over `maximum`.
fn bounded(width: u32, height: u32, maximum: u32) -> (u32, u32) {
    if width <= maximum && height <= maximum {
        return (width, height);
    }
    let scale = f64::from(maximum) / f64::from(width.max(height));
    let side = |length: u32| (f64::from(length) * scale).round().max(1.0) as u32;
    (side(width), side(height))
}

/// The source pixels one resulting pixel is made of, along one side: the first,
/// and how much each from there on counts.
struct Span {
    first: usize,
    weights: Vec<f32>,
}

/// How each of `to` pixels is made of `from`, with the triangle filter
/// `image::imageops::resize` has.
fn spans(from: u32, to: u32) -> Vec<Span> {
    let ratio = from as f32 / to as f32;
    let reach = ratio.max(1.0);
    (0..to)
        .map(|index| {
            let centre = (index as f32 + 0.5) * ratio;
            let first = ((centre - reach).floor() as i64).clamp(0, i64::from(from) - 1) as usize;
            let end =
                ((centre + reach).ceil() as i64).clamp(first as i64 + 1, i64::from(from)) as usize;
            let mut weights = (first..end)
                .map(|pixel| (1.0 - ((pixel as f32 - (centre - 0.5)) / reach).abs()).max(0.0))
                .collect::<Vec<_>>();
            let sum = weights.iter().sum::<f32>();
            for weight in &mut weights {
                *weight /= sum;
            }
            Span { first, weights }
        })
        .collect()
}

/// Takes an image's rows from the top, three bytes a pixel, and gives the image
/// no larger than the maximum given.
pub(crate) struct Shrinker {
    columns: Vec<Span>,
    rows: Vec<Span>,
    /// The resulting rows still being added to, the topmost first, and the one
    /// to begin next.
    open: VecDeque<(usize, Vec<f32>)>,
    next: usize,
    /// The source row expected next, and it shrunk to the result's width.
    row: usize,
    line: Vec<f32>,
    pixels: Vec<u8>,
}

impl Shrinker {
    pub(crate) fn new(width: u32, height: u32, maximum: u32) -> Self {
        let (to_width, to_height) = bounded(width, height, maximum);
        Self::to(width, height, to_width, to_height)
    }

    /// From one size to another, both of at least one pixel.
    pub(crate) fn to(width: u32, height: u32, to_width: u32, to_height: u32) -> Self {
        Self {
            columns: spans(width, to_width),
            rows: spans(height, to_height),
            open: VecDeque::new(),
            next: 0,
            row: 0,
            line: vec![0.0; to_width as usize * 3],
            pixels: Vec::with_capacity(to_width as usize * to_height as usize * 4),
        }
    }

    pub(crate) fn push(&mut self, rgb: &[u8]) {
        for (span, pixel) in self.columns.iter().zip(self.line.chunks_exact_mut(3)) {
            let mut sums = [0.0_f32; 3];
            let source = &rgb[span.first * 3..(span.first + span.weights.len()) * 3];
            for (source, weight) in source.chunks_exact(3).zip(&span.weights) {
                for (sum, value) in sums.iter_mut().zip(source) {
                    *sum += f32::from(*value) * weight;
                }
            }
            pixel.copy_from_slice(&sums);
        }
        while self
            .rows
            .get(self.next)
            .is_some_and(|span| span.first <= self.row)
        {
            self.open.push_back((self.next, vec![0.0; self.line.len()]));
            self.next += 1;
        }
        for (index, sums) in &mut self.open {
            let span = &self.rows[*index];
            if let Some(weight) = span.weights.get(self.row - span.first) {
                for (sum, value) in sums.iter_mut().zip(&self.line) {
                    *sum += value * weight;
                }
            }
        }
        self.row += 1;
        while let Some((index, _)) = self.open.front() {
            let span = &self.rows[*index];
            if span.first + span.weights.len() > self.row {
                break;
            }
            let (_, sums) = self.open.pop_front().expect("a row is open");
            for pixel in sums.chunks_exact(3) {
                let byte = |value: f32| value.round().clamp(0.0, 255.0) as u8;
                self.pixels
                    .extend([byte(pixel[0]), byte(pixel[1]), byte(pixel[2]), 255]);
            }
        }
    }

    /// The small image, once every row was given.
    pub(crate) fn finish(self) -> Result<RgbaImage> {
        RgbaImage::from_raw(
            self.columns.len() as u32,
            self.rows.len() as u32,
            self.pixels,
        )
        .context("the captured image is incomplete")
    }
}

/// Lays a drawing over `image` with its top-left corner at `x`, `y`, given how
/// it comes out on black and on white: what differs lets the image through, and
/// what inverts the background inverts it here too.
pub(crate) fn lay_over(
    image: &mut RgbaImage,
    on_black: &RgbaImage,
    on_white: &RgbaImage,
    x: i64,
    y: i64,
) {
    for (column, row, black) in on_black.enumerate_pixels() {
        let (Ok(to_x), Ok(to_y)) = (
            u32::try_from(x + i64::from(column)),
            u32::try_from(y + i64::from(row)),
        ) else {
            continue;
        };
        if to_x >= image.width() || to_y >= image.height() {
            continue;
        }
        let white = on_white.get_pixel(column, row);
        let under = image.get_pixel_mut(to_x, to_y);
        for channel in 0..3 {
            let (black, white) = (i32::from(black[channel]), i32::from(white[channel]));
            let through = f32::from(under[channel]) * (white - black) as f32 / 255.0;
            under[channel] = (black as f32 + through).round().clamp(0.0, 255.0) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, imageops::FilterType};

    fn picture(width: u32, height: u32) -> RgbaImage {
        RgbaImage::from_fn(width, height, |x, y| {
            Rgba([
                (x * 37 + y * 11) as u8,
                (x * y) as u8,
                if (x / 3 + y / 5) % 2 == 0 { 240 } else { 15 },
                255,
            ])
        })
    }

    fn shrink(image: &RgbaImage, maximum: u32) -> RgbaImage {
        let mut shrinker = Shrinker::new(image.width(), image.height(), maximum);
        for row in image.rows() {
            let rgb = row.flat_map(|pixel| [pixel[0], pixel[1], pixel[2]]);
            shrinker.push(&rgb.collect::<Vec<_>>());
            // Only the rows still being added to are held.
            assert!(shrinker.open.len() <= 3, "{}", shrinker.open.len());
        }
        shrinker.finish().unwrap()
    }

    #[test]
    fn a_large_display_shrinks_as_a_whole_image_would() {
        for (width, height, maximum) in [
            (384, 216, 128),
            (216, 384, 128),
            (257, 131, 100),
            (200, 3, 7),
        ] {
            let image = picture(width, height);
            let shrunk = shrink(&image, maximum);
            let whole = image::imageops::resize(
                &image,
                shrunk.width(),
                shrunk.height(),
                FilterType::Triangle,
            );
            assert_eq!(shrunk.width().max(shrunk.height()), maximum);
            for (ours, theirs) in shrunk.pixels().zip(whole.pixels()) {
                assert!(
                    ours.0.iter().zip(theirs.0).all(|(a, b)| a.abs_diff(b) <= 1),
                    "{ours:?} is not {theirs:?} in {width}x{height}"
                );
            }
        }
    }

    #[test]
    fn a_small_display_keeps_its_pixels() {
        let image = picture(64, 40);
        assert_eq!(shrink(&image, 64), image);
    }

    #[test]
    fn missing_rows_give_no_image() {
        let mut shrinker = Shrinker::new(4, 4, 4);
        shrinker.push(&[0; 12]);
        assert!(shrinker.finish().is_err());
    }

    #[test]
    fn a_pointer_covers_blends_and_inverts_what_is_under_it() {
        let mut image = RgbaImage::from_pixel(3, 1, Rgba([200, 100, 0, 255]));
        // Opaque red, half-transparent black, and inverting; the last one falls
        // off the edge.
        let black = [
            [255, 0, 0, 255],
            [0, 0, 0, 255],
            [255, 255, 255, 255],
            [9, 9, 9, 255],
        ];
        let white = [
            [255, 0, 0, 255],
            [128, 128, 128, 255],
            [0, 0, 0, 255],
            [9, 9, 9, 255],
        ];
        let drawn = |pixels: [[u8; 4]; 4]| RgbaImage::from_raw(4, 1, pixels.concat()).unwrap();
        lay_over(&mut image, &drawn(black), &drawn(white), 0, 0);
        assert_eq!(image.get_pixel(0, 0).0, [255, 0, 0, 255]);
        assert_eq!(image.get_pixel(1, 0).0, [100, 50, 0, 255]);
        assert_eq!(image.get_pixel(2, 0).0, [55, 155, 255, 255]);
        // Partly off the left and top edges.
        lay_over(&mut image, &drawn(black), &drawn(white), -3, 0);
        assert_eq!(image.get_pixel(0, 0).0, [9, 9, 9, 255]);
        lay_over(&mut image, &drawn(black), &drawn(white), 0, -1);
        assert_eq!(image.get_pixel(0, 0).0, [9, 9, 9, 255]);
    }
}
