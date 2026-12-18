use egui::Color32;

use crate::model::Mark;

pub(crate) const CANVAS_BG: Color32 = Color32::from_rgb(16, 18, 22);
pub(crate) const BAR_BG: Color32 = Color32::from_rgb(20, 23, 29);
pub(crate) const BAR_BORDER: Color32 = Color32::from_rgb(38, 44, 54);
pub(crate) fn hud_bg() -> Color32 {
    Color32::from_rgba_unmultiplied(18, 22, 28, 236)
}
pub(crate) fn toast_bg() -> Color32 {
    Color32::from_rgba_unmultiplied(20, 24, 32, 240)
}
pub(crate) const HUD_BORDER: Color32 = Color32::from_rgb(56, 72, 96);

pub(crate) const SKY_ACCENT: Color32 = Color32::from_rgb(125, 211, 252);
pub(crate) const FOCUS_BLUE: Color32 = Color32::from_rgb(56, 189, 248);
pub(crate) const PILL_ACTIVE_BG: Color32 = Color32::from_rgb(30, 58, 95);
pub(crate) const MODE_NORMAL_BG: Color32 = Color32::from_rgb(37, 99, 235);
pub(crate) const FILTER_BADGE_FG: Color32 = Color32::from_rgb(186, 230, 253);

pub(crate) const AMBER_ACCENT: Color32 = Color32::from_rgb(251, 191, 36);
pub(crate) fn amber_muted() -> Color32 {
    Color32::from_rgba_unmultiplied(251, 191, 36, 110)
}
pub(crate) const AMBER_DEEP: Color32 = Color32::from_rgb(217, 119, 6);
pub(crate) fn edited_chip_bg() -> Color32 {
    Color32::from_rgba_unmultiplied(120, 53, 15, 190)
}
pub(crate) const EDITED_CHIP_FG: Color32 = Color32::from_rgb(253, 230, 138);
pub(crate) const BANNER_WARN_BG: Color32 = Color32::from_rgb(120, 53, 15);
pub(crate) const BANNER_WARN_TITLE: Color32 = Color32::from_rgb(254, 243, 199);
pub(crate) const BANNER_WARN_TEXT: Color32 = Color32::from_rgb(254, 249, 195);

pub(crate) const VIOLET_BADGE_BG: Color32 = Color32::from_rgb(109, 40, 217);
pub(crate) const ERROR_RED: Color32 = Color32::from_rgb(248, 113, 113);
pub(crate) const ERROR_SOFT: Color32 = Color32::from_rgb(254, 202, 202);
pub(crate) const EXECUTE_GREEN: Color32 = Color32::from_rgb(21, 128, 61);
pub(crate) const SUCCESS_GREEN: Color32 = Color32::from_rgb(74, 222, 128);
pub(crate) const COMMAND_GREEN: Color32 = Color32::from_rgb(134, 239, 172);

pub(crate) const SLATE_MUTED: Color32 = Color32::from_rgb(148, 163, 184);
pub(crate) const TITLE_SLATE: Color32 = Color32::from_rgb(226, 232, 240);
pub(crate) const TEXT_PLACEHOLDER: Color32 = Color32::from_gray(150);
pub(crate) const TEXT_MUTED_165: Color32 = Color32::from_gray(165);
pub(crate) const TEXT_MUTED_135: Color32 = Color32::from_gray(135);
pub(crate) const TEXT_MUTED_130: Color32 = Color32::from_gray(130);
pub(crate) const TEXT_MUTED_115: Color32 = Color32::from_gray(115);
pub(crate) const TEXT_LIGHT_210: Color32 = Color32::from_gray(210);
pub(crate) const TEXT_LIGHT_205: Color32 = Color32::from_gray(205);
pub(crate) const TEXT_LIGHT_200: Color32 = Color32::from_gray(200);

/// Returns the grid thumbnail corner-dot / border accent color for `mark` (preserving `CR-0002 ADR-0008`).
pub(crate) fn mark_dot_color(mark: Mark) -> Option<Color32> {
    match mark {
        Mark::Keep => Some(Color32::from_rgb(34, 197, 94)),
        Mark::Reject => Some(Color32::from_rgb(249, 115, 22)),
        Mark::Trash => Some(Color32::from_rgb(220, 38, 38)),
        Mark::Unmarked => None,
    }
}

/// Returns `(label, fill_color)` for the status-bar mark badge (preserving `CR-0002 ADR-0008`).
pub(crate) fn mark_badge_style(mark: Mark) -> (&'static str, Color32) {
    match mark {
        Mark::Keep => ("KEEP", Color32::from_rgb(22, 163, 74)),
        Mark::Reject => ("REJECT", Color32::from_rgb(234, 88, 12)),
        Mark::Trash => ("TRASH", Color32::from_rgb(185, 28, 28)),
        Mark::Unmarked => ("UNMARKED", Color32::from_rgb(55, 65, 81)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_preserves_exact_prior_palette_and_distinct_mark_shades() {
        // CR-0002 INV-7 / ADR-0008
        assert_eq!(CANVAS_BG, Color32::from_rgb(16, 18, 22));
        assert_eq!(SKY_ACCENT, Color32::from_rgb(125, 211, 252));
        assert_eq!(FOCUS_BLUE, Color32::from_rgb(56, 189, 248));
        assert_eq!(AMBER_ACCENT, Color32::from_rgb(251, 191, 36));
        assert_eq!(ERROR_RED, Color32::from_rgb(248, 113, 113));

        assert_eq!(
            mark_dot_color(Mark::Keep),
            Some(Color32::from_rgb(34, 197, 94))
        );
        assert_eq!(
            mark_dot_color(Mark::Reject),
            Some(Color32::from_rgb(249, 115, 22))
        );
        assert_eq!(
            mark_dot_color(Mark::Trash),
            Some(Color32::from_rgb(220, 38, 38))
        );
        assert_eq!(mark_dot_color(Mark::Unmarked), None);

        assert_eq!(
            mark_badge_style(Mark::Keep),
            ("KEEP", Color32::from_rgb(22, 163, 74))
        );
        assert_eq!(
            mark_badge_style(Mark::Reject),
            ("REJECT", Color32::from_rgb(234, 88, 12))
        );
        assert_eq!(
            mark_badge_style(Mark::Trash),
            ("TRASH", Color32::from_rgb(185, 28, 28))
        );
        assert_eq!(
            mark_badge_style(Mark::Unmarked),
            ("UNMARKED", Color32::from_rgb(55, 65, 81))
        );
    }
}
