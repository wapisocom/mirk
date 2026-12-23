//! The Mirk mark drawn in code. It stands in when the icon inside the program cannot be read, so
//! the window and the tray never show a generic icon.

/// The mark of `apps/studio/public/assets/logo-mark.svg` (48x48 view box) as RGBA pixels.
pub fn mark_rgba(size: u32) -> Vec<u8> {
    const LEFT: &[(f32, f32)] = &[
        (10., 37.),
        (10., 12.),
        (24., 26.),
        (19., 31.),
        (15.5, 27.5),
        (15.5, 37.),
    ];
    const RIGHT: &[(f32, f32)] = &[
        (24., 26.),
        (38., 12.),
        (38., 37.),
        (32.5, 37.),
        (32.5, 25.),
        (24., 33.5),
    ];
    const GEM: &[(f32, f32)] = &[(24., 10.5), (28.2, 14.7), (24., 18.9), (19.8, 14.7)];
    // Samples per pixel in each direction, for smooth edges.
    const SUB: u32 = 4;
    fn inside(poly: &[(f32, f32)], x: f32, y: f32) -> bool {
        let mut hit = false;
        let mut j = poly.len() - 1;
        for i in 0..poly.len() {
            let ((xi, yi), (xj, yj)) = (poly[i], poly[j]);
            if (yi > y) != (yj > y) && x < (xj - xi) * (y - yi) / (yj - yi) + xi {
                hit = !hit;
            }
            j = i;
        }
        hit
    }
    fn in_tile(x: f32, y: f32) -> bool {
        // rounded square, radius 12
        let dx = (12.0 - x).max(x - 36.0).max(0.0);
        let dy = (12.0 - y).max(y - 36.0).max(0.0);
        dx * dx + dy * dy <= 144.0
    }
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    let step = 48.0 / (size * SUB) as f32;
    for py in 0..size {
        for px in 0..size {
            let (mut rgb, mut covered) = ([0u32; 3], 0u32);
            for sy in 0..SUB {
                for sx in 0..SUB {
                    let x = ((px * SUB + sx) as f32 + 0.5) * step;
                    let y = ((py * SUB + sy) as f32 + 0.5) * step;
                    let c: [u32; 3] = if inside(LEFT, x, y) || inside(GEM, x, y) {
                        [0xF5, 0xF5, 0xF7]
                    } else if inside(RIGHT, x, y) {
                        [0xA1, 0xA1, 0xAA]
                    } else if in_tile(x, y) {
                        [0x14, 0x14, 0x17]
                    } else {
                        continue;
                    };
                    covered += 1;
                    for k in 0..3 {
                        rgb[k] += c[k];
                    }
                }
            }
            for v in rgb {
                out.push(v.checked_div(covered).unwrap_or(0) as u8);
            }
            out.push((covered * 255 / (SUB * SUB)) as u8);
        }
    }
    out
}
