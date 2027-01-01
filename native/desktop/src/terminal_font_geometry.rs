//! Effective process-selected terminal mono font and measured logical cells.
//! Live point-size changes reverify only the same startup-selected face.
//! No installation, download, family switching or persistence of live size.
use gpui_kit::*;
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, OnceLock},
};
use terminal_runtime::display::{CellGeometry, DisplayConfig};

static MEASURED_FAMILY: OnceLock<String> = OnceLock::new();
static FEATURES: OnceLock<FontFeatures> = OnceLock::new();

/// Measure/render the same feature-disabled normal-weight face. The pinned
/// disable_ligatures helper only disables calt; disable all relevant Latin
/// ligature/context/kerning features for terminal cells explicitly.
fn features() -> FontFeatures {
    FEATURES
        .get_or_init(|| {
            FontFeatures(Arc::new(
                ["calt", "liga", "clig", "dlig", "kern"]
                    .into_iter()
                    .map(|tag| (tag.to_owned(), 0))
                    .collect(),
            ))
        })
        .clone()
}
pub(crate) fn measured_family() -> Option<&'static str> {
    MEASURED_FAMILY.get().map(String::as_str)
}
fn configured_font(family: &str) -> Font {
    let mut selected = font(family);
    selected.features = features();
    selected
}
pub(crate) fn render_font() -> Option<Font> {
    measured_family().map(configured_font)
}

/// Remeasure the exact process-selected face at the requested size. Never
/// choose a different font or synthesize a nominal fallback for a live grid.
pub(crate) fn measure_live_size(cx: &App, font_size: u8) -> Option<CellGeometry> {
    if !(12..=16).contains(&font_size) {
        return None;
    }
    measure_face(cx.text_system(), measured_family()?, font_size)
}

fn candidates() -> &'static [&'static str] {
    #[cfg(windows)]
    {
        &[
            "Consolas",
            "Cascadia Mono",
            "Cascadia Code",
            "DejaVu Sans Mono",
        ]
    }
    #[cfg(target_os = "macos")]
    {
        &["Consolas", "Menlo", "Monaco", "SF Mono", "DejaVu Sans Mono"]
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        &[
            "Consolas",
            "DejaVu Sans Mono",
            "Liberation Mono",
            "Noto Sans Mono",
            "Ubuntu Mono",
        ]
    }
}
/// Validate all printable ASCII advances, plus actual shaped glyph probes.
/// Descent is signed by some pinned platform implementations, so use its
/// magnitude for the explicitly chosen line pitch (at least legacy 1.5 em).
fn verified_geometry(
    font_size: u8,
    advances: &[f32],
    shaped: &[f32],
    ascent: f32,
    descent: f32,
) -> Option<CellGeometry> {
    if advances.len() != 95
        || shaped.is_empty()
        || !ascent.is_finite()
        || !descent.is_finite()
        || ascent <= 0.0
    {
        return None;
    }
    let width = advances[usize::from(b'0' - b' ')];
    if !width.is_finite()
        || width <= 0.0
        || advances
            .iter()
            .any(|a| !a.is_finite() || (*a - width).abs() > 0.02)
        || shaped
            .iter()
            .any(|a| !a.is_finite() || (*a - width).abs() > 0.12)
    {
        return None;
    }
    let pitch = (ascent + descent.abs())
        .max(f32::from(font_size) * 1.5)
        .ceil();
    CellGeometry::new(width, pitch)
}
fn measure_face(text: &TextSystem, family: &str, font_size: u8) -> Option<CellGeometry> {
    // The pinned resolver uses an implicit fallback and may panic if no
    // platform fonts resolve. Call only for inventory-listed candidates and
    // contain any resolver/metric failure; never adopt an implicit fallback.
    catch_unwind(AssertUnwindSafe(|| {
        let selected = configured_font(family);
        let font_id = text.resolve_font(&selected);
        let direct = text.get_font_for_id(font_id)?;
        if direct != selected || text.units_per_em(font_id) == 0 {
            return None;
        }
        let size = px(f32::from(font_size));
        let advances: Vec<_> = (b' '..=b'~')
            .map(|byte| {
                text.advance(font_id, size, char::from(byte))
                    .ok()
                    .map(|a| f32::from(a.width))
            })
            .collect::<Option<Vec<_>>>()?;
        let shaped: Vec<_> = ['0', 'M', 'i', 'W']
            .into_iter()
            .map(|ch| f32::from(text.layout_width(font_id, size, ch)))
            .collect();
        verified_geometry(
            font_size,
            &advances,
            &shaped,
            f32::from(text.ascent(font_id, size)),
            f32::from(text.descent(font_id, size)),
        )
    }))
    .ok()
    .flatten()
}
fn measure(text: &TextSystem, font_size: u8) -> Option<(String, CellGeometry)> {
    let inventory = catch_unwind(AssertUnwindSafe(|| text.all_font_names())).ok()?;
    for candidate in candidates() {
        let Some(family) = inventory
            .iter()
            .find(|name| name.eq_ignore_ascii_case(candidate))
        else {
            continue;
        };
        if let Some(geometry) = measure_face(text, family, font_size) {
            return Some((family.clone(), geometry));
        }
    }
    None
}
/// Must run in the actual GPUI app before any terminal is created; on
/// failure preserve the existing Consolas/system fallback nominal config.
/// No config writes and no unrelated workspace startup mutation.
pub(crate) fn install_process_display(cx: &App, default: DisplayConfig) {
    let measured = measure(cx.text_system(), default.font_size());
    let config = measured.as_ref().map_or(default, |(_, geometry)| {
        default.with_measured_geometry(*geometry)
    });
    if terminal_runtime::display::install_process_display(config).is_ok()
        && let Some((family, _)) = measured
    {
        let _ = MEASURED_FAMILY.set(family);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[::core::prelude::v1::test]
    fn exact_verified_ascii_advance_and_signed_descent_no_fake_geometry() {
        let advances = vec![7.5; 95];
        let geometry = verified_geometry(12, &advances, &[7.5; 4], 11.0, -4.0).unwrap();
        assert_eq!(geometry.width(), 7.5);
        assert_eq!(geometry.height(), 18.0);
        assert_eq!(
            verified_geometry(12, &advances, &[7.5; 4], 17.0, -5.2)
                .unwrap()
                .height(),
            23.0
        );
        let mut proportional = advances.clone();
        proportional[10] = 8.0;
        assert!(verified_geometry(12, &proportional, &[7.5; 4], 11., -4.).is_none());
        assert!(verified_geometry(12, &advances, &[7.5, 8.0], 11., -4.).is_none());
        assert!(verified_geometry(12, &advances, &[7.5], f32::NAN, -4.).is_none());
        assert!(verified_geometry(12, &[], &[7.5], 11., -4.).is_none());
    }
}
