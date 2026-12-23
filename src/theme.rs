//! The notebook's appearance and shared colors.
use egui::{Color32, Context, Stroke, Visuals};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Theme {
    #[default]
    Dark,
    Light,
}

impl Theme {
    pub(crate) fn is_dark(self) -> bool {
        self == Self::Dark
    }
}

pub(crate) fn pick(dark: bool, dark_color: Color32, light_color: Color32) -> Color32 {
    if dark { dark_color } else { light_color }
}

pub(crate) fn apply(ctx: &Context, theme: Theme) {
    let dark = theme.is_dark();
    let mut visuals = if dark { Visuals::dark() } else { Visuals::light() };
    visuals.panel_fill = Color32::from_gray(if dark { 22 } else { 248 });
    visuals.window_fill = visuals.panel_fill;
    visuals.extreme_bg_color = Color32::from_gray(if dark { 22 } else { 255 });
    visuals.faint_bg_color = Color32::from_gray(if dark { 30 } else { 239 });
    visuals.override_text_color = Some(Color32::from_gray(if dark { 232 } else { 43 }));
    if !dark {
        visuals.selection.bg_fill = Color32::from_rgb(203, 224, 250);
        visuals.selection.stroke = Stroke::new(1.0, Color32::from_rgb(35, 69, 115));
        visuals.hyperlink_color = link(false);
    }
    ctx.set_visuals(visuals);
}

pub(crate) fn regular(dark: bool) -> Color32 {
    Color32::from_gray(if dark { 204 } else { 43 })
}

pub(crate) fn heading(dark: bool) -> Color32 {
    pick(dark, Color32::from_rgb(140, 180, 232), Color32::from_rgb(34, 78, 146))
}

pub(crate) fn link(dark: bool) -> Color32 {
    pick(dark, Color32::from_rgb(150, 166, 188), Color32::from_rgb(48, 86, 135))
}

pub(crate) fn muted(dark: bool) -> Color32 {
    pick(dark, Color32::from_rgb(164, 166, 174), Color32::from_rgb(85, 91, 101))
}

pub(crate) fn error(dark: bool) -> Color32 {
    pick(dark, Color32::from_rgb(236, 139, 132), Color32::from_rgb(157, 42, 37))
}

pub(crate) fn mcp_highlight(dark: bool, alpha: f64) -> Color32 {
    let (r, g, b) = if dark { (90, 160, 115) } else { (116, 185, 132) };
    Color32::from_rgba_unmultiplied(r, g, b, (alpha * 105.0) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn luminance(color: Color32) -> f64 {
        let linear = |v: u8| {
            let v = f64::from(v) / 255.0;
            if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
        };
        0.2126 * linear(color.r()) + 0.7152 * linear(color.g()) + 0.0722 * linear(color.b())
    }

    #[test]
    fn light_editor_colors_remain_readable_on_selection_and_mcp_highlight() {
        let ctx = Context::default();
        apply(&ctx, Theme::Light);
        let visuals = &ctx.style().visuals;
        for bg in [
            visuals.panel_fill,
            visuals.selection.bg_fill,
            // Effective green highlight over the notebook surface.
            Color32::from_rgb(194, 222, 200),
        ] {
            for fg in [regular(false), heading(false), link(false)] {
                let a = luminance(bg);
                let b = luminance(fg);
                assert!((a.max(b) + 0.05) / (a.min(b) + 0.05) >= 4.5);
            }
        }
        assert!(!visuals.dark_mode);
        apply(&ctx, Theme::Dark);
        assert!(ctx.style().visuals.dark_mode);
    }
}
