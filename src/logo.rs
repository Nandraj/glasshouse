//! The Glasshouse logo (same geometry as `assets/logo.svg`, 64x64 design grid),
//! rasterised with 4x4 supersampling. Used for the tray icon.

type P = (f32, f32);

fn dist_to_segment(p: P, a: P, b: P) -> f32 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len2 = dx * dx + dy * dy;
    let t = if len2 == 0.0 { 0.0 } else { (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / len2).clamp(0.0, 1.0) };
    ((p.0 - (a.0 + t * dx)).powi(2) + (p.1 - (a.1 + t * dy)).powi(2)).sqrt()
}

fn in_rounded_rect(p: P, r: f32) -> bool {
    let (cx, cy) = (p.0.clamp(r, 64.0 - r), p.1.clamp(r, 64.0 - r));
    p.0 >= 0.0 && p.1 >= 0.0 && p.0 <= 64.0 && p.1 <= 64.0 && (p.0 - cx).powi(2) + (p.1 - cy).powi(2) <= r * r
}

/// Returns (is_inside_logo, white_amount 0..1) for a point in design coordinates.
fn sample(p: P) -> Option<f32> {
    if !in_rounded_rect(p, 14.0) {
        return None;
    }
    let mut white = 0.0f32;
    if p.0 >= 14.0 && p.0 <= 50.0 && p.1 >= 30.0 && p.1 <= 54.0 {
        white = 0.18; // glass
    }
    let thick: [(P, P); 5] = [
        ((8.0, 30.0), (32.0, 10.0)),
        ((32.0, 10.0), (56.0, 30.0)),
        ((14.0, 30.0), (14.0, 54.0)),
        ((14.0, 54.0), (50.0, 54.0)),
        ((50.0, 54.0), (50.0, 30.0)),
    ];
    if thick.iter().any(|&(a, b)| dist_to_segment(p, a, b) <= 2.0) {
        white = 1.0;
    }
    let thin: [(P, P); 2] = [((32.0, 31.0), (32.0, 53.0)), ((15.0, 42.0), (49.0, 42.0))];
    if thin.iter().any(|&(a, b)| dist_to_segment(p, a, b) <= 1.25) {
        white = white.max(0.9);
    }
    Some(white)
}

/// BGRA, premultiplied-free (straight alpha), `size`x`size`, background colour `bg` (r,g,b).
pub fn render_bgra(size: usize, bg: (u8, u8, u8)) -> Vec<u8> {
    const SS: usize = 4;
    let scale = 64.0 / size as f32;
    let mut out = vec![0u8; size * size * 4];
    for y in 0..size {
        for x in 0..size {
            let (mut a, mut r, mut g, mut b) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
            for sy in 0..SS {
                for sx in 0..SS {
                    let p = ((x as f32 + (sx as f32 + 0.5) / SS as f32) * scale, (y as f32 + (sy as f32 + 0.5) / SS as f32) * scale);
                    if let Some(w) = sample(p) {
                        a += 1.0;
                        r += bg.0 as f32 * (1.0 - w) + 255.0 * w;
                        g += bg.1 as f32 * (1.0 - w) + 255.0 * w;
                        b += bg.2 as f32 * (1.0 - w) + 255.0 * w;
                    }
                }
            }
            let n = (SS * SS) as f32;
            let i = (y * size + x) * 4;
            if a > 0.0 {
                out[i] = (b / a) as u8;
                out[i + 1] = (g / a) as u8;
                out[i + 2] = (r / a) as u8;
                out[i + 3] = (a / n * 255.0) as u8;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn px(v: &[u8], size: usize, x: usize, y: usize) -> [u8; 4] {
        let i = (y * size + x) * 4;
        [v[i], v[i + 1], v[i + 2], v[i + 3]]
    }

    #[test]
    fn corners_transparent_background_opaque_roof_white() {
        let v = render_bgra(32, (15, 118, 110));
        assert_eq!(px(&v, 32, 0, 0)[3], 0, "rounded corner is transparent");
        let bg = px(&v, 32, 16, 2); // inside the square, well above the roof apex
        assert_eq!(bg[3], 255);
        assert_eq!((bg[2], bg[1], bg[0]), (15, 118, 110));
        let roof = px(&v, 32, 16, 5); // roof apex stroke (32,10 in design coords)
        assert!(roof[0] > 200 && roof[1] > 200 && roof[2] > 200, "{roof:?}");
    }

    #[test]
    fn state_colour_changes_background_only() {
        let a = render_bgra(32, (15, 118, 110));
        let b = render_bgra(32, (200, 40, 40));
        assert_ne!(px(&a, 32, 3, 16), px(&b, 32, 3, 16));
        assert_eq!(px(&a, 32, 16, 5), px(&b, 32, 16, 5)); // white stroke unchanged
    }
}
