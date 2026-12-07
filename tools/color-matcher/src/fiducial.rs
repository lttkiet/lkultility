use image::{DynamicImage, GrayImage, Luma, RgbImage};
use imageproc::contours::{find_contours, BorderType};
use imageproc::geometric_transformations::Projection;
use imageproc::point::Point;
use std::collections::HashMap;

/// 16-bit codes (4x4 inner bits) using blocky patterns for reliable detection at a distance
/// and high Hamming distance across all 4 rotations.
const MONITOR_CODES: [u16; 8] = [
    0xCC00, // Monitor 0: top-left 2x2 block
    0xFF00, // Monitor 1: top 2x4 block
    0xCC33, // Monitor 2: diagonal 2x2 blocks
    0xF3C0, // Monitor 3: L-shape block
    0x963C, // Monitor 4
    0xF05A, // Monitor 5
    0x71E2, // Monitor 6
    0x1B8E, // Monitor 7
];

/// Generate a 6x6 binary grid (true = white, false = black) for `monitor_id`.
/// Outer 1-cell border is always black (false).
pub fn marker_grid(monitor_id: usize) -> [[bool; 6]; 6] {
    let code = MONITOR_CODES[monitor_id % MONITOR_CODES.len()];
    let mut grid = [[false; 6]; 6];
    for r in 0..4 {
        for c in 0..4 {
            let bit_idx = r * 4 + c;
            let is_white = ((code >> (15 - bit_idx)) & 1) == 1;
            grid[r + 1][c + 1] = is_white;
        }
    }
    grid
}

#[derive(Clone, Debug)]
pub struct DetectedMonitorSample {
    pub monitor_id: usize,
    pub sample_box_norm: (f32, f32, f32, f32),
    pub mean_rgb: [f32; 3],
}

#[derive(Clone, Debug)]
pub struct DetectedMarkerBox {
    pub monitor_id: usize,
    pub box_norm: (f32, f32, f32, f32),
}

#[derive(Clone, Debug, Default)]
pub struct DetectionOutput {
    pub monitors: Vec<DetectedMonitorSample>,
    pub markers: Vec<DetectedMarkerBox>,
}

#[derive(Clone, Debug)]
struct DetectedMarker {
    center: (f32, f32),
    bbox: (f32, f32, f32, f32),
}

/// Detect monitors in a camera frame and sample their central test patch RGB.
pub fn detect_and_sample(img: &DynamicImage) -> DetectionOutput {
    let rgb = img.to_rgb8();
    let (orig_w, orig_h) = rgb.dimensions();
    if orig_w < 64 || orig_h < 64 {
        return DetectionOutput::default();
    }

    // Downscale for fast contour detection
    let max_dim = 640u32;
    let scale = if orig_w > max_dim || orig_h > max_dim {
        (max_dim as f32) / (orig_w.max(orig_h) as f32)
    } else {
        1.0
    };
    let det_w = ((orig_w as f32) * scale).round().max(64.0) as u32;
    let det_h = ((orig_h as f32) * scale).round().max(64.0) as u32;

    let gray_small = if scale < 0.99 {
        image::imageops::resize(
            &img.to_luma8(),
            det_w,
            det_h,
            image::imageops::FilterType::Triangle,
        )
    } else {
        img.to_luma8()
    };

    // Local adaptive threshold handles bright & dim monitors in the same dark room
    let radius = ((det_w.max(det_h) / 28) as i32).clamp(11, 35);
    let bin = adaptive_threshold_dark(&gray_small, radius, 10);
    let contours = find_contours::<i32>(&bin);

    let min_area = (det_w * det_h) as f32 * 0.00015;
    let max_area = (det_w * det_h) as f32 * 0.15;

    let mut markers_by_mon: HashMap<usize, Vec<DetectedMarker>> = HashMap::new();
    let mut all_marker_boxes = Vec::new();

    for contour in &contours {
        if contour.border_type != BorderType::Outer || contour.points.len() < 4 {
            continue;
        }
        let area = polygon_area(&contour.points);
        if area < min_area || area > max_area {
            continue;
        }

        let peri = arc_length(&contour.points);
        let approx = approx_poly_dp_closed(&contour.points, peri * 0.045);
        let quad = match approx.len() {
            4 => [approx[0], approx[1], approx[2], approx[3]],
            5 => {
                // Drop the vertex closest to the line between its two neighbors
                let mut best_drop = 0;
                let mut min_err = f32::MAX;
                for i in 0..5 {
                    let prev = approx[(i + 4) % 5];
                    let curr = approx[i];
                    let next = approx[(i + 1) % 5];
                    let d = point_line_dist(curr, prev, next);
                    if d < min_err {
                        min_err = d;
                        best_drop = i;
                    }
                }
                let mut q = Vec::with_capacity(4);
                for (i, &p) in approx.iter().enumerate() {
                    if i != best_drop {
                        q.push(p);
                    }
                }
                [q[0], q[1], q[2], q[3]]
            }
            _ => continue,
        };

        let pts = order_quad(&quad);
        if let Some(mon_id) = decode_quad(&gray_small, &pts) {
            let cx = (pts[0].0 + pts[1].0 + pts[2].0 + pts[3].0) * 0.25 / scale;
            let cy = (pts[0].1 + pts[1].1 + pts[2].1 + pts[3].1) * 0.25 / scale;

            let min_x = pts.iter().map(|p| p.0).fold(f32::MAX, f32::min) / scale;
            let max_x = pts.iter().map(|p| p.0).fold(f32::MIN, f32::max) / scale;
            let min_y = pts.iter().map(|p| p.1).fold(f32::MAX, f32::min) / scale;
            let max_y = pts.iter().map(|p| p.1).fold(f32::MIN, f32::max) / scale;

            let list = markers_by_mon.entry(mon_id).or_default();
            let already = list.iter().any(|m| {
                let dx = m.center.0 - cx;
                let dy = m.center.1 - cy;
                (dx * dx + dy * dy) < (orig_w as f32 * 0.025).powi(2)
            });
            if !already {
                let bbox = (
                    (min_x / orig_w as f32).clamp(0.0, 1.0),
                    (min_y / orig_h as f32).clamp(0.0, 1.0),
                    (max_x / orig_w as f32).clamp(0.0, 1.0),
                    (max_y / orig_h as f32).clamp(0.0, 1.0),
                );
                list.push(DetectedMarker {
                    center: (cx, cy),
                    bbox,
                });
                all_marker_boxes.push(DetectedMarkerBox {
                    monitor_id: mon_id,
                    box_norm: bbox,
                });
            }
        }
    }

    let mut monitors = Vec::new();
    for (mon_id, markers) in markers_by_mon {
        if markers.len() < 2 {
            continue;
        }

        let mut min_x = f32::MAX;
        let mut max_x = f32::MIN;
        let mut min_y = f32::MAX;
        let mut max_y = f32::MIN;
        let mut sum_x = 0.0f32;
        let mut sum_y = 0.0f32;

        for m in &markers {
            min_x = min_x.min(m.center.0);
            max_x = max_x.max(m.center.0);
            min_y = min_y.min(m.center.1);
            max_y = max_y.max(m.center.1);
            sum_x += m.center.0;
            sum_y += m.center.1;
            let _ = m.bbox;
        }

        let cx = sum_x / markers.len() as f32;
        let cy = sum_y / markers.len() as f32;
        let span_w = (max_x - min_x).max(40.0);
        let span_h = (max_y - min_y).max(30.0);

        let half_sw = span_w * 0.18;
        let half_sh = span_h * 0.18;
        let sx0 = (cx - half_sw).clamp(0.0, (orig_w - 1) as f32) as u32;
        let sy0 = (cy - half_sh).clamp(0.0, (orig_h - 1) as f32) as u32;
        let sx1 = (cx + half_sw).clamp((sx0 + 1) as f32, orig_w as f32) as u32;
        let sy1 = (cy + half_sh).clamp((sy0 + 1) as f32, orig_h as f32) as u32;

        let mean_rgb = sample_mean_rgb(&rgb, sx0, sy0, sx1, sy1);

        monitors.push(DetectedMonitorSample {
            monitor_id: mon_id,
            sample_box_norm: (
                sx0 as f32 / orig_w as f32,
                sy0 as f32 / orig_h as f32,
                sx1 as f32 / orig_w as f32,
                sy1 as f32 / orig_h as f32,
            ),
            mean_rgb,
        });
    }

    monitors.sort_by_key(|s| s.monitor_id);
    DetectionOutput {
        monitors,
        markers: all_marker_boxes,
    }
}

/// Fast integral-image adaptive threshold: outputs 255 where pixel < local_mean - c.
fn adaptive_threshold_dark(gray: &GrayImage, radius: i32, c: i32) -> GrayImage {
    let (w, h) = gray.dimensions();
    let iw = (w + 1) as usize;
    let ih = (h + 1) as usize;
    let src = gray.as_raw();
    let mut integral = vec![0i64; iw * ih];

    for y in 0..h as usize {
        let mut row_sum = 0i64;
        let row_off = y * w as usize;
        let int_prev = y * iw;
        let int_curr = (y + 1) * iw;
        for x in 0..w as usize {
            row_sum += src[row_off + x] as i64;
            integral[int_curr + x + 1] = integral[int_prev + x + 1] + row_sum;
        }
    }

    let mut out = vec![0u8; (w * h) as usize];
    let wi = w as i32;
    let hi = h as i32;

    for y in 0..hi {
        let y0 = (y - radius).max(0) as usize;
        let y1 = (y + radius + 1).min(hi) as usize;
        let row_off = (y as usize) * (w as usize);
        let int_y0 = y0 * iw;
        let int_y1 = y1 * iw;
        for x in 0..wi {
            let x0 = (x - radius).max(0) as usize;
            let x1 = (x + radius + 1).min(wi) as usize;
            let area = ((x1 - x0) * (y1 - y0)) as i64;
            let sum = integral[int_y1 + x1]
                - integral[int_y0 + x1]
                - integral[int_y1 + x0]
                + integral[int_y0 + x0];
            let mean = (sum / area) as i32;
            let px = src[row_off + x as usize] as i32;
            out[row_off + x as usize] = if px < mean - c { 255 } else { 0 };
        }
    }
    GrayImage::from_raw(w, h, out).expect("valid buffer")
}

fn sample_mean_rgb(rgb: &RgbImage, x0: u32, y0: u32, x1: u32, y1: u32) -> [f32; 3] {
    let mut r_sum = 0.0f64;
    let mut g_sum = 0.0f64;
    let mut b_sum = 0.0f64;
    let mut count = 0u64;

    for y in y0..y1 {
        for x in x0..x1 {
            let p = rgb.get_pixel(x, y);
            r_sum += p[0] as f64;
            g_sum += p[1] as f64;
            b_sum += p[2] as f64;
            count += 1;
        }
    }

    if count == 0 {
        return [0.0, 0.0, 0.0];
    }
    [
        (r_sum / count as f64) as f32,
        (g_sum / count as f64) as f32,
        (b_sum / count as f64) as f32,
    ]
}

fn decode_quad(gray: &GrayImage, pts: &[(f32, f32); 4]) -> Option<usize> {
    let dst = [(0.0, 0.0), (24.0, 0.0), (24.0, 24.0), (0.0, 24.0)];
    let proj = Projection::from_control_points(*pts, dst)?;

    let mut patch = GrayImage::new(24, 24);
    warp_into_small(gray, &proj, &mut patch);

    let mut min_v = 255u8;
    let mut max_v = 0u8;
    for p in patch.pixels() {
        min_v = min_v.min(p[0]);
        max_v = max_v.max(p[0]);
    }
    if max_v.saturating_sub(min_v) < 35 {
        return None;
    }
    let mid = ((min_v as u16 + max_v as u16) / 2) as u8;

    let mut cells = [[false; 6]; 6];
    for r in 0..6 {
        for c in 0..6 {
            let mut sum = 0u32;
            for dy in 1..=2 {
                for dx in 1..=2 {
                    sum += patch.get_pixel((c * 4 + dx) as u32, (r * 4 + dy) as u32)[0] as u32;
                }
            }
            cells[r][c] = (sum / 4) as u8 > mid;
        }
    }

    let mut border_white = 0;
    for i in 0..6 {
        if cells[0][i] {
            border_white += 1;
        }
        if cells[5][i] {
            border_white += 1;
        }
        if i > 0 && i < 5 {
            if cells[i][0] {
                border_white += 1;
            }
            if cells[i][5] {
                border_white += 1;
            }
        }
    }
    if border_white > 2 {
        return None;
    }

    let mut bits = 0u16;
    for r in 0..4 {
        for c in 0..4 {
            if cells[r + 1][c + 1] {
                bits |= 1 << (15 - (r * 4 + c));
            }
        }
    }

    let mut best_id = None;
    let mut best_dist = 2u32;

    for (mon_id, &target) in MONITOR_CODES.iter().enumerate() {
        let mut rot = bits;
        for _ in 0..4 {
            let dist = (rot ^ target).count_ones();
            if dist < best_dist {
                best_dist = dist;
                best_id = Some(mon_id);
            }
            rot = rotate_4x4_cw(rot);
        }
    }

    best_id
}

fn warp_into_small(src: &GrayImage, proj: &Projection, dst: &mut GrayImage) {
    let inv = proj.invert();
    let (sw, sh) = src.dimensions();
    for y in 0..dst.height() {
        for x in 0..dst.width() {
            let p = inv * (x as f32 + 0.5, y as f32 + 0.5);
            let sx = p.0.round() as i32;
            let sy = p.1.round() as i32;
            if sx >= 0 && sy >= 0 && (sx as u32) < sw && (sy as u32) < sh {
                dst.put_pixel(x, y, *src.get_pixel(sx as u32, sy as u32));
            } else {
                dst.put_pixel(x, y, Luma([0]));
            }
        }
    }
}

/// Closed-contour Douglas-Peucker polygon approximation starting from a true extreme corner.
fn approx_poly_dp_closed(pts: &[Point<i32>], epsilon: f32) -> Vec<Point<i32>> {
    if pts.len() < 4 {
        return pts.to_vec();
    }

    // 1. Find point farthest from centroid (guaranteed to be a corner, not mid-edge)
    let (mut sx, mut sy) = (0.0f32, 0.0f32);
    for p in pts {
        sx += p.x as f32;
        sy += p.y as f32;
    }
    let cx = sx / pts.len() as f32;
    let cy = sy / pts.len() as f32;

    let start_idx = pts
        .iter()
        .enumerate()
        .max_by(|(_, a), (_, b)| {
            let da = (a.x as f32 - cx).powi(2) + (a.y as f32 - cy).powi(2);
            let db = (b.x as f32 - cx).powi(2) + (b.y as f32 - cy).powi(2);
            da.partial_cmp(&db).unwrap()
        })
        .map(|(i, _)| i)
        .unwrap_or(0);

    // Rotate slice so start_idx is at 0
    let mut rotated = Vec::with_capacity(pts.len());
    rotated.extend_from_slice(&pts[start_idx..]);
    rotated.extend_from_slice(&pts[..start_idx]);

    // 2. Find point farthest from rotated[0] (opposite corner)
    let p0 = rotated[0];
    let far_idx = rotated
        .iter()
        .enumerate()
        .max_by(|(_, a), (_, b)| {
            let da = ((a.x - p0.x) as f32).powi(2) + ((a.y - p0.y) as f32).powi(2);
            let db = ((b.x - p0.x) as f32).powi(2) + ((b.y - p0.y) as f32).powi(2);
            da.partial_cmp(&db).unwrap()
        })
        .map(|(i, _)| i)
        .unwrap_or(0);

    if far_idx == 0 {
        return vec![p0];
    }

    let mut half1 = rdp(&rotated[..=far_idx], epsilon);
    let mut closed_tail = rotated[far_idx..].to_vec();
    closed_tail.push(p0);
    let half2 = rdp(&closed_tail, epsilon);

    if half1.len() > 1 {
        half1.pop();
    }
    half1.extend_from_slice(&half2[..half2.len().saturating_sub(1)]);
    half1
}

fn rdp(pts: &[Point<i32>], epsilon: f32) -> Vec<Point<i32>> {
    if pts.len() <= 2 {
        return pts.to_vec();
    }
    let a = pts[0];
    let b = pts[pts.len() - 1];
    let mut max_dist = 0.0f32;
    let mut max_idx = 0;
    for (i, &p) in pts.iter().enumerate().skip(1).take(pts.len() - 2) {
        let d = point_line_dist(p, a, b);
        if d > max_dist {
            max_dist = d;
            max_idx = i;
        }
    }
    if max_dist > epsilon {
        let mut left = rdp(&pts[..=max_idx], epsilon);
        let right = rdp(&pts[max_idx..], epsilon);
        left.pop();
        left.extend(right);
        left
    } else {
        vec![a, b]
    }
}

fn point_line_dist(p: Point<i32>, a: Point<i32>, b: Point<i32>) -> f32 {
    let dx = (b.x - a.x) as f32;
    let dy = (b.y - a.y) as f32;
    let len2 = dx * dx + dy * dy;
    if len2 < 1e-6 {
        return (((p.x - a.x) as f32).powi(2) + ((p.y - a.y) as f32).powi(2)).sqrt();
    }
    let num = ((p.x - a.x) as f32 * dy - (p.y - a.y) as f32 * dx).abs();
    num / len2.sqrt()
}

fn rotate_4x4_cw(bits: u16) -> u16 {
    let mut out = 0u16;
    for r in 0..4 {
        for c in 0..4 {
            let src_bit = (bits >> (15 - (r * 4 + c))) & 1;
            let nr = c;
            let nc = 3 - r;
            out |= src_bit << (15 - (nr * 4 + nc));
        }
    }
    out
}

fn order_quad(pts: &[Point<i32>]) -> [(f32, f32); 4] {
    let mut fpts: Vec<(f32, f32)> = pts.iter().map(|p| (p.x as f32, p.y as f32)).collect();
    fpts.sort_by(|a, b| (a.0 + a.1).partial_cmp(&(b.0 + b.1)).unwrap());
    let tl = fpts[0];
    let br = fpts[3];
    let (tr, bl) = if (fpts[1].0 - fpts[1].1) > (fpts[2].0 - fpts[2].1) {
        (fpts[1], fpts[2])
    } else {
        (fpts[2], fpts[1])
    };
    [tl, tr, br, bl]
}

fn polygon_area(pts: &[Point<i32>]) -> f32 {
    let mut area = 0i64;
    let n = pts.len();
    for i in 0..n {
        let j = (i + 1) % n;
        area += (pts[i].x as i64) * (pts[j].y as i64) - (pts[j].x as i64) * (pts[i].y as i64);
    }
    (area.abs() as f32) * 0.5
}

fn arc_length(pts: &[Point<i32>]) -> f32 {
    let mut len = 0.0f32;
    let n = pts.len();
    for i in 0..n {
        let j = (i + 1) % n;
        let dx = (pts[j].x - pts[i].x) as f32;
        let dy = (pts[j].y - pts[i].y) as f32;
        len += (dx * dx + dy * dy).sqrt();
    }
    len
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;

    #[test]
    fn codes_have_good_separation() {
        for i in 0..MONITOR_CODES.len() {
            for j in (i + 1)..MONITOR_CODES.len() {
                let mut rot = MONITOR_CODES[j];
                for _ in 0..4 {
                    let dist = (MONITOR_CODES[i] ^ rot).count_ones();
                    assert!(dist >= 4, "Codes {} and {} too close: {}", i, j, dist);
                    rot = rotate_4x4_cw(rot);
                }
            }
        }
    }

    fn draw_test_monitor(
        img: &mut RgbImage,
        x0: u32,
        y0: u32,
        w: u32,
        h: u32,
        mon_id: usize,
        patch_rgb: [u8; 3],
    ) {
        for y in y0..(y0 + h) {
            for x in x0..(x0 + w) {
                img.put_pixel(x, y, Rgb(patch_rgb));
            }
        }
        let grid = marker_grid(mon_id);
        let m_size = 48u32;
        let pad = 10u32;
        let corners = [
            (x0 + pad, y0 + pad),
            (x0 + w - pad - m_size, y0 + pad),
            (x0 + w - pad - m_size, y0 + h - pad - m_size),
            (x0 + pad, y0 + h - pad - m_size),
        ];
        for (cx, cy) in corners {
            for y in (cy - 6)..(cy + m_size + 6) {
                for x in (cx - 6)..(cx + m_size + 6) {
                    img.put_pixel(x, y, Rgb([255, 255, 255]));
                }
            }
            let cell = m_size / 6;
            for r in 0..6u32 {
                for c in 0..6u32 {
                    let v = if grid[r as usize][c as usize] { 255 } else { 0 };
                    for dy in 0..cell {
                        for dx in 0..cell {
                            img.put_pixel(cx + c * cell + dx, cy + r * cell + dy, Rgb([v, v, v]));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn detects_two_simulated_monitors_with_different_brightnesses() {
        let mut img = RgbImage::from_pixel(900, 400, Rgb([18, 18, 18]));
        // Bright monitor vs dim monitor in a dark room
        draw_test_monitor(&mut img, 30, 40, 380, 300, 0, [250, 240, 230]);
        draw_test_monitor(&mut img, 480, 40, 380, 300, 1, [85, 95, 105]);

        let out = detect_and_sample(&DynamicImage::ImageRgb8(img));
        assert_eq!(out.monitors.len(), 2, "Expected 2 monitors, got {:?}", out);
        assert_eq!(out.markers.len(), 8, "Expected 8 markers, got {:?}", out.markers);

        assert_eq!(out.monitors[0].monitor_id, 0);
        assert!((out.monitors[0].mean_rgb[0] - 250.0).abs() < 2.0);

        assert_eq!(out.monitors[1].monitor_id, 1);
        assert!((out.monitors[1].mean_rgb[0] - 85.0).abs() < 2.0);
    }
}
