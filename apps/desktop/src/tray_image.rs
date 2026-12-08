//! The tray icon, drawn in code: the cloud of the app icon
//! (`scripts/make_icons.py`, the same shapes), rasterised with 4×4
//! supersampling. No image decoder needed.
//!
//! The state shows as a shape punched out of the cloud (a [`Badge`]), not a
//! colour: macOS menu bar icons are monochrome templates.

/// Width and height of the tray icon in pixels (22 pt at 2× on macOS).
pub(crate) const SIZE: u32 = 44;

const SUPERSAMPLE: u32 = 4;

// The cloud, in a 1000-unit space (as in `scripts/make_icons.py`): a big
// bump in the middle, two equal ones beside it, on a capsule with a flat
// bottom. Symmetric, so it stands level.
const CIRCLES: [(f32, f32, f32); 3] = [(320., 545., 150.), (500., 450., 210.), (680., 545., 150.)];
const CAPSULE: ((f32, f32), (f32, f32), f32) = ((260., 620.), (740., 620.), 150.);
// Bounding box of the cloud.
const MIN: (f32, f32) = (110., 240.);
const MAX: (f32, f32) = (890., 770.);
/// Where the cloud's flat bottom lies, in icon pixels: on a pixel edge, so
/// it's one crisp line.
const BOTTOM: f32 = 36.0;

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

/// A shape punched out of the cloud, for the sync state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Badge {
    /// In sync: the plain cloud.
    None,
    /// Syncing: three dots.
    Dots,
    /// Paused: two bars.
    Pause,
    /// Conflicts: an exclamation mark.
    Exclaim,
    /// Needs the user: a cross.
    Cross,
    /// Offline: a slash across.
    Slash,
}

/// Distance from (x, y) to the segment a–b.
fn to_segment(x: f32, y: f32, a: (f32, f32), b: (f32, f32)) -> f32 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let t = (((x - a.0) * dx + (y - a.1) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
    ((x - a.0 - t * dx).powi(2) + (y - a.1 - t * dy).powi(2)).sqrt()
}

/// Whether the badge covers (x, y), in icon pixels.
fn in_badge(badge: Badge, x: f32, y: f32) -> bool {
    let dot = |cx: f32, cy: f32, r: f32| (x - cx).powi(2) + (y - cy).powi(2) <= r * r;
    let rect =
        |x0: f32, x1: f32, y0: f32, y1: f32| (x0..=x1).contains(&x) && (y0..=y1).contains(&y);
    match badge {
        Badge::None => false,
        Badge::Dots => dot(14.0, 26.0, 2.6) || dot(22.0, 26.0, 2.6) || dot(30.0, 26.0, 2.6),
        Badge::Pause => rect(16.5, 20.0, 19.0, 32.0) || rect(24.0, 27.5, 19.0, 32.0),
        Badge::Exclaim => rect(20.2, 23.8, 16.0, 27.0) || dot(22.0, 31.0, 2.1),
        Badge::Cross => {
            to_segment(x, y, (16.5, 19.5), (27.5, 31.5)) <= 1.9
                || to_segment(x, y, (27.5, 19.5), (16.5, 31.5)) <= 1.9
        }
        Badge::Slash => to_segment(x, y, (8.0, 38.0), (36.0, 6.0)) <= 2.4,
    }
}

/// RGBA pixels (`SIZE` × `SIZE`) of the cloud in `rgb`, transparent elsewhere.
#[cfg(test)]
pub(crate) fn cloud_rgba(rgb: [u8; 3]) -> Vec<u8> {
    icon_rgba(rgb, Badge::None)
}

/// RGBA pixels (`SIZE` × `SIZE`) of the cloud in `rgb` with `badge` punched
/// out, transparent elsewhere.
pub(crate) fn icon_rgba(rgb: [u8; 3], badge: Badge) -> Vec<u8> {
    let margin = 2.0;
    let usable = SIZE as f32 - 2.0 * margin;
    let scale = usable / (MAX.0 - MIN.0); // width is the larger extent
    let offset_x = margin;
    let offset_y = BOTTOM - (MAX.1 - MIN.1) * scale;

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
                    if inside_cloud(x, y) && !in_badge(badge, fx, fy) {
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
    fn badges_are_punched_out() {
        let plain = cloud_rgba([0, 0, 0]);
        for badge in [
            Badge::Dots,
            Badge::Pause,
            Badge::Exclaim,
            Badge::Cross,
            Badge::Slash,
        ] {
            let px = icon_rgba([0, 0, 0], badge);
            let solid = |p: &[u8]| p.chunks(4).filter(|c| c[3] == 255).count();
            assert!(
                solid(&px) < solid(&plain),
                "{badge:?} removes some of the cloud"
            );
            assert!(
                solid(&px) > solid(&plain) / 2,
                "{badge:?} leaves the cloud recognisable"
            );
        }
    }

    #[test]
    fn cloud_is_symmetric_and_level() {
        let px = cloud_rgba([0, 0, 0]);
        for y in 0..SIZE {
            for x in 0..SIZE / 2 {
                assert_eq!(
                    alpha_at(&px, x, y),
                    alpha_at(&px, SIZE - 1 - x, y),
                    "mirrored at ({x},{y})"
                );
            }
        }
        // The flat bottom: the last row is solid across the middle, the
        // one below it empty.
        let last = BOTTOM as u32 - 1;
        assert!((10..SIZE - 10).all(|x| alpha_at(&px, x, last) == 255));
        assert!((0..SIZE).all(|x| alpha_at(&px, x, last + 1) == 0));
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
