//! Process display is an immutable launch default. The worker can apply a
//! same-grid transient visual choice to its own live Terminal. Measured
//! changes to cell geometry require a separate worker resize transaction.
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

/// Exact finite logical-pixel cell advance and row pitch. Float bit storage
/// preserves Eq for immutable frames and avoids rounding the visual grid to
/// integer pixels. This is geometry only, not a claim of font identity:
/// the platform renderer must measure and validate its actual selected font.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CellGeometry {
    width_bits: u32,
    height_bits: u32,
}
impl CellGeometry {
    /// Conservative bounded physical layout; invalid, NaN, zero and
    /// pathological dimensions cannot be admitted by a GUI.
    pub fn new(width: f32, height: f32) -> Option<Self> {
        ((2.0..=64.0).contains(&width) && (2.0..=128.0).contains(&height)).then(|| Self {
            width_bits: width.to_bits(),
            height_bits: height.to_bits(),
        })
    }
    pub fn width(self) -> f32 {
        f32::from_bits(self.width_bits)
    }
    pub fn height(self) -> f32 {
        f32::from_bits(self.height_bits)
    }
    /// Integer cell dimensions required by terminal protocols. Rendering,
    /// hit testing and viewport computation must use the exact logical values.
    pub fn protocol_metrics(self) -> Metrics {
        Metrics {
            width: self.width().round() as u16,
            height: self.height().round() as u16,
        }
    }
    /// Actual grid content size only (not the outer window). Reject a
    /// nonfinite/undersized canvas, compute complete cells, then cap to the
    /// existing runtime viewport bounds.
    pub fn viewport_for(self, width: f32, height: f32) -> Option<crate::Viewport> {
        if !width.is_finite() || !height.is_finite() {
            return None;
        }
        let columns = width / self.width();
        let rows = height / self.height();
        if columns < 2.0 || rows < 2.0 {
            return None;
        }
        Some(crate::Viewport::new(
            columns.floor().min(300.0) as u16,
            rows.floor().min(150.0) as u16,
        ))
    }
}
/// Process-local immutable registry key. None denotes the startup-selected
/// face; this opaque value never serializes a name or claims measurement.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FontFamilyId(std::num::NonZeroU16);
impl FontFamilyId {
    pub fn new(index: u16) -> Option<Self> {
        std::num::NonZeroU16::new(index).map(Self)
    }
    pub fn index(self) -> u16 {
        self.0.get()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DisplayConfig {
    font_size: u8,
    font_family: Option<FontFamilyId>,
    measured_geometry: Option<CellGeometry>,
    pub cursor: CursorMode,
    pub cursor_blink: bool,
    pub scheme: Scheme,
}
impl Default for DisplayConfig {
    fn default() -> Self {
        Self {
            font_size: 16,
            font_family: None,
            measured_geometry: None,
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
            font_family: None,
            measured_geometry: None,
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
    pub fn font_family(self) -> Option<FontFamilyId> {
        self.font_family
    }
    /// Install a geometry measured by the platform text system for this
    /// exact font size. This pure value neither measures fonts nor admits a
    /// live resize. Persisted/shell-only settings remain the nominal default.
    pub fn with_measured_geometry(mut self, geometry: CellGeometry) -> Self {
        self.measured_geometry = Some(geometry);
        self
    }

    /// Preserve visual defaults while changing measured face/size. Only the
    /// live transaction uses this; the GUI must verify the installed face.
    pub(crate) fn with_live_font_geometry(
        self,
        font_size: u8,
        font_family: Option<FontFamilyId>,
        geometry: CellGeometry,
    ) -> Option<Self> {
        if !(12..=16).contains(&font_size) || self.measured_geometry.is_none() {
            return None;
        }
        Some(Self {
            font_size,
            font_family,
            measured_geometry: Some(geometry),
            ..self
        })
    }

    pub fn measured_geometry(self) -> Option<CellGeometry> {
        self.measured_geometry
    }

    /// Legacy nominal 16px grid was 9×24; preserve that deterministic
    /// fallback when platform measurement is unavailable (including tests/
    /// headless startup). It is not considered measured font geometry.
    pub fn nominal_metrics(self) -> Metrics {
        let size = u16::from(self.font_size);
        Metrics {
            width: (size * 9 + 8) / 16,
            height: (size * 24 + 8) / 16,
        }
    }
    pub fn geometry(self) -> CellGeometry {
        self.measured_geometry.unwrap_or_else(|| {
            let nominal = self.nominal_metrics();
            // Font size construction is bounded to 12..=16.
            CellGeometry {
                width_bits: f32::from(nominal.width).to_bits(),
                height_bits: f32::from(nominal.height).to_bits(),
            }
        })
    }
    /// Compatibility integer metrics for terminal protocol responses.
    /// Visual consumers should instead use geometry() exactly.
    pub fn metrics(self) -> Metrics {
        self.geometry().protocol_metrics()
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
    // A transient measured pane is not a persisted/launch setting.
    if !(12..=16).contains(&config.font_size()) || config.font_family().is_some() {
        return Err(config);
    }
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
    #[test]
    fn measured_fractional_geometry_is_exact_and_viewport_is_bounded() {
        for (width, height) in [
            (f32::NAN, 24.0),
            (9.0, f32::INFINITY),
            (0.0, 24.0),
            (-2.0, 24.0),
            (65.0, 24.0),
            (9.0, 129.0),
        ] {
            assert!(CellGeometry::new(width, height).is_none());
        }
        let geometry = CellGeometry::new(7.5, 18.25).unwrap();
        assert_eq!(geometry.width().to_bits(), 7.5f32.to_bits());
        assert_eq!(geometry.height().to_bits(), 18.25f32.to_bits());
        assert_eq!(
            geometry.viewport_for(15.0, 36.5),
            Some(crate::Viewport::new(2, 2))
        );
        assert_eq!(geometry.viewport_for(14.999, 36.5), None);
        assert_eq!(geometry.viewport_for(15.0, 36.499), None);
        assert_eq!(geometry.viewport_for(f32::NAN, 36.5), None);
        assert_eq!(geometry.viewport_for(15.0, f32::INFINITY), None);
        assert_eq!(
            geometry.viewport_for(f32::MAX, f32::MAX),
            Some(crate::Viewport::new(300, 150))
        );
        let initial = DisplayConfig::new(12, CursorMode::Block, Scheme::Native).unwrap();
        assert_eq!(initial.measured_geometry(), None);
        assert_eq!(initial.geometry(), CellGeometry::new(7.0, 18.0).unwrap());
        let measured = initial.with_measured_geometry(geometry);
        assert_eq!(measured.measured_geometry(), Some(geometry));
        assert_eq!(measured.geometry(), geometry);
        assert_eq!(
            measured.metrics(),
            Metrics {
                width: 8,
                height: 18
            }
        );
        assert_eq!(
            measured.nominal_metrics(),
            Metrics {
                width: 7,
                height: 18
            }
        );
        let visual = measured.with_visual(VisualSettings {
            cursor: CursorMode::Bar,
            cursor_blink: true,
            scheme: Scheme::NexaTerm,
        });
        assert_eq!(visual.geometry(), geometry);
        assert_eq!(visual.font_size(), 12);
        assert_eq!(visual.measured_geometry(), Some(geometry));
    }
}
