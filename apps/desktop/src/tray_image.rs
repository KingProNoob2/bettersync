//! The tray icon, drawn in code: the cloud silhouette from `assets/icon.svg`,
//! rasterised with 4×4 supersampling. No image decoder needed.
//! Placeholder art until branding is settled (Q5).

/// Width and height of the tray icon in pixels (22 pt at 2× on macOS).
pub(crate) const SIZE: u32 = 44;

const SUPERSAMPLE: u32 = 4;

// Cloud geometry in the SVG's 1024-unit space: three circles plus a capsule.
const CIRCLES: [(f32, f32, f32); 3] = [(400., 560., 170.), (600., 470., 210.), (760., 600., 140.)];
const CAPSULE: ((f32, f32), (f32, f32), f32) = ((350., 650.), (690., 650.), 90.);
// Bounding box of the cloud in SVG units.
const MIN: (f32, f32) = (230., 260.);
const MAX: (f32, f32) = (900., 740.);

fn inside_cloud(x: f32, y: f32) -> bool {
    let in_circle = CIRCLES
        .iter()
        .any(|&(cx, cy, r)| (x - cx).powi(2) + (y - cy).powi(2) <= r * r);
    let ((ax, ay), (bx, _), r) = CAPSULE;
    // Horizontal capsule: distance to the segment from (ax, ay) to (bx, ay).
    let nearest_x = x.clamp(ax, bx);
    let in_capsule = (x - nearest_x).powi(2) + (y - ay).powi(2) <= r * r;
    in_circle || in_capsule
}

/// RGBA pixels (`SIZE` × `SIZE`) of the cloud in `rgb`, transparent elsewhere.
pub(crate) fn cloud_rgba(rgb: [u8; 3]) -> Vec<u8> {
    let margin = 2.0;
    let usable = SIZE as f32 - 2.0 * margin;
    let scale = usable / (MAX.0 - MIN.0); // width is the larger extent
    let offset_x = margin;
    let offset_y = (SIZE as f32 - (MAX.1 - MIN.1) * scale) / 2.0;

    let mut pixels = Vec::with_capacity((SIZE * SIZE * 4) as usize);
    for py in 0..SIZE {
        for px in 0..SIZE {
            let mut hits = 0;
            for sy in 0..SUPERSAMPLE {
                for sx in 0..SUPERSAMPLE {
                    let fx = px as f32 + (sx as f32 + 0.5) / SUPERSAMPLE as f32;
                    let fy = py as f32 + (sy as f32 + 0.5) / SUPERSAMPLE as f32;
                    let x = (fx - offset_x) / scale + MIN.0;
                    let y = (fy - offset_y) / scale + MIN.1;
                    if inside_cloud(x, y) {
                        hits += 1;
                    }
                }
            }
            let alpha = (hits * 255 / (SUPERSAMPLE * SUPERSAMPLE)) as u8;
            pixels.extend_from_slice(&[rgb[0], rgb[1], rgb[2], alpha]);
        }
    }
    pixels
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alpha_at(pixels: &[u8], x: u32, y: u32) -> u8 {
        pixels[((y * SIZE + x) * 4 + 3) as usize]
    }

    #[test]
    fn has_expected_size_and_colour() {
        let px = cloud_rgba([1, 2, 3]);
        assert_eq!(px.len(), (SIZE * SIZE * 4) as usize);
        assert_eq!(&px[..3], &[1, 2, 3]);
    }

    #[test]
    fn cloud_is_centred_with_transparent_corners() {
        let px = cloud_rgba([0, 0, 0]);
        assert_eq!(alpha_at(&px, SIZE / 2, SIZE / 2), 255, "centre is solid");
        for (x, y) in [(0, 0), (SIZE - 1, 0), (0, SIZE - 1), (SIZE - 1, SIZE - 1)] {
            assert_eq!(alpha_at(&px, x, y), 0, "corner ({x},{y}) is transparent");
        }
    }
}
