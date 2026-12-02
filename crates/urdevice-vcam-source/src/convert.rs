//! YUY2 to RGB32 for the virtual camera (BT.601, limited range).
//!
//! The camera offers RGB32, the format Windows' own sample uses and the one the spike read back.
//! The desktop app sends YUY2, so the source converts each picture. Media Foundation reads RGB32
//! rows bottom-up when the stride is positive, so the rows are written in reverse order.

use crate::{FRAME_BYTES, FRAME_HEIGHT, FRAME_WIDTH};

/// Bytes of one RGB32 picture: four bytes a pixel.
pub const RGB32_BYTES: usize = FRAME_WIDTH as usize * FRAME_HEIGHT as usize * 4;

/// Convert one YUY2 picture to RGB32 (bytes B, G, R, unused). A picture of the wrong size
/// converts to black.
pub fn yuy2_to_rgb32(yuy2: &[u8]) -> Vec<u8> {
    let width = FRAME_WIDTH as usize;
    let height = FRAME_HEIGHT as usize;
    let mut out = vec![0u8; RGB32_BYTES];
    if yuy2.len() != FRAME_BYTES {
        return out;
    }
    for y in 0..height {
        let src_row = y * width * 2;
        // Picture row y goes to memory row `height - 1 - y`.
        let dst_row = (height - 1 - y) * width * 4;
        for x in (0..width).step_by(2) {
            let s = src_row + x * 2;
            let (y0, u, y1, v) = (yuy2[s], yuy2[s + 1], yuy2[s + 2], yuy2[s + 3]);
            for (k, luma) in [y0, y1].into_iter().enumerate() {
                let d = dst_row + (x + k) * 4;
                let [b, g, r] = to_bgr(luma, u, v);
                out[d] = b;
                out[d + 1] = g;
                out[d + 2] = r;
            }
        }
    }
    out
}

/// One pixel: limited-range YUV to BGR, clamped to 0..=255.
fn to_bgr(luma: u8, u: u8, v: u8) -> [u8; 3] {
    let c = i32::from(luma) - 16;
    let d = i32::from(u) - 128;
    let e = i32::from(v) - 128;
    let clamp = |x: i32| (x >> 8).clamp(0, 255) as u8;
    let r = clamp(298 * c + 409 * e + 128);
    let g = clamp(298 * c - 100 * d - 208 * e + 128);
    let b = clamp(298 * c + 516 * d + 128);
    [b, g, r]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A picture of black pixels: luma 16, chroma 128.
    fn black_yuy2() -> Vec<u8> {
        [16u8, 128, 16, 128].repeat(FRAME_BYTES / 4)
    }

    #[test]
    fn black_stays_black_and_the_size_is_four_bytes_a_pixel() {
        let rgb = yuy2_to_rgb32(&black_yuy2());
        assert_eq!(rgb.len(), RGB32_BYTES);
        assert!(rgb.iter().all(|&b| b == 0));
    }

    #[test]
    fn white_is_white() {
        let white = [235u8, 128, 235, 128].repeat(FRAME_BYTES / 4);
        let rgb = yuy2_to_rgb32(&white);
        assert_eq!(&rgb[..3], &[255, 255, 255]);
    }

    #[test]
    fn the_top_row_of_the_picture_is_the_last_row_in_memory() {
        // Only the first picture row is white.
        let mut yuy2 = black_yuy2();
        for px in yuy2[..FRAME_WIDTH as usize * 2].chunks_exact_mut(4) {
            px.copy_from_slice(&[235, 128, 235, 128]);
        }
        let rgb = yuy2_to_rgb32(&yuy2);
        let last_row = (FRAME_HEIGHT as usize - 1) * FRAME_WIDTH as usize * 4;
        assert_eq!(rgb[last_row], 255);
        assert_eq!(rgb[0], 0);
    }

    #[test]
    fn a_wrong_size_picture_converts_to_black() {
        let rgb = yuy2_to_rgb32(&[235u8; 8]);
        assert!(rgb.iter().all(|&b| b == 0));
    }
}
