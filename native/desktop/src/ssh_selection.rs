use std::sync::Arc;

use gpui_kit::*;
use terminal_runtime::{CellPoint, Frame};

use crate::{cell_width, line_height};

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
        let first = self.anchor.row.min(self.head.row);
        let last = self.anchor.row.max(self.head.row);
        for row in first..=last {
            if let Some(columns) = self.frame.selection_columns(self.anchor, self.head, row) {
                let rect = Bounds {
                    origin: bounds.origin
                        + point(
                            px(columns.start as f32 * cell_width()),
                            px(row as f32 * line_height()),
                        ),
                    size: size(px(columns.len() as f32 * cell_width()), px(line_height())),
                };
                // 使用终端蓝色 ANSI 色阶，保留底层字形可读性。
                window.paint_quad(fill(
                    rect,
                    rgba(terminal_runtime::display::process_display().selection_overlay()),
                ));
            }
        }
    }
}

pub fn cell_at(
    frame: &Frame,
    bounds: Bounds<Pixels>,
    position: Point<Pixels>,
) -> Option<CellPoint> {
    cell_at_for(
        frame,
        bounds,
        position,
        terminal_runtime::display::process_display().metrics(),
    )
}
fn cell_at_for(
    frame: &Frame,
    bounds: Bounds<Pixels>,
    position: Point<Pixels>,
    metrics: terminal_runtime::display::Metrics,
) -> Option<CellPoint> {
    let (columns, rows) = frame.grid_dimensions();
    let width = f32::from(metrics.width);
    let height = f32::from(metrics.height);
    let columns = columns.min((f32::from(bounds.size.width) / width) as usize);
    let rows = rows.min((f32::from(bounds.size.height) / height) as usize);
    if columns == 0 || rows == 0 {
        return None;
    }
    let offset = position - bounds.origin;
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
            .metrics();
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
}
