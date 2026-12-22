//! 首页和任务详情共用网速图。实测值负责定位，动画只过渡相邻采样之间的画面。
use super::{Row, State, tone};
use gpui_kit::*;

const DOT_RADIUS: f32 = 2.85;
const TRANSITION_SECONDS: f32 = 0.36;

fn needs_motion(samples: &[f32], height: f32) -> bool {
    let peak = samples.iter().copied().fold(0., f32::max);
    // 首段由左向右展开。稳定限速时若整条曲线的变化小于半个逻辑像素，直接画实测值。
    peak > 0.
        && (samples.len() == 2
            || samples
                .iter()
                .any(|&v| (peak - v) * (height - 8.) >= peak * 0.55))
}

// 横轴归一化为 0..1，纵轴以零速为基线。窗口满后让最老的点逐渐移出左边界。
fn frame(samples: &[f32], t: f32) -> Vec<(f32, f32)> {
    let last = samples.len() - 1;
    let scrolling = samples.len() > Row::VISIBLE_RATES;
    let shift = if scrolling { t } else { 0. };
    let extent = (last as f32 - 1. + t - shift).max(1.);
    let previous = samples[..last].iter().copied().fold(1., f32::max) * 1.1;
    let next = samples[usize::from(scrolling)..]
        .iter()
        .copied()
        .fold(1., f32::max)
        * 1.1;
    // 分别按前后两帧的峰值定位，再过渡高度。零速后突然提速时，端点不会瞬间冲顶。
    let mix = |a: f32, b: f32| a / previous * (1. - t) + b / next * t;
    if last == 1 {
        let y = (samples[0] * (1. - t) + samples[1] * t) / next;
        return vec![(0., samples[0] / next), (t, y)];
    }
    let mut positions = Vec::with_capacity(samples.len());
    let left = if scrolling {
        mix(samples[0], samples[1])
    } else {
        mix(samples[0], samples[0])
    };
    positions.push((0., left));
    for (i, &sample) in samples.iter().enumerate().take(last).skip(1) {
        let x = (i as f32 - shift) / extent;
        if x > 0. && x < 1. {
            positions.push((x, mix(sample, sample)));
        }
    }
    positions.push((1., mix(samples[last - 1], samples[last])));
    positions
}

// 升降同向时保留切线，峰谷处水平收束。两端的控制点都落在相邻样本之间。
fn tangent(pts: &[(f32, f32)], i: usize) -> f32 {
    if i == 0 || i + 1 == pts.len() {
        return 0.;
    }
    let (x, y) = pts[i];
    let (l, r) = (y - pts[i - 1].1, pts[i + 1].1 - y);
    if l * r <= 0. {
        return 0.;
    }
    l.signum() * l.abs().min(r.abs()) / (x - pts[i - 1].0).max(pts[i + 1].0 - x)
}

fn circle(window: &mut Window, center: Point<Pixels>, radius: f32, color: Rgba) {
    let r = px(radius);
    let rect = Bounds::new(center - point(r, r), size(r * 2., r * 2.));
    window.paint_quad(fill(rect, color).corner_radii(r));
}

pub(super) fn plot(row: &Row, height: f32, color: u32) -> impl IntoElement + use<> {
    let samples: Vec<_> = row.rates().iter().map(|&v| v as f32).collect();
    let moving = row.file.state == State::Running;
    let updated = row.last_sample_time();
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            if samples.len() < 2 {
                return;
            }
            let elapsed = updated.map(|at| at.elapsed().as_secs_f32()).unwrap_or(1.);
            let animate = moving && elapsed < TRANSITION_SECONDS && needs_motion(&samples, height);
            let t = if animate {
                window.request_animation_frame();
                let fraction = elapsed / TRANSITION_SECONDS;
                fraction * fraction * (3. - 2. * fraction)
            } else {
                1.
            };
            let ink = tone(color);
            let bottom = bounds.bottom() - px(4.);
            let width = bounds.size.width - px(8.);
            let amplitude = bounds.size.height - px(8.);
            let pts = frame(&samples, t);
            let xy = |(x, y): (f32, f32)| {
                point(bounds.left() + px(4.) + width * x, bottom - amplitude * y)
            };
            let first = xy(pts[0]);
            let mut cursor = first;
            let mut stroke = PathBuilder::stroke(px(1.55));
            let mut area = PathBuilder::fill();
            stroke.move_to(first);
            area.move_to(first);
            let mut slope = 0.;
            for i in 1..pts.len() {
                let (x0, y0) = pts[i - 1];
                let (x1, y1) = pts[i];
                let dx = (x1 - x0) / 3.;
                let to = xy(pts[i]);
                let a = xy((x0 + dx, y0 + slope * dx));
                slope = tangent(&pts, i);
                let b = xy((x1 - dx, y1 - slope * dx));
                stroke.cubic_bezier_to(to, a, b);
                area.cubic_bezier_to(to, a, b);
                cursor = to;
            }
            area.line_to(point(cursor.x, bottom));
            area.line_to(point(first.x, bottom));
            area.close();
            if let Ok(shape) = area.build() {
                window.paint_path(
                    shape,
                    linear_gradient(
                        180.,
                        linear_color_stop(ink.opacity(0.22), 0.),
                        linear_color_stop(ink.opacity(0.035), 1.),
                    ),
                );
            }
            if let Ok(line) = stroke.build() {
                window.paint_path(line, ink);
            }
            circle(window, cursor, DOT_RADIUS + 1., tone(0xffffff));
            circle(window, cursor, DOT_RADIUS, ink);
        },
    )
    .w_full()
    .h(px(height))
}
