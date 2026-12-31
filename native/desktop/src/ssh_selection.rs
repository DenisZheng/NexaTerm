use std::sync::Arc;

use gpui_kit::*;
use terminal_runtime::{CellPoint, Frame, display::CellGeometry};

#[derive(Clone)]
pub struct Selection {
    pub frame: Arc<Frame>,
    pub anchor: CellPoint,
    pub head: CellPoint,
    pub dragging: bool,
}

impl Selection {
    pub fn new(frame: Arc<Frame>, at: CellPoint) -> Self {
        Self {
            frame,
            anchor: at,
            head: at,
            dragging: true,
        }
    }

    pub fn text(&self) -> Option<String> {
        self.frame.selected_text(self.anchor, self.head)
    }

    pub fn paint(&self, bounds: Bounds<Pixels>, window: &mut Window) {
        if self.anchor == self.head && self.dragging {
            return;
        }
        let geometry = self.frame.display.geometry();
        let Some(viewport) =
            geometry.viewport_for(f32::from(bounds.size.width), f32::from(bounds.size.height))
        else {
            return;
        };
        let first = self.anchor.row.min(self.head.row);
        let last = self
            .anchor
            .row
            .max(self.head.row)
            .min(usize::from(viewport.rows()) - 1);
        for row in first..=last {
            if let Some(mut columns) = self.frame.selection_columns(self.anchor, self.head, row) {
                columns.end = columns.end.min(usize::from(viewport.columns()));
                if columns.start >= columns.end {
                    continue;
                }
                let rect = Bounds {
                    origin: bounds.origin
                        + point(
                            px(columns.start as f32 * geometry.width()),
                            px(row as f32 * geometry.height()),
                        ),
                    size: size(
                        px(columns.len() as f32 * geometry.width()),
                        px(geometry.height()),
                    ),
                };
                // 使用终端蓝色 ANSI 色阶，保留底层字形可读性。
                window.paint_quad(fill(rect, rgba(self.frame.display.selection_overlay())));
            }
        }
    }
}

pub fn cell_at(
    frame: &Frame,
    bounds: Bounds<Pixels>,
    position: Point<Pixels>,
) -> Option<CellPoint> {
    cell_at_for(frame, bounds, position, frame.display.geometry())
}
fn cell_at_for(
    frame: &Frame,
    bounds: Bounds<Pixels>,
    position: Point<Pixels>,
    geometry: CellGeometry,
) -> Option<CellPoint> {
    let (columns, rows) = frame.grid_dimensions();
    let width = geometry.width();
    let height = geometry.height();
    let viewport =
        geometry.viewport_for(f32::from(bounds.size.width), f32::from(bounds.size.height))?;
    let columns = columns.min(usize::from(viewport.columns()));
    let rows = rows.min(usize::from(viewport.rows()));
    if columns == 0 || rows == 0 {
        return None;
    }
    let offset = position - bounds.origin;
    if !f32::from(offset.x).is_finite() || !f32::from(offset.y).is_finite() {
        return None;
    }
    Some(CellPoint {
        row: ((f32::from(offset.y) / height) as usize).min(rows - 1),
        col: ((f32::from(offset.x) / width) as usize).min(columns - 1),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use terminal_runtime::{
        Terminal, Viewport,
        display::{CursorMode, DisplayConfig, Scheme},
    };
    #[::core::prelude::v1::test]
    fn pointer_cell_mapping_follows_configured_grid_metrics() {
        let metrics = DisplayConfig::new(12, CursorMode::Block, Scheme::Native)
            .unwrap()
            .geometry();
        let frame = Terminal::new(Viewport::new(20, 4)).frame();
        let bounds = Bounds {
            origin: point(px(10.), px(20.)),
            size: size(px(140.), px(72.)),
        };
        assert_eq!(
            cell_at_for(&frame, bounds, point(px(80.), px(56.)), metrics),
            Some(CellPoint { row: 2, col: 10 })
        );
        assert_eq!(
            cell_at_for(&frame, bounds, point(px(79.9), px(55.9)), metrics),
            Some(CellPoint { row: 1, col: 9 })
        );
    }
    #[::core::prelude::v1::test]
    fn fractional_geometry_hit_test_respects_exact_cells_and_invalid_bounds() {
        let geometry = CellGeometry::new(7.5, 18.25).unwrap();
        let frame = Terminal::new(Viewport::new(20, 4)).frame();
        let bounds = Bounds {
            origin: point(px(10.), px(20.)),
            size: size(px(150.), px(73.)),
        };
        assert_eq!(
            cell_at_for(&frame, bounds, point(px(85.), px(56.5)), geometry),
            Some(CellPoint { row: 2, col: 10 })
        );
        assert_eq!(
            cell_at_for(&frame, bounds, point(px(84.999), px(56.499)), geometry),
            Some(CellPoint { row: 1, col: 9 })
        );
        assert!(cell_at_for(&frame, bounds, point(px(f32::NAN), px(20.)), geometry).is_none());
    }
}
