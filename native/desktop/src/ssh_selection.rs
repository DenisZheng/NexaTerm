use std::sync::Arc;

use gpui_kit::*;
use terminal_runtime::{CellPoint, Frame};

use crate::{CELL_WIDTH, LINE_HEIGHT};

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
                            px(columns.start as f32 * CELL_WIDTH),
                            px(row as f32 * LINE_HEIGHT),
                        ),
                    size: size(px(columns.len() as f32 * CELL_WIDTH), px(LINE_HEIGHT)),
                };
                // 使用终端蓝色 ANSI 色阶，保留底层字形可读性。
                window.paint_quad(fill(rect, rgba(0x60a5fa55)));
            }
        }
    }
}

pub fn cell_at(
    frame: &Frame,
    bounds: Bounds<Pixels>,
    position: Point<Pixels>,
) -> Option<CellPoint> {
    let (columns, rows) = frame.grid_dimensions();
    let columns = columns.min((f32::from(bounds.size.width) / CELL_WIDTH) as usize);
    let rows = rows.min((f32::from(bounds.size.height) / LINE_HEIGHT) as usize);
    if columns == 0 || rows == 0 {
        return None;
    }
    let offset = position - bounds.origin;
    Some(CellPoint {
        row: ((f32::from(offset.y) / LINE_HEIGHT) as usize).min(rows - 1),
        col: ((f32::from(offset.x) / CELL_WIDTH) as usize).min(columns - 1),
    })
}
