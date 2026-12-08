use std::f64::consts::PI;
use std::sync::OnceLock;

use eframe::egui::{self, Color32, Pos2, Rect, Stroke};
use oaio_core::{EqConfig, EqFilter};

const SAMPLE_RATE_HZ: f64 = 48_000.0;
const MIN_FREQ_HZ: f64 = 20.0;
const MAX_FREQ_HZ: f64 = 20_000.0;
const DB_RANGE: f64 = 18.0;
const CURVE_SAMPLES: usize = 180;

struct TrigPoint {
    freq_hz: f64,
    cos1: f64,
    sin1: f64,
    cos2: f64,
    sin2: f64,
}

static FREQ_GRID: OnceLock<Vec<TrigPoint>> = OnceLock::new();

fn freq_trig_grid() -> &'static [TrigPoint] {
    FREQ_GRID.get_or_init(|| {
        let log_min = MIN_FREQ_HZ.ln();
        let log_max = MAX_FREQ_HZ.ln();
        (0..=CURVE_SAMPLES)
            .map(|i| {
                let t = i as f64 / CURVE_SAMPLES as f64;
                let freq_hz = (log_min + t * (log_max - log_min)).exp();
                let w = 2.0 * PI * freq_hz / SAMPLE_RATE_HZ;
                let (sin1, cos1) = w.sin_cos();
                let (sin2, cos2) = (2.0 * w).sin_cos();
                TrigPoint {
                    freq_hz,
                    cos1,
                    sin1,
                    cos2,
                    sin2,
                }
            })
            .collect()
    })
}

struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
}

impl Biquad {
    fn from_filter(f: &EqFilter) -> Option<Self> {
        if !f.enabled {
            return None;
        }
        let freq = f.freq_hz.clamp(10.0, SAMPLE_RATE_HZ * 0.49);
        let q = f.q.clamp(0.05, 30.0);
        let a = 10.0_f64.powf(f.gain_db / 40.0);
        let w0 = 2.0 * PI * freq / SAMPLE_RATE_HZ;
        let (sin_w0, cos_w0) = w0.sin_cos();
        let alpha = sin_w0 / (2.0 * q);

        let (b0, b1, b2, a0, a1, a2) = match f.kind.as_str() {
            "LSC" => {
                let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;
                (
                    a * ((a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha),
                    2.0 * a * ((a - 1.0) - (a + 1.0) * cos_w0),
                    a * ((a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha),
                    (a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha,
                    -2.0 * ((a - 1.0) + (a + 1.0) * cos_w0),
                    (a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha,
                )
            }
            "HSC" => {
                let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;
                (
                    a * ((a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha),
                    -2.0 * a * ((a - 1.0) + (a + 1.0) * cos_w0),
                    a * ((a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha),
                    (a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha,
                    2.0 * ((a - 1.0) - (a + 1.0) * cos_w0),
                    (a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha,
                )
            }
            "HPQ" => (
                (1.0 + cos_w0) * 0.5,
                -(1.0 + cos_w0),
                (1.0 + cos_w0) * 0.5,
                1.0 + alpha,
                -2.0 * cos_w0,
                1.0 - alpha,
            ),
            "LPQ" => (
                (1.0 - cos_w0) * 0.5,
                1.0 - cos_w0,
                (1.0 - cos_w0) * 0.5,
                1.0 + alpha,
                -2.0 * cos_w0,
                1.0 - alpha,
            ),
            "NO" => (1.0, -2.0 * cos_w0, 1.0, 1.0 + alpha, -2.0 * cos_w0, 1.0 - alpha),
            _ => (
                1.0 + alpha * a,
                -2.0 * cos_w0,
                1.0 - alpha * a,
                1.0 + alpha / a,
                -2.0 * cos_w0,
                1.0 - alpha / a,
            ),
        };

        if a0.abs() < 1e-12 {
            return None;
        }
        Some(Self {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
        })
    }

    fn magnitude_db(&self, tp: &TrigPoint) -> f64 {
        let num_re = self.b0 + self.b1 * tp.cos1 + self.b2 * tp.cos2;
        let num_im = -self.b1 * tp.sin1 - self.b2 * tp.sin2;
        let den_re = 1.0 + self.a1 * tp.cos1 + self.a2 * tp.cos2;
        let den_im = -self.a1 * tp.sin1 - self.a2 * tp.sin2;

        let num_sq = num_re * num_re + num_im * num_im;
        let den_sq = (den_re * den_re + den_im * den_im).max(1e-20);
        10.0 * (num_sq / den_sq).max(1e-20).log10()
    }
}

pub fn draw_eq_response(ui: &mut egui::Ui, cfg: &EqConfig) {
    let desired_w = ui.available_width().max(260.0);
    let desired_h = 170.0;
    let (rect, _) = ui.allocate_exact_size(egui::vec2(desired_w, desired_h), egui::Sense::hover());
    let painter = ui.painter_at(rect);

    let v = ui.visuals();
    let is_light = !v.dark_mode;
    let bg_fill = v.extreme_bg_color;
    let border_col = v.widgets.noninteractive.bg_stroke.color;
    let grid_col = if is_light {
        Color32::from_rgb(205, 212, 224)
    } else {
        Color32::from_rgb(35, 40, 52)
    };
    let zero_col = if is_light {
        Color32::from_rgb(130, 142, 162)
    } else {
        Color32::from_rgb(75, 85, 105)
    };
    let label_col = v.weak_text_color();
    let curve_col = v.selection.stroke.color;

    painter.rect_filled(rect, 6.0, bg_fill);
    painter.rect_stroke(
        rect,
        6.0,
        Stroke::new(1.0, border_col),
        egui::StrokeKind::Inside,
    );

    let plot = Rect::from_min_max(
        Pos2::new(rect.left() + 36.0, rect.top() + 10.0),
        Pos2::new(rect.right() - 12.0, rect.bottom() - 20.0),
    );
    if plot.width() <= 10.0 || plot.height() <= 10.0 {
        return;
    }

    let log_min = MIN_FREQ_HZ.ln();
    let log_max = MAX_FREQ_HZ.ln();

    let freq_to_x = |f: f64| -> f32 {
        let t = ((f.ln() - log_min) / (log_max - log_min)).clamp(0.0, 1.0) as f32;
        plot.left() + t * plot.width()
    };
    let db_to_y = |db: f64| -> f32 {
        let t = ((DB_RANGE - db.clamp(-DB_RANGE, DB_RANGE)) / (2.0 * DB_RANGE)) as f32;
        plot.top() + t * plot.height()
    };

    for db in [-12.0, -6.0, 0.0, 6.0, 12.0] {
        let y = db_to_y(db);
        let stroke = if db == 0.0 {
            Stroke::new(1.0, zero_col)
        } else {
            Stroke::new(1.0, grid_col)
        };
        painter.line_segment([Pos2::new(plot.left(), y), Pos2::new(plot.right(), y)], stroke);
        painter.text(
            Pos2::new(plot.left() - 6.0, y),
            egui::Align2::RIGHT_CENTER,
            format!("{db:+.0}"),
            egui::FontId::proportional(10.5),
            label_col,
        );
    }

    for (freq, label) in [
        (20.0, "20"),
        (50.0, "50"),
        (100.0, "100"),
        (200.0, "200"),
        (500.0, "500"),
        (1000.0, "1k"),
        (2000.0, "2k"),
        (5000.0, "5k"),
        (10_000.0, "10k"),
        (20_000.0, "20k"),
    ] {
        let x = freq_to_x(freq);
        painter.line_segment(
            [Pos2::new(x, plot.top()), Pos2::new(x, plot.bottom())],
            Stroke::new(1.0, grid_col),
        );
        painter.text(
            Pos2::new(x, plot.bottom() + 4.0),
            egui::Align2::CENTER_TOP,
            label,
            egui::FontId::proportional(10.0),
            label_col,
        );
    }

    let biquads: Vec<Biquad> = cfg.filters.iter().filter_map(Biquad::from_filter).collect();
    let grid = freq_trig_grid();
    let mut points = Vec::with_capacity(grid.len());
    for tp in grid {
        let mut total_db = cfg.preamp_db;
        for bq in &biquads {
            total_db += bq.magnitude_db(tp);
        }
        points.push(Pos2::new(freq_to_x(tp.freq_hz), db_to_y(total_db)));
    }

    painter.add(egui::Shape::line(points, Stroke::new(2.0, curve_col)));
}
