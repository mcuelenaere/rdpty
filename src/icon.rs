//! Pure-Rust programmatic 32-bit BGRA tray icon renderer.
//!
//! Draws a crisp rounded terminal badge (`>_`) with a status indicator dot at
//! whatever DPI-scaled small icon size Windows requests (`SM_CXSMICON`),
//! avoiding external image crates or `.rc`/`windres` build dependencies.

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum IconBadge {
    Idle,
    Listening,
    Connected,
    Error,
}

impl IconBadge {
    /// Status dot RGBA color `(r, g, b)`.
    fn rgb(self) -> (u8, u8, u8) {
        match self {
            Self::Idle => (148, 163, 184),      // Slate gray
            Self::Listening => (56, 189, 248),  // Sky blue
            Self::Connected => (34, 197, 94),   // Emerald green
            Self::Error => (239, 68, 68),       // Red
        }
    }
}

/// Render a `size x size` top-down 32-bit BGRA bitmap for a Windows tray icon.
pub fn render_tray_icon_bgra(size: usize, badge: IconBadge) -> Vec<u8> {
    let size = size.clamp(16, 64);
    let mut pixels = vec![0u8; size * size * 4];
    let s = size as f32;

    // Rounded dark terminal background with subtle light-slate border (visible on
    // both light and dark Windows taskbars).
    let bg = (24u8, 30u8, 42u8, 255u8);
    let border = (100u8, 116u8, 139u8, 255u8);
    let prompt_fg = (241u8, 245u8, 249u8, 255u8);
    let (br, bg_c, bb) = badge.rgb();
    let badge_fg = (br, bg_c, bb, 255u8);
    let badge_ring = (15u8, 23u8, 42u8, 255u8);

    let pad = (s * 0.06).max(0.5);
    let radius = (s * 0.20).max(2.0);
    let border_w = (s * 0.08).max(1.0);

    // Status dot geometry (bottom-right corner).
    let dot_cx = s * 0.74;
    let dot_cy = s * 0.74;
    let dot_r = (s * 0.21).max(2.6);
    let ring_r = dot_r + (s * 0.07).max(1.0);

    for y in 0..size {
        for x in 0..size {
            let fx = x as f32 + 0.5;
            let fy = y as f32 + 0.5;

            let dist_rect = signed_dist_rounded_rect(
                fx - s * 0.5,
                fy - s * 0.5,
                s * 0.5 - pad,
                s * 0.5 - pad,
                radius,
            );

            let mut color = if dist_rect <= 0.0 {
                if dist_rect >= -border_w {
                    border
                } else {
                    bg
                }
            } else {
                (0, 0, 0, 0)
            };

            // Draw `>` chevron in upper-left quadrant and `_` cursor bar beside it.
            if dist_rect < -border_w && is_prompt_pixel(fx / s, fy / s) {
                color = prompt_fg;
            }

            // Draw status badge dot + thin dark separator ring in bottom-right.
            let dx = fx - dot_cx;
            let dy = fy - dot_cy;
            let dist_dot = (dx * dx + dy * dy).sqrt();
            if dist_dot <= dot_r {
                color = badge_fg;
            } else if dist_dot <= ring_r && color.3 > 0 {
                color = badge_ring;
            }

            let idx = (y * size + x) * 4;
            // Win32 32bpp DIB expects BGRA byte order.
            pixels[idx] = color.2;
            pixels[idx + 1] = color.1;
            pixels[idx + 2] = color.0;
            pixels[idx + 3] = color.3;
        }
    }

    pixels
}

fn signed_dist_rounded_rect(px: f32, py: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = px.abs() - (hx - r);
    let qy = py.abs() - (hy - r);
    let ox = qx.max(0.0);
    let oy = qy.max(0.0);
    (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - r
}

fn is_prompt_pixel(u: f32, v: f32) -> bool {
    // Stroke half-thickness in normalized [0, 1] icon coordinates.
    let half_w = 0.055;

    // Upper diagonal of `>`: (0.22, 0.26) -> (0.44, 0.44)
    let d1 = dist_to_segment(u, v, 0.22, 0.26, 0.44, 0.44);
    // Lower diagonal of `>`: (0.44, 0.44) -> (0.22, 0.62)
    let d2 = dist_to_segment(u, v, 0.44, 0.44, 0.22, 0.62);
    // Underscore `_`: (0.52, 0.56) -> (0.74, 0.56)
    let d3 = dist_to_segment(u, v, 0.52, 0.56, 0.74, 0.56);

    d1 <= half_w || d2 <= half_w || d3 <= half_w
}

fn dist_to_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let vx = bx - ax;
    let vy = by - ay;
    let wx = px - ax;
    let wy = py - ay;
    let len_sq = vx * vx + vy * vy;
    let t = if len_sq > 0.0 {
        ((wx * vx + wy * vy) / len_sq).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let cx = ax + t * vx;
    let cy = ay + t * vy;
    ((px - cx).powi(2) + (py - cy).powi(2)).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_expected_size_and_distinct_badges() {
        let idle = render_tray_icon_bgra(16, IconBadge::Idle);
        let connected = render_tray_icon_bgra(16, IconBadge::Connected);
        let listening = render_tray_icon_bgra(32, IconBadge::Listening);

        assert_eq!(idle.len(), 16 * 16 * 4);
        assert_eq!(listening.len(), 32 * 32 * 4);
        assert_ne!(idle, connected);

        // Top-left corner pixel (0, 0) should be transparent outside rounded corner.
        assert_eq!(idle[3], 0);
        // Center pixel should be opaque.
        let center = (8 * 16 + 8) * 4;
        assert_eq!(idle[center + 3], 255);
    }
}
