//! Process display is an immutable launch default. The worker can apply a
//! same-grid transient visual choice to its own live Terminal.
pub use alacritty_terminal::vte::ansi::CursorShape as RenderCursorShape;
use alacritty_terminal::vte::ansi::{CursorShape, CursorStyle, Rgb};
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CursorMode {
    Block,
    Bar,
    Underline,
}
impl CursorMode {
    pub(crate) fn default_style(self, blinking: bool) -> CursorStyle {
        CursorStyle {
            shape: match self {
                Self::Block => CursorShape::Block,
                Self::Bar => CursorShape::Beam,
                Self::Underline => CursorShape::Underline,
            },
            blinking,
        }
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Scheme {
    Native,
    NexaTerm,
}
/// Same-grid live settings only. Geometry and fonts require separate measured admission.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VisualSettings {
    pub cursor: CursorMode,
    pub cursor_blink: bool,
    pub scheme: Scheme,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Metrics {
    pub width: u16,
    pub height: u16,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DisplayConfig {
    font_size: u8,
    pub cursor: CursorMode,
    pub cursor_blink: bool,
    pub scheme: Scheme,
}
impl Default for DisplayConfig {
    fn default() -> Self {
        Self {
            font_size: 16,
            cursor: CursorMode::Block,
            cursor_blink: false,
            scheme: Scheme::Native,
        }
    }
}
impl DisplayConfig {
    pub fn new(font_size: u8, cursor: CursorMode, scheme: Scheme) -> Option<Self> {
        (12..=16).contains(&font_size).then_some(Self {
            font_size,
            cursor,
            cursor_blink: false,
            scheme,
        })
    }
    pub fn with_cursor_blink(mut self, enabled: bool) -> Self {
        self.cursor_blink = enabled;
        self
    }
    pub fn visual(self) -> VisualSettings {
        VisualSettings {
            cursor: self.cursor,
            cursor_blink: self.cursor_blink,
            scheme: self.scheme,
        }
    }
    pub(crate) fn with_visual(self, visual: VisualSettings) -> Self {
        Self {
            cursor: visual.cursor,
            cursor_blink: visual.cursor_blink,
            scheme: visual.scheme,
            ..self
        }
    }
    pub fn font_size(self) -> u8 {
        self.font_size
    }
    pub fn metrics(self) -> Metrics {
        // Existing 16px font uses 9×24px cells. Round both scaled dimensions
        // once to integral pixels for local rendering/selection/caret and
        // terminal protocol replies. This is fixed-grid scaling, not measured
        // font shaping, ligature support or a custom-font compatibility claim.
        let size = u16::from(self.font_size);
        Metrics {
            width: (size * 9 + 8) / 16,
            height: (size * 24 + 8) / 16,
        }
    }
    pub fn foreground(self) -> u32 {
        match self.scheme {
            Scheme::Native => 0xf8fafc,
            Scheme::NexaTerm => 0xd1d5db,
        }
    }
    pub fn background(self) -> u32 {
        0x111827
    }
    pub fn cursor_color(self) -> Option<u32> {
        match self.scheme {
            Scheme::Native => None,
            Scheme::NexaTerm => Some(0xf9fafb),
        }
    }
    pub fn selection_overlay(self) -> u32 {
        // GPUI paints this overlay after the text; preserve the existing
        // translucent alpha to avoid obscuring text with the theme color.
        match self.scheme {
            Scheme::Native => 0x60a5fa55,
            Scheme::NexaTerm => 0x37415155,
        }
    }
    pub(crate) fn palette(self, index: usize) -> Rgb {
        const NATIVE: [u32; 16] = [
            0x111827, 0xf87171, 0x57d8ae, 0xfacc15, 0x60a5fa, 0xc084fc, 0x22d3ee, 0xe5e7eb,
            0x6b7280, 0xfca5a5, 0x86efac, 0xfde68a, 0x93c5fd, 0xd8b4fe, 0x67e8f9, 0xf8fafc,
        ];
        // Tauri 98fb921 terminalColorSchemes.ts NexaTerm Default, 16 ANSI
        // entries; higher indexed xterm colors remain shared.
        const NEXATERM: [u32; 16] = [
            0x111827, 0xef4444, 0x22c55e, 0xeab308, 0x3b82f6, 0xa855f7, 0x06b6d4, 0xd1d5db,
            0x4b5563, 0xf87171, 0x4ade80, 0xfacc15, 0x60a5fa, 0xc084fc, 0x22d3ee, 0xf9fafb,
        ];
        let ansi = match self.scheme {
            Scheme::Native => NATIVE,
            Scheme::NexaTerm => NEXATERM,
        };
        let [_, r, g, b] = match index {
            0..=15 => ansi[index].to_be_bytes(),
            16..=231 => {
                let i = index - 16;
                let level = |n| if n == 0 { 0 } else { (55 + 40 * n) as u8 };
                [0, level(i / 36), level(i / 6 % 6), level(i % 6)]
            }
            232..=255 => {
                let level = (8 + (index - 232) * 10) as u8;
                [0, level, level, level]
            }
            257 => self.background().to_be_bytes(),
            258 => self
                .cursor_color()
                .unwrap_or(self.foreground())
                .to_be_bytes(),
            259..=266 => ansi[index - 259].to_be_bytes(),
            _ => self.foreground().to_be_bytes(),
        };
        Rgb { r, g, b }
    }
}
static PROCESS_DISPLAY: OnceLock<DisplayConfig> = OnceLock::new();
/// Call exactly once before opening GUI/terminal sessions. Once observed,
/// even the implicit default is frozen for the process lifetime.
pub fn install_process_display(config: DisplayConfig) -> Result<(), DisplayConfig> {
    PROCESS_DISPLAY.set(config)
}
pub fn process_display() -> DisplayConfig {
    *PROCESS_DISPLAY.get_or_init(DisplayConfig::default)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn default_metrics_and_palette_remain_exact() {
        let d = DisplayConfig::default();
        assert_eq!(d.font_size(), 16);
        assert_eq!(
            d.metrics(),
            Metrics {
                width: 9,
                height: 24
            }
        );
        assert_eq!(d.foreground(), 0xf8fafc);
        assert_eq!(d.background(), 0x111827);
        assert_eq!(d.cursor_color(), None);
        assert_eq!(d.selection_overlay(), 0x60a5fa55);
        assert_eq!(
            d.palette(2),
            Rgb {
                r: 0x57,
                g: 0xd8,
                b: 0xae
            }
        );
        assert_eq!(
            d.palette(256),
            Rgb {
                r: 0xf8,
                g: 0xfa,
                b: 0xfc
            }
        );
    }
    #[test]
    fn font_scale_is_deterministic_and_tauri_palette_uses_same_default_colors() {
        for (font, width, height) in [
            (12, 7, 18),
            (13, 7, 20),
            (14, 8, 21),
            (15, 8, 23),
            (16, 9, 24),
        ] {
            let d = DisplayConfig::new(font, CursorMode::Bar, Scheme::NexaTerm).unwrap();
            assert_eq!(d.metrics(), Metrics { width, height });
            assert_eq!(
                d.palette(2),
                Rgb {
                    r: 0x22,
                    g: 0xc5,
                    b: 0x5e
                }
            );
            assert_eq!(
                d.palette(256),
                Rgb {
                    r: 0xd1,
                    g: 0xd5,
                    b: 0xdb
                }
            );
            assert_eq!(
                d.palette(257),
                Rgb {
                    r: 0x11,
                    g: 0x18,
                    b: 0x27
                }
            );
            assert_eq!(
                d.palette(258),
                Rgb {
                    r: 0xf9,
                    g: 0xfa,
                    b: 0xfb
                }
            );
        }
        assert!(DisplayConfig::new(11, CursorMode::Bar, Scheme::Native).is_none());
        assert!(DisplayConfig::new(17, CursorMode::Block, Scheme::Native).is_none());
    }
}
