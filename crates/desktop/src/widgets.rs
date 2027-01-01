use crate::theme::Palette;
use gpui::{canvas, div, point, px, Hsla, IntoElement, ParentElement, PathBuilder, Styled};
use std::collections::VecDeque;

/// GPU-accelerated live throughput sparkline drawn directly with `PathBuilder`.
pub fn sparkline(samples: &VecDeque<f32>, pal: Palette) -> impl IntoElement {
    let data: Vec<f32> = samples.iter().copied().collect();
    let line_color: Hsla = pal.spark_line;
    let fill_color: Hsla = pal.spark_fill;
    let grid_color: Hsla = pal.border_subtle.into();
    let bg = pal.bg_canvas;

    div()
        .w_full()
        .h(px(54.))
        .rounded_lg()
        .overflow_hidden()
        .bg(bg)
        .border_1()
        .border_color(pal.border_subtle)
        .child(
            canvas(
                move |_, _, _| {},
                move |bounds, _, window, _| {
                    let w = f32::from(bounds.size.width);
                    let h = f32::from(bounds.size.height);
                    if w <= 8.0 || h <= 8.0 {
                        return;
                    }
                    // Subtle mid hairline
                    let mut grid = PathBuilder::stroke(px(1.));
                    grid.move_to(point(bounds.left(), bounds.top() + px(h * 0.5)));
                    grid.line_to(point(bounds.right(), bounds.top() + px(h * 0.5)));
                    if let Ok(path) = grid.build() {
                        window.paint_path(path, grid_color);
                    }

                    if data.len() < 2 {
                        return;
                    }
                    let max_v = data
                        .iter()
                        .copied()
                        .fold(40.0f32, f32::max)
                        .max(1.0);
                    let pad_top = 7.0f32;
                    let pad_bot = 6.0f32;
                    let usable_h = (h - pad_top - pad_bot).max(4.0);
                    let step_x = w / (data.len() - 1) as f32;

                    let mut stroke = PathBuilder::stroke(px(2.));
                    let mut fill = PathBuilder::fill();
                    for (i, v) in data.iter().enumerate() {
                        let x = bounds.left() + px(i as f32 * step_x);
                        let frac = (*v / max_v).clamp(0.0, 1.0);
                        let y = bounds.top() + px(pad_top + (1.0 - frac) * usable_h);
                        if i == 0 {
                            stroke.move_to(point(x, y));
                            fill.move_to(point(x, bounds.bottom()));
                            fill.line_to(point(x, y));
                        } else {
                            stroke.line_to(point(x, y));
                            fill.line_to(point(x, y));
                        }
                    }
                    fill.line_to(point(bounds.right(), bounds.bottom()));
                    fill.close();

                    if let Ok(path) = fill.build() {
                        window.paint_path(path, fill_color);
                    }
                    if let Ok(path) = stroke.build() {
                        window.paint_path(path, line_color);
                    }
                },
            )
            .size_full(),
        )
}

/// Circular 60-second countdown ring for the incoming transfer offer modal.
pub fn countdown_ring(fraction: f32, ring_color: Hsla, track_color: Hsla) -> impl IntoElement {
    let frac = fraction.clamp(0.0, 1.0);
    canvas(
        move |_, _, _| {},
        move |bounds, _, window, _| {
            let cx = f32::from(bounds.left() + bounds.size.width * 0.5);
            let cy = f32::from(bounds.top() + bounds.size.height * 0.5);
            let r = (f32::from(bounds.size.width).min(f32::from(bounds.size.height)) * 0.5) - 3.0;
            if r <= 2.0 {
                return;
            }
            let segs = 48usize;
            let mut track = PathBuilder::stroke(px(3.5));
            for i in 0..=segs {
                let a = (i as f32 / segs as f32) * std::f32::consts::TAU;
                let p = point(px(cx + r * a.cos()), px(cy + r * a.sin()));
                if i == 0 {
                    track.move_to(p);
                } else {
                    track.line_to(p);
                }
            }
            if let Ok(path) = track.build() {
                window.paint_path(path, track_color);
            }

            if frac > 0.005 {
                let active_segs = ((segs as f32 * frac).ceil() as usize).max(2);
                let mut arc = PathBuilder::stroke(px(3.5));
                let start = -std::f32::consts::FRAC_PI_2;
                for i in 0..=active_segs {
                    let t = (i as f32 / active_segs as f32) * frac;
                    let a = start + t * std::f32::consts::TAU;
                    let p = point(px(cx + r * a.cos()), px(cy + r * a.sin()));
                    if i == 0 {
                        arc.move_to(p);
                    } else {
                        arc.line_to(p);
                    }
                }
                if let Ok(path) = arc.build() {
                    window.paint_path(path, ring_color);
                }
            }
        },
    )
    .size_full()
}
