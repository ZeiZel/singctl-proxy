//! Visual tokens from the GPUI interface specification (light and dark).

use gpui::{Hsla, Rgba, rgb};

use crate::prefs::{ThemePref, UiPrefs};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    pub dark: bool,
    pub canvas: u32,
    pub content: u32,
    pub chrome: u32,
    pub soft: u32,
    pub border: u32,
    pub text: u32,
    pub text_secondary: u32,
    pub accent: u32,
    pub active: u32,
    pub error: u32,
    pub warning: u32,
    pub hover: u32,
    pub selection: u32,
}

/// Exact palette values from the task table. Derived tones (soft surfaces,
/// hover, warning) are chosen to keep contrast and clear 1px geometry.
pub const LIGHT: Palette = Palette {
    dark: false,
    canvas: 0xF4F6FA,
    content: 0xFFFFFF,
    chrome: 0xFFFFFF,
    soft: 0xEEF2F8,
    border: 0xD4DAE3,
    text: 0x141B28,
    text_secondary: 0x505D71,
    accent: 0x2256C5,
    active: 0x087552,
    error: 0xAE293D,
    warning: 0x8A5200,
    hover: 0xE8EEF7,
    selection: 0xDCE7FB,
};

pub const DARK: Palette = Palette {
    dark: true,
    canvas: 0x101318,
    content: 0x181D24,
    chrome: 0x181D24,
    soft: 0x20262F,
    border: 0x333D4B,
    text: 0xEFF3FA,
    text_secondary: 0xA9B5C6,
    accent: 0x94B6FF,
    active: 0x61D5AC,
    error: 0xFF8E9B,
    warning: 0xE8B56A,
    hover: 0x252D38,
    selection: 0x24364F,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Theme {
    pub palette: Palette,
    pub solid: bool,
    pub chrome_opacity: f32,
}

pub fn resolve_theme(pref: ThemePref, system_dark: bool, solid: bool, prefs: &UiPrefs) -> Theme {
    let dark = match pref {
        ThemePref::System => system_dark,
        ThemePref::Light => false,
        ThemePref::Dark => true,
    };
    let opacity = (prefs.opacity.clamp(80, 100) as f32) / 100.0;
    Theme {
        palette: if dark { DARK } else { LIGHT },
        solid,
        chrome_opacity: if solid { 1.0 } else { opacity },
    }
}

impl Theme {
    pub fn color(hex: u32) -> Rgba {
        rgb(hex)
    }

    pub fn canvas(&self) -> Rgba {
        let alpha = if self.solid { 1.0 } else { 0.97 };
        rgb(self.palette.canvas).opacity(alpha)
    }

    pub fn content(&self) -> Rgba {
        rgb(self.palette.content)
    }

    pub fn chrome(&self) -> Rgba {
        rgb(self.palette.chrome).opacity(self.chrome_opacity)
    }

    pub fn soft(&self) -> Rgba {
        rgb(self.palette.soft)
    }

    pub fn border(&self) -> Rgba {
        rgb(self.palette.border)
    }

    pub fn text(&self) -> Rgba {
        rgb(self.palette.text)
    }

    pub fn text_secondary(&self) -> Rgba {
        rgb(self.palette.text_secondary)
    }

    pub fn accent(&self) -> Rgba {
        rgb(self.palette.accent)
    }

    pub fn accent_soft(&self) -> Rgba {
        rgb(self.palette.accent).opacity(0.14)
    }

    pub fn active(&self) -> Rgba {
        rgb(self.palette.active)
    }

    pub fn active_soft(&self) -> Rgba {
        rgb(self.palette.active).opacity(0.14)
    }

    pub fn error(&self) -> Rgba {
        rgb(self.palette.error)
    }

    pub fn error_soft(&self) -> Rgba {
        rgb(self.palette.error).opacity(0.12)
    }

    pub fn warning(&self) -> Rgba {
        rgb(self.palette.warning)
    }

    pub fn warning_soft(&self) -> Rgba {
        rgb(self.palette.warning).opacity(0.13)
    }

    pub fn hover(&self) -> Rgba {
        rgb(self.palette.hover)
    }

    pub fn selection(&self) -> Rgba {
        rgb(self.palette.selection)
    }

    pub fn on_accent(&self) -> Rgba {
        if self.palette.dark {
            rgb(0x101318)
        } else {
            rgb(0xFFFFFF)
        }
    }

    pub fn to_hsla(color: Rgba) -> Hsla {
        color.into()
    }
}

fn relative_luminance(hex: u32) -> f64 {
    fn channel(v: u32) -> f64 {
        let s = (v as f64) / 255.0;
        if s <= 0.03928 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    }
    let r = channel((hex >> 16) & 0xFF);
    let g = channel((hex >> 8) & 0xFF);
    let b = channel(hex & 0xFF);
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

pub fn contrast_ratio(a: u32, b: u32) -> f64 {
    let la = relative_luminance(a);
    let lb = relative_luminance(b);
    let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_spec_values_are_exact() {
        assert_eq!(LIGHT.canvas, 0xF4F6FA);
        assert_eq!(LIGHT.content, 0xFFFFFF);
        assert_eq!(LIGHT.text, 0x141B28);
        assert_eq!(LIGHT.text_secondary, 0x505D71);
        assert_eq!(LIGHT.border, 0xD4DAE3);
        assert_eq!(LIGHT.accent, 0x2256C5);
        assert_eq!(LIGHT.active, 0x087552);
        assert_eq!(LIGHT.error, 0xAE293D);
        assert_eq!(DARK.canvas, 0x101318);
        assert_eq!(DARK.content, 0x181D24);
        assert_eq!(DARK.text, 0xEFF3FA);
        assert_eq!(DARK.text_secondary, 0xA9B5C6);
        assert_eq!(DARK.border, 0x333D4B);
        assert_eq!(DARK.accent, 0x94B6FF);
        assert_eq!(DARK.active, 0x61D5AC);
        assert_eq!(DARK.error, 0xFF8E9B);
    }

    #[test]
    fn body_text_and_secondary_contrast_meet_wcag_aa() {
        for p in [LIGHT, DARK] {
            assert!(contrast_ratio(p.text, p.canvas) >= 4.5, "text on canvas");
            assert!(contrast_ratio(p.text, p.content) >= 4.5, "text on content");
            assert!(
                contrast_ratio(p.text_secondary, p.canvas) >= 4.5,
                "secondary on canvas"
            );
            assert!(
                contrast_ratio(p.text_secondary, p.content) >= 4.5,
                "secondary on content"
            );
            assert!(
                contrast_ratio(p.accent, p.content) >= 4.5,
                "accent on content"
            );
            assert!(
                contrast_ratio(p.accent, p.canvas) >= 4.5,
                "accent on canvas"
            );
            assert!(
                contrast_ratio(p.active, p.content) >= 4.5,
                "active on content"
            );
            assert!(
                contrast_ratio(p.error, p.content) >= 4.5,
                "error on content"
            );
            assert!(
                contrast_ratio(p.text, p.soft) >= 4.5,
                "text on soft surface"
            );
        }
    }

    #[test]
    fn theme_resolution_and_opacity_clamp() {
        let prefs = UiPrefs {
            opacity: 5,
            ..Default::default()
        };
        let t = resolve_theme(ThemePref::System, true, false, &prefs);
        assert!(t.palette.dark);
        assert_eq!(t.chrome_opacity, 0.8);
        let t = resolve_theme(ThemePref::Light, true, true, &prefs);
        assert!(!t.palette.dark);
        assert_eq!(t.chrome_opacity, 1.0);
        assert!(t.solid);
    }
}
