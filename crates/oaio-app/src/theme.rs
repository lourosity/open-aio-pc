use eframe::egui::{self, Color32};

pub const THEME_PRESETS: [(&str, &str); 6] = [
    ("midnight_blue", "Midnight Blue (Default)"),
    ("obsidian_oled", "Obsidian OLED Dark"),
    ("nord_slate", "Nord Slate"),
    ("emerald_matrix", "Emerald Telemetry"),
    ("warm_amber", "Warm Amber Studio"),
    ("daylight_light", "Daylight Light"),
];

pub fn theme_label(code: &str) -> &'static str {
    THEME_PRESETS
        .iter()
        .find(|(c, _)| *c == code)
        .map(|(_, l)| *l)
        .unwrap_or("Midnight Blue (Default)")
}

struct Palette {
    dark_mode: bool,
    panel_fill: Color32,
    window_fill: Color32,
    extreme_bg: Color32,
    faint_bg: Color32,
    border: Color32,
    widget_idle: Color32,
    widget_idle_stroke: Color32,
    widget_hover: Color32,
    widget_open: Color32,
    accent: Color32,
    accent_stroke: Color32,
    text_primary: Color32,
    text_hover: Color32,
}

fn palette_for(preset: &str) -> Palette {
    match preset {
        "obsidian_oled" => Palette {
            dark_mode: true,
            panel_fill: Color32::from_rgb(8, 9, 12),
            window_fill: Color32::from_rgb(12, 13, 17),
            extreme_bg: Color32::from_rgb(4, 5, 7),
            faint_bg: Color32::from_rgb(16, 18, 24),
            border: Color32::from_rgb(36, 40, 50),
            widget_idle: Color32::from_rgb(20, 23, 30),
            widget_idle_stroke: Color32::from_rgb(44, 50, 64),
            widget_hover: Color32::from_rgb(32, 38, 50),
            widget_open: Color32::from_rgb(26, 30, 40),
            accent: Color32::from_rgb(36, 118, 210),
            accent_stroke: Color32::from_rgb(120, 200, 255),
            text_primary: Color32::from_rgb(225, 230, 240),
            text_hover: Color32::WHITE,
        },
        "nord_slate" => Palette {
            dark_mode: true,
            panel_fill: Color32::from_rgb(36, 42, 54),
            window_fill: Color32::from_rgb(42, 48, 62),
            extreme_bg: Color32::from_rgb(28, 33, 43),
            faint_bg: Color32::from_rgb(46, 54, 68),
            border: Color32::from_rgb(66, 76, 94),
            widget_idle: Color32::from_rgb(52, 60, 76),
            widget_idle_stroke: Color32::from_rgb(76, 88, 110),
            widget_hover: Color32::from_rgb(64, 76, 96),
            widget_open: Color32::from_rgb(58, 68, 86),
            accent: Color32::from_rgb(76, 134, 178),
            accent_stroke: Color32::from_rgb(136, 192, 208),
            text_primary: Color32::from_rgb(228, 234, 244),
            text_hover: Color32::WHITE,
        },
        "emerald_matrix" => Palette {
            dark_mode: true,
            panel_fill: Color32::from_rgb(12, 20, 17),
            window_fill: Color32::from_rgb(16, 25, 21),
            extreme_bg: Color32::from_rgb(8, 14, 11),
            faint_bg: Color32::from_rgb(20, 32, 27),
            border: Color32::from_rgb(36, 62, 50),
            widget_idle: Color32::from_rgb(25, 40, 33),
            widget_idle_stroke: Color32::from_rgb(44, 74, 58),
            widget_hover: Color32::from_rgb(34, 56, 46),
            widget_open: Color32::from_rgb(30, 48, 40),
            accent: Color32::from_rgb(38, 136, 92),
            accent_stroke: Color32::from_rgb(100, 232, 165),
            text_primary: Color32::from_rgb(218, 238, 226),
            text_hover: Color32::WHITE,
        },
        "warm_amber" => Palette {
            dark_mode: true,
            panel_fill: Color32::from_rgb(22, 18, 15),
            window_fill: Color32::from_rgb(27, 22, 18),
            extreme_bg: Color32::from_rgb(15, 12, 10),
            faint_bg: Color32::from_rgb(34, 28, 22),
            border: Color32::from_rgb(66, 54, 42),
            widget_idle: Color32::from_rgb(42, 34, 27),
            widget_idle_stroke: Color32::from_rgb(80, 65, 50),
            widget_hover: Color32::from_rgb(58, 46, 36),
            widget_open: Color32::from_rgb(48, 39, 31),
            accent: Color32::from_rgb(184, 112, 38),
            accent_stroke: Color32::from_rgb(245, 192, 95),
            text_primary: Color32::from_rgb(238, 226, 210),
            text_hover: Color32::WHITE,
        },
        "daylight_light" => Palette {
            dark_mode: false,
            panel_fill: Color32::from_rgb(240, 243, 248),
            window_fill: Color32::from_rgb(248, 250, 253),
            extreme_bg: Color32::from_rgb(228, 233, 242),
            faint_bg: Color32::from_rgb(233, 238, 246),
            border: Color32::from_rgb(192, 202, 218),
            widget_idle: Color32::from_rgb(225, 231, 240),
            widget_idle_stroke: Color32::from_rgb(176, 188, 206),
            widget_hover: Color32::from_rgb(208, 218, 234),
            widget_open: Color32::from_rgb(214, 222, 236),
            accent: Color32::from_rgb(44, 108, 202),
            accent_stroke: Color32::from_rgb(24, 82, 170),
            text_primary: Color32::from_rgb(26, 32, 44),
            text_hover: Color32::from_rgb(8, 12, 20),
        },
        _ => Palette {
            dark_mode: true,
            panel_fill: Color32::from_rgb(16, 19, 26),
            window_fill: Color32::from_rgb(19, 23, 31),
            extreme_bg: Color32::from_rgb(11, 13, 18),
            faint_bg: Color32::from_rgb(23, 28, 38),
            border: Color32::from_rgb(42, 50, 66),
            widget_idle: Color32::from_rgb(30, 36, 48),
            widget_idle_stroke: Color32::from_rgb(48, 58, 76),
            widget_hover: Color32::from_rgb(42, 52, 70),
            widget_open: Color32::from_rgb(36, 44, 58),
            accent: Color32::from_rgb(42, 108, 188),
            accent_stroke: Color32::from_rgb(130, 195, 255),
            text_primary: Color32::from_rgb(220, 228, 240),
            text_hover: Color32::WHITE,
        },
    }
}

pub fn apply_theme_and_scale(ctx: &egui::Context, preset: &str, compact: bool, scale_pct: u32) {
    let p = palette_for(preset);
    let visuals = if p.dark_mode {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    let mut style = egui::Style {
        visuals,
        ..Default::default()
    };

    if compact {
        style.spacing.item_spacing = egui::vec2(6.0, 4.0);
        style.spacing.button_padding = egui::vec2(7.0, 3.0);
        style.spacing.window_margin = egui::Margin::same(6);
    } else {
        style.spacing.item_spacing = egui::vec2(8.0, 7.0);
        style.spacing.button_padding = egui::vec2(10.0, 5.0);
    }

    let v = &mut style.visuals;
    v.panel_fill = p.panel_fill;
    v.window_fill = p.window_fill;
    v.extreme_bg_color = p.extreme_bg;
    v.faint_bg_color = p.faint_bg;
    v.window_stroke = egui::Stroke::new(1.0, p.border);
    v.selection.bg_fill = p.accent;
    v.selection.stroke = egui::Stroke::new(1.0, p.accent_stroke);

    v.widgets.noninteractive.bg_fill = p.window_fill;
    v.widgets.noninteractive.weak_bg_fill = p.window_fill;
    v.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0, p.border);
    v.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0, p.text_primary);
    v.widgets.noninteractive.corner_radius = egui::CornerRadius::same(6);

    v.widgets.inactive.bg_fill = p.widget_idle;
    v.widgets.inactive.weak_bg_fill = p.widget_idle;
    v.widgets.inactive.bg_stroke = egui::Stroke::new(1.0, p.widget_idle_stroke);
    v.widgets.inactive.fg_stroke = egui::Stroke::new(1.0, p.text_primary);
    v.widgets.inactive.corner_radius = egui::CornerRadius::same(6);

    v.widgets.hovered.bg_fill = p.widget_hover;
    v.widgets.hovered.weak_bg_fill = p.widget_hover;
    v.widgets.hovered.bg_stroke = egui::Stroke::new(1.0, p.accent_stroke);
    v.widgets.hovered.fg_stroke = egui::Stroke::new(1.5, p.text_hover);
    v.widgets.hovered.corner_radius = egui::CornerRadius::same(6);

    v.widgets.active.bg_fill = p.accent;
    v.widgets.active.weak_bg_fill = p.accent;
    v.widgets.active.bg_stroke = egui::Stroke::new(1.0, p.accent_stroke);
    v.widgets.active.fg_stroke = egui::Stroke::new(2.0, Color32::WHITE);
    v.widgets.active.corner_radius = egui::CornerRadius::same(6);

    v.widgets.open.bg_fill = p.widget_open;
    v.widgets.open.weak_bg_fill = p.widget_open;
    v.widgets.open.bg_stroke = egui::Stroke::new(1.0, p.accent_stroke);
    v.widgets.open.corner_radius = egui::CornerRadius::same(6);

    ctx.set_global_style(style);
    let zoom = (f32::from(scale_pct.clamp(85, 140) as u16)) / 100.0;
    ctx.set_zoom_factor(zoom);
}
