/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! Image decoding.
//!
//! Currently, supports PNG (treated as 8-bit sRGB), JPEG, BMP and GIF files.
//!
//! Implemented as a wrapper around the C library stb_image, since it supports
//! "CgBI" PNG files (an Apple proprietary extension used in iPhone OS apps).
//!
//! This module also exposes decompression for Imagination Technologies' PVRTC
//! format, implementing as a wrapper around their decoder from the PowerVR
//! SDK.
//!
//! References:
//! - "Supported Image Formats" in [Loading Images](https://developer.apple.com/library/archive/documentation/2DDrawing/Conceptual/DrawingPrintingiOS/LoadingImages/LoadingImages.html)

use std::ffi::{c_int, c_uchar, CStr};

use PomeHLE_pvrt_decompress_wrapper::*;
use PomeHLE_stb_image_wrapper::*;

pub struct Image {
    pixels: PixelStore,
    dimensions: (u32, u32),
    // Source alpha presence; storage remains premultiplied RGBA8.
    has_alpha: bool,
}

enum PixelStore {
    StbImage(*mut c_uchar),
    Vec(Vec<u8>),
}

const PNG_MAGIC_NUMBER: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];

impl Image {
    #[cfg(any(target_os = "android", test))]
    pub(crate) fn encoded_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
        let len = bytes.len().try_into().ok()?;
        let (mut width, mut height) = (0, 0);
        let valid = unsafe {
            stbi_info_from_memory(
                bytes.as_ptr(),
                len,
                &mut width,
                &mut height,
                std::ptr::null_mut(),
            )
        };
        (valid != 0 && width > 0 && height > 0).then_some((width as u32, height as u32))
    }

    /// Box-filter a large image for display in the Android game library.
    #[cfg(any(target_os = "android", test))]
    pub(crate) fn reduce_for_icon(mut self, max_edge: u32) -> Self {
        while self.dimensions.0.max(self.dimensions.1) > max_edge {
            let (width, height) = self.dimensions;
            let (new_width, new_height) = (width.div_ceil(2), height.div_ceil(2));
            let mut pixels = Vec::with_capacity((new_width * new_height * 4) as usize);
            for y in (0..height).step_by(2) {
                for x in (0..width).step_by(2) {
                    let mut totals = [0u32; 4];
                    let mut count = 0;
                    for row in y..(y + 2).min(height) {
                        for col in x..(x + 2).min(width) {
                            let start = ((row * width + col) * 4) as usize;
                            for (sum, &channel) in
                                totals.iter_mut().zip(&self.pixels()[start..start + 4])
                            {
                                *sum += u32::from(channel);
                            }
                            count += 1;
                        }
                    }
                    pixels.extend(totals.map(|sum| ((sum + count / 2) / count) as u8));
                }
            }
            self = Self::from_pixels(new_width, new_height, pixels).with_alpha(self.has_alpha);
        }
        self
    }

    /// Wrap RGBA8 pixels.
    pub fn from_pixels(width: u32, height: u32, pixels: Vec<u8>) -> Self {
        assert_eq!(pixels.len(), (width * height * 4) as usize);
        Image {
            pixels: PixelStore::Vec(pixels),
            dimensions: (width, height),
            has_alpha: true,
        }
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Image, String> {
        let len: c_int = bytes.len().try_into().unwrap();

        let mut x: c_int = 0;
        let mut y: c_int = 0;
        let mut channels_in_file: c_int = 0;

        // TODO: we're currently assuming this is sRGB, can we check somehow?

        let pixels = unsafe {
            // stb_image's support for CgBI images is a bit incomplete:
            // - If we don't ask it to "convert to RGB" for us, it will load
            //   CgBI PNGs in BGR and normal PNGs as RGB, with no way to
            //   distinguish them!
            // - If we don't ask it to "unpremultiply" for us, it won't do the
            //   RGB conversion.
            // So this is the only correct way to use it. :(
            stbi_convert_iphone_png_to_rgb(1);
            stbi_set_unpremultiply_on_load(1);
            stbi_load_from_memory(
                bytes.as_ptr(),
                len,
                &mut x,
                &mut y,
                &mut channels_in_file,
                4,
            )
        };
        if pixels.is_null() {
            let reason = unsafe { CStr::from_ptr(stbi_failure_reason()) };
            return Err(reason.to_str().unwrap().to_string());
        }

        let width: u32 = x.try_into().unwrap();
        let height: u32 = y.try_into().unwrap();

        // (Un-un-)premultiply pixels to match iPhone OS's image loading.
        if bytes.starts_with(&PNG_MAGIC_NUMBER) {
            let len = width as usize * height as usize * 4;
            let pixels = unsafe { std::slice::from_raw_parts_mut(pixels, len) };
            let mut i = 0;
            while i < pixels.len() {
                let a = pixels[i + 3] as f32 / 255.0;
                pixels[i] = (pixels[i] as f32 * a) as u8;
                pixels[i + 1] = (pixels[i + 1] as f32 * a) as u8;
                pixels[i + 2] = (pixels[i + 2] as f32 * a) as u8;
                i += 4;
            }
        }

        Ok(Image {
            pixels: PixelStore::StbImage(pixels),
            dimensions: (width, height),
            has_alpha: matches!(channels_in_file, 2 | 4),
        })
    }

    /// TODO: This shouldn't really exist, it's a workaround for `CGImage`
    /// relying on this type and should be removed once it can be refactored.
    pub fn from_pixel_vec(pixels: Vec<u8>, dimensions: (u32, u32)) -> Image {
        assert!(dimensions.0 as usize * 4 * dimensions.1 as usize == pixels.len());
        Image {
            pixels: PixelStore::Vec(pixels),
            dimensions,
            has_alpha: true,
        }
    }

    /// Whether the source or operation contains an alpha channel.
    pub fn has_alpha(&self) -> bool {
        self.has_alpha
    }

    /// Preserve alpha metadata when transforming normalized RGBA pixels.
    pub(crate) fn with_alpha(mut self, has_alpha: bool) -> Self {
        self.has_alpha = has_alpha;
        self
    }

    pub fn dimensions(&self) -> (u32, u32) {
        self.dimensions
    }

    /// Get image data as bytes (8 bits per channel sRGB RGBA with premultiplied
    /// alpha). Rows are in top-to-bottom order.
    pub fn pixels(&self) -> &[u8] {
        match self.pixels {
            PixelStore::Vec(ref vec) => vec,
            PixelStore::StbImage(ptr) => unsafe {
                std::slice::from_raw_parts(
                    ptr,
                    self.dimensions.0 as usize * self.dimensions.1 as usize * 4,
                )
            },
        }
    }

    fn pixels_mut(&mut self) -> &mut [u8] {
        match self.pixels {
            PixelStore::Vec(ref mut vec) => vec,
            PixelStore::StbImage(ptr) => unsafe {
                std::slice::from_raw_parts_mut(
                    ptr,
                    self.dimensions.0 as usize * self.dimensions.1 as usize * 4,
                )
            },
        }
    }

    /// Get value of a pixel as linear RGBA (not sRGB!) with premultiplied
    /// alpha. 0 on the y axis is the top of the image.
    ///
    /// Returns [None] if `at` is out-of-bounds.
    pub fn get_pixel(&self, at: (i32, i32)) -> Option<(f32, f32, f32, f32)> {
        let (x, y) = at;
        let (x_usize, y_usize) = (x as usize, y as usize);
        let (width, height) = self.dimensions;
        let (width, height) = (width as usize, height as usize);
        if x >= 0 && x_usize < width && y >= 0 && y_usize < height {
            let rgba = &self.pixels()[y_usize * width * 4 + x_usize * 4..][..4];
            let [r, g, b, a]: [u8; 4] = rgba.try_into().unwrap();
            Some((
                gamma_decode_u8(r),
                gamma_decode_u8(g),
                gamma_decode_u8(b),
                a as f32 / 255.0, // alpha is linear
            ))
        } else {
            None
        }
    }

    // TODO: Eventually this should be in Core Animation instead?
    /// Modify the image to mask it with one to four anti-aliased rounded
    /// corners, and add sheen if desired.
    pub fn round_corners(&mut self, radius: f32, four_corners: bool, add_sheen: bool) {
        self.has_alpha = true;
        let (width, height) = self.dimensions();
        let (w_usize, h_usize) = (width as usize, height as usize);
        let (w, h) = (width as f32, height as f32);

        let (right_corners_begin, bottom_corners_begin) = if four_corners {
            (w - radius - 1.0, h - radius - 1.0)
        } else {
            (f32::INFINITY, f32::INFINITY)
        };
        let (sheen_center_x, sheen_center_y, sheen_radius) = if add_sheen {
            (w / 2.0, -(h / 2.0), h)
        } else {
            (f32::INFINITY, f32::INFINITY, 0.0)
        };
        for y_usize in 0..h_usize {
            for x_usize in 0..w_usize {
                let x = x_usize as f32;
                let y = y_usize as f32;

                let corner_x = (radius - x).max(x - right_corners_begin);
                let corner_y = (radius - y).max(y - bottom_corners_begin);
                let corner_circle_distance = corner_x.hypot(corner_y);
                let x_edge_distance = (x).min(w - x - 1.0);
                let y_edge_distance = (y).min(h - y - 1.0);
                let actual_corner_distance = x_edge_distance.hypot(y_edge_distance);
                let rounded_edge_distance = x_edge_distance
                    .min(y_edge_distance)
                    .min((radius.max(actual_corner_distance) - corner_circle_distance).max(0.0));
                let icon_opacity = if corner_x > 0.0 && corner_y > 0.0 {
                    // Bad approximation of the pixel coverage of a filled arc.
                    let distance = (corner_circle_distance - radius).clamp(0.0, 1.0);
                    let area = distance * distance;
                    1.0 - area
                } else {
                    1.0
                };
                let sheen_opacity = {
                    let distance = (x - sheen_center_x).hypot(y - sheen_center_y);
                    // Bad approximation of the pixel coverage of a filled arc.
                    let distance = (distance - sheen_radius).clamp(0.0, 1.0);
                    let area = distance * distance;
                    // The sheen is stronger at the top and close to edges.
                    let taper = (1.0
                        - ((y / h).sqrt() / 2.0)
                        - (rounded_edge_distance / (h).hypot(w)).sqrt() / 2.0)
                        * 0.75;
                    // There is also extra shinyness around the rim.
                    (1.0 - area) * taper
                };
                let rgba = &mut self.pixels_mut()[y_usize * w_usize * 4 + x_usize * 4..][..4];
                for channel in rgba.iter_mut() {
                    *channel = (*channel as f32 * icon_opacity * (1.0 - sheen_opacity)
                        + 255.0 * icon_opacity * sheen_opacity)
                        as u8;
                }
            }
        }
    }

    /// Writes an RGBA image to a PNG file using stb_image_write_png_to_func
    /// This is used by `UIImageWriteToSavedPhotosAlbum` to save images
    ///
    /// Parameters:
    /// - `ctx_ptr`: Context pointer used by the stb write callback.
    /// - `w`: Image width in pixels.
    /// - `h`: Image height in pixels.
    /// - `rgba`: Raw pixel buffer in RGBA8888 format.
    /// - `stride`: Number of bytes per image row (normally `width * 4`).
    ///
    /// Returns:
    /// The return value from `stbi_write_png`:
    /// - non-zero on success
    /// - zero on failure.
    pub fn write_png_image(
        &self,
        ctx_ptr: *mut std::ffi::c_void,
        w: i32,
        h: i32,
        rgba: &[u8],
        stride: i32,
    ) -> i32 {
        unsafe extern "C" fn write_cb(
            context: *mut std::ffi::c_void,
            data: *mut std::ffi::c_void,
            size: std::ffi::c_int,
        ) {
            if context.is_null() || data.is_null() || size <= 0 {
                return;
            }
            let out: &mut Vec<u8> = &mut *(context as *mut Vec<u8>);
            let bytes = std::slice::from_raw_parts(data as *const u8, size as usize);
            out.extend_from_slice(bytes);
        }

        unsafe {
            stbi_write_png_to_func(
                Some(write_cb),
                ctx_ptr,
                w,
                h,
                4,
                rgba.as_ptr().cast(),
                stride,
            )
        }
    }
}

impl Clone for Image {
    fn clone(&self) -> Image {
        // Note: implicitly converts pixel storage from StbImage to Vec
        // (if needed)
        Image::from_pixel_vec(self.pixels().to_vec(), self.dimensions).with_alpha(self.has_alpha)
    }
}

impl Drop for Image {
    fn drop(&mut self) {
        match self.pixels {
            PixelStore::StbImage(ptr) => unsafe { stbi_image_free(ptr.cast()) },
            PixelStore::Vec(_) => (),
        }
    }
}

/// Approximate implementation of sRGB gamma encoding.
pub fn gamma_encode(intensity: f32) -> f32 {
    // TODO: This doesn't implement the linear section near zero.
    intensity.powf(1.0 / 2.2)
}
/// Approximate implementation of sRGB gamma decoding.
pub fn gamma_decode(intensity: f32) -> f32 {
    // TODO: This doesn't implement the linear section near zero.
    intensity.powf(2.2)
}
/// Equivalent to `gamma_decode(v as f32 / 255.0)`, but using a lookup table
/// rather than `powf`, since this is done for every pixel drawn.
pub fn gamma_decode_u8(v: u8) -> f32 {
    static TABLE: std::sync::OnceLock<[f32; 256]> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| std::array::from_fn(|i| gamma_decode(i as f32 / 255.0)))[v as usize]
}

/// Decodes Imagination Technologies' PVRTC texture compression format to
/// RGBA (8 bits per channel).
///
/// `is_opaque` must be `true` for the `COMPRESSED_RGB_PVRTC_*` (no-alpha)
/// internal formats and `false` for the `COMPRESSED_RGBA_PVRTC_*` variants.
/// Per the `IMG_texture_compression_pvrtc` extension spec, the RGB variants
/// have a base internal format of `RGB`, so sampling them must yield an alpha
/// of 1.0 — exactly as real PowerVR / Apple hardware does. The underlying
/// PVRTDecompress routine always produces a per-texel alpha value (PVRTC
/// blocks can individually opt into a "transparent" colour mode regardless of
/// the requested internal format), so for the opaque formats we overwrite the
/// decoded alpha with 0xFF. Without this, opaque textures uploaded as GL_RGBA
/// keep the decoder's stray sub-255 alpha and, when the app has GL_BLEND
/// enabled with GL_SRC_ALPHA, blend away to nothing — producing a black
/// screen while audio and input keep working.
/// How many threads to use for a PVRTC decode. Capped at 4: the emulator's CPU
/// JIT threads are usually busy at the same time, and the decode is memory
/// bandwidth bound long before it runs out of cores.
fn pvrtc_decode_threads() -> u32 {
    if crate::env_flag_cached!("POMEHLE_PVRTC_SINGLE_THREAD") {
        return 1;
    }
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(4) as u32
}

pub fn decode_pvrtc(pvrtc_data: &[u8], is_2bit: bool, width: u32, height: u32) -> Vec<u32> {
    decode_pvrtc_with_alpha(pvrtc_data, is_2bit, width, height, false)
}

/// Like [decode_pvrtc], but lets the caller declare whether the source format
/// is one of the opaque `COMPRESSED_RGB_PVRTC_*` variants (`is_opaque = true`).
pub fn decode_pvrtc_with_alpha(
    pvrtc_data: &[u8],
    is_2bit: bool,
    width: u32,
    height: u32,
    is_opaque: bool,
) -> Vec<u32> {
    // This formula is from the IMG_texture_compression_pvrtc extension spec.
    let expected_size = if is_2bit {
        (width.max(16) as usize * height.max(8) as usize * 2).div_ceil(8)
    } else {
        (width.max(8) as usize * height.max(8) as usize * 4).div_ceil(8)
    };
    assert!(pvrtc_data.len() == expected_size);

    let rgba8_word_count = width as usize * height as usize;
    let mut rgba8_data = Vec::with_capacity(rgba8_word_count);
    // Decoding a big atlas on one core takes tens of milliseconds and happens
    // on the frame thread while the game is streaming in a new model, so
    // spread it over a few cores. The decoder splits by row-of-words and the
    // result is bit-identical to the single-threaded path.
    let threads = pvrtc_decode_threads();
    let started = std::time::Instant::now();
    unsafe {
        let consumed_size = if threads > 1 {
            PomeHLE_decompress_pvrtc_mt(
                pvrtc_data.as_ptr() as *const _,
                is_2bit,
                width,
                height,
                // The interface says `uint8_t *` but the source works with
                // 32-bit words, so using Vec<u32> seems more appropriate.
                rgba8_data.as_mut_ptr() as *mut u8,
                threads,
            )
        } else {
            PomeHLE_decompress_pvrtc(
                pvrtc_data.as_ptr() as *const _,
                is_2bit,
                width,
                height,
                rgba8_data.as_mut_ptr() as *mut u8,
            )
        };
        assert_eq!(consumed_size as usize, expected_size);
        rgba8_data.set_len(rgba8_word_count);
    };

    let elapsed = started.elapsed();
    if elapsed.as_millis() >= 25 {
        log!(
            "PVRTC decode {}x{} {}bpp took {:.1} ms ({} threads); this is a \
             one-off cost when a game first loads the texture",
            width,
            height,
            if is_2bit { 2 } else { 4 },
            elapsed.as_secs_f64() * 1000.0,
            threads,
        );
    }

    if is_opaque {
        // Force alpha to fully opaque (the high byte of each little-endian
        // RGBA8 word). The RGB-PVRTC base internal format is RGB, so the
        // sampled alpha must be 1.0 on real hardware.
        for word in rgba8_data.iter_mut() {
            *word |= 0xFF00_0000;
        }
    }

    rgba8_data
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoded_source_alpha_presence_is_preserved() {
        let cases = [
            (
                &include_bytes!("../tests/fixtures/synthetic-opaque.jpg")[..],
                false,
            ),
            (
                &include_bytes!("../tests/fixtures/synthetic-opaque.png")[..],
                false,
            ),
            (
                &include_bytes!("../tests/fixtures/synthetic-transparent.png")[..],
                true,
            ),
            (
                &include_bytes!("../tests/fixtures/synthetic-palette-alpha.png")[..],
                true,
            ),
        ];
        for (encoded, alpha) in cases {
            let image = Image::from_bytes(encoded).unwrap();
            assert_eq!(image.has_alpha(), alpha);
            assert_eq!(image.clone().has_alpha(), alpha);
            assert_eq!(image.pixels().len(), 4);
        }
    }

    /// Deterministic pseudo-random compressed data, so the test does not need
    /// a fixture file.
    fn fake_pvrtc(width: u32, height: u32, is_2bit: bool) -> Vec<u8> {
        let bpp = if is_2bit { 2 } else { 4 };
        let size =
            (width.max(if is_2bit { 16 } else { 8 }) as usize * height.max(8) as usize * bpp)
                .div_ceil(8);
        let mut state: u32 = 0x1234_5678;
        (0..size)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (state >> 16) as u8
            })
            .collect()
    }

    /// The multi-threaded decoder splits by row-of-words. Every quadrant of
    /// every word is written by exactly one iteration, so the result must be
    /// bit-identical to the single-threaded path; a mismatch would mean a
    /// race or an off-by-one in the split.
    #[test]
    fn pvrtc_parallel_decode_matches_single_thread() {
        for &(width, height, is_2bit) in &[
            (256u32, 256u32, false),
            (512, 128, false),
            (256, 256, true),
            (128, 64, false),
        ] {
            let data = fake_pvrtc(width, height, is_2bit);
            let mut single = vec![0u8; width as usize * height as usize * 4];
            let mut parallel = vec![0u8; width as usize * height as usize * 4];
            unsafe {
                PomeHLE_decompress_pvrtc(
                    data.as_ptr() as *const _,
                    is_2bit,
                    width,
                    height,
                    single.as_mut_ptr(),
                );
                PomeHLE_decompress_pvrtc_mt(
                    data.as_ptr() as *const _,
                    is_2bit,
                    width,
                    height,
                    parallel.as_mut_ptr(),
                    4,
                );
            }
            assert_eq!(
                single, parallel,
                "parallel decode differs at {width}x{height}, 2bpp={is_2bit}"
            );
        }
    }
}
