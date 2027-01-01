//! Local measured geometry transaction. No font discovery, wire I/O or remote
//! resize acknowledgement exists in this crate. The worker must admit the
//! exact owner/generation, verify the GUI's latest canvas measurement and
//! exact installed font family, and complete its real resize operation
//! before publishing a changed frame. A dropped preparation changes nothing.

use crate::{
    Frame, Terminal, Viewport,
    display::{CellGeometry, DisplayConfig, FontFamilyId, Metrics},
    search::GridStamp,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GeometryError {
    InvalidFontSize,
    InvalidCanvas,
    StaleDisplayRevision,
    StaleViewport,
    Synchronizing,
    MousePressed,
    UnmeasuredDisplay,
    UnchangedFontSize,
    RevisionExhausted,
}

/// A checked target geometry measured for a different family or size.
/// Compute the target viewport from the actual grid
/// canvas rather than accepting guessed rows/columns from a second source.
/// The request is data, not an admission or acknowledgement of a resize.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GeometryRequest {
    expected_revision: u64,
    expected_viewport: Viewport,
    expected_family: Option<FontFamilyId>,
    font_family: Option<FontFamilyId>,
    font_size: u8,
    geometry: CellGeometry,
    viewport: Viewport,
}

impl GeometryRequest {
    pub fn new(
        expected_revision: u64,
        expected_viewport: Viewport,
        font_size: u8,
        geometry: CellGeometry,
        canvas_width: f32,
        canvas_height: f32,
    ) -> Result<Self, GeometryError> {
        if !(12..=16).contains(&font_size) {
            return Err(GeometryError::InvalidFontSize);
        }
        let viewport = geometry
            .viewport_for(canvas_width, canvas_height)
            .ok_or(GeometryError::InvalidCanvas)?;
        Ok(Self {
            expected_revision,
            expected_viewport,
            expected_family: None,
            font_family: None,
            font_size,
            geometry,
            viewport,
        })
    }
    /// Bind the old and target process-local identities to the already
    /// validated geometry. This is still data only, not font discovery.
    pub fn with_family(
        mut self,
        expected: Option<FontFamilyId>,
        target: Option<FontFamilyId>,
    ) -> Self {
        self.expected_family = expected;
        self.font_family = target;
        self
    }
    pub fn font_family(self) -> Option<FontFamilyId> {
        self.font_family
    }
    pub fn expected_revision(self) -> u64 {
        self.expected_revision
    }

    pub fn expected_viewport(self) -> Viewport {
        self.expected_viewport
    }

    pub fn viewport(self) -> Viewport {
        self.viewport
    }

    pub fn font_size(self) -> u8 {
        self.font_size
    }

    pub fn geometry(self) -> CellGeometry {
        self.geometry
    }
}

/// Exclusive move-only local resize preparation. Holding this borrow across
/// the worker's actual resize call prevents intervening parser/grid, visual,
/// mouse, or viewport mutation. Dropping it on refusal/error/cancellation
/// leaves the terminal unchanged. It cannot prove transport success itself.
#[must_use = "complete only after the worker admits the actual resize, or drop without mutation"]
pub struct PreparedGeometry<'a> {
    terminal: &'a mut Terminal,
    next_display: DisplayConfig,
    next_viewport: Viewport,
    next_revision: u64,
    next_stamp: GridStamp,
}

impl Terminal {
    /// Prepare without changing local state. The worker must additionally
    /// gate pane ownership, connection generation, and the latest verified
    /// platform measurement before entering this exclusive transaction.
    pub fn prepare_geometry(
        &mut self,
        request: GeometryRequest,
    ) -> Result<PreparedGeometry<'_>, GeometryError> {
        if self.display_revision != request.expected_revision
            || self.display.font_family() != request.expected_family
        {
            return Err(GeometryError::StaleDisplayRevision);
        }
        if self.viewport != request.expected_viewport {
            return Err(GeometryError::StaleViewport);
        }
        if self.synchronizing() {
            return Err(GeometryError::Synchronizing);
        }
        // Do not silently terminate a remote drag or move its coordinates.
        // The worker must release it with the old geometry before retrying.
        if self.mouse_pressed.is_some() {
            return Err(GeometryError::MousePressed);
        }
        if self.display.measured_geometry().is_none() {
            return Err(GeometryError::UnmeasuredDisplay);
        }
        if self.display.font_size() == request.font_size
            && self.display.font_family() == request.font_family
        {
            return Err(GeometryError::UnchangedFontSize);
        }
        let next_display = self
            .display
            .with_live_font_geometry(request.font_size, request.font_family, request.geometry)
            .ok_or(GeometryError::InvalidFontSize)?;
        let next_revision = self
            .display_revision
            .checked_add(1)
            .ok_or(GeometryError::RevisionExhausted)?;
        let next_stamp = self
            .grid_stamp
            .and_then(GridStamp::next)
            .ok_or(GeometryError::RevisionExhausted)?;
        Ok(PreparedGeometry {
            terminal: self,
            next_display,
            next_viewport: request.viewport,
            next_revision,
            next_stamp,
        })
    }
}

impl PreparedGeometry<'_> {
    /// Target logical cell geometry and complete-cell viewport for the real
    /// worker resize; if the protocol supports pixels, use its own existing
    /// pixel policy with these integer cell metrics.
    pub fn viewport(&self) -> Viewport {
        self.next_viewport
    }

    pub fn geometry(&self) -> CellGeometry {
        self.next_display.geometry()
    }

    pub fn protocol_metrics(&self) -> Metrics {
        self.next_display.metrics()
    }

    /// Finish the local transaction only after the owning worker completes
    /// its actual transport/PTY size operation (or verifies that protocol
    /// dimensions are unchanged and no resize is necessary).
    ///
    /// This returns the committed *local* frame, not a wire acknowledgement.
    /// No new terminal is constructed, no input bytes are produced, and no
    /// visual options are reset. Even when rows/columns remain identical,
    /// measured cell positions change, so stale selection/search/hit geometry
    /// must see a new grid stamp together with the new display revision.
    pub fn apply_after_worker_resize(self) -> Frame {
        let terminal = self.terminal;
        if terminal.viewport != self.next_viewport {
            terminal.term.resize(self.next_viewport);
            terminal.viewport = self.next_viewport;
        }
        terminal.display = self.next_display;
        terminal.display_revision = self.next_revision;
        terminal.grid_stamp = Some(self.next_stamp);
        terminal.frame()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        CellPoint, MouseInput, MouseKind,
        display::{CursorMode, Scheme, VisualSettings},
        history::SelectAllError,
        search::{SearchError, SearchQuery},
    };

    fn measured_terminal() -> Terminal {
        Terminal::with_display(
            Viewport::new(12, 4),
            DisplayConfig::new(12, CursorMode::Block, Scheme::Native)
                .unwrap()
                .with_measured_geometry(CellGeometry::new(7.5, 18.25).unwrap()),
        )
    }

    fn request(
        expected_revision: u64,
        expected_viewport: Viewport,
        font: u8,
        geometry: CellGeometry,
        canvas: (f32, f32),
    ) -> GeometryRequest {
        GeometryRequest::new(
            expected_revision,
            expected_viewport,
            font,
            geometry,
            canvas.0,
            canvas.1,
        )
        .unwrap()
    }

    fn candidate() -> GeometryRequest {
        request(
            0,
            Viewport::new(12, 4),
            16,
            CellGeometry::new(9.5, 24.25).unwrap(),
            (91.0, 76.0),
        )
    }

    #[test]
    fn constructor_checks_bounds_and_derives_fractional_target_viewport() {
        let view = Viewport::new(12, 4);
        let geometry = CellGeometry::new(9.5, 24.25).unwrap();
        for size in [0, 11, 17, 255] {
            assert_eq!(
                GeometryRequest::new(0, view, size, geometry, 91.0, 76.0),
                Err(GeometryError::InvalidFontSize)
            );
        }
        for canvas in [
            (f32::NAN, 76.0),
            (91.0, f32::INFINITY),
            (18.999, 48.5),
            (19.0, 48.499),
            (-91.0, 76.0),
        ] {
            assert_eq!(
                GeometryRequest::new(0, view, 16, geometry, canvas.0, canvas.1),
                Err(GeometryError::InvalidCanvas)
            );
        }
        assert_eq!(
            request(0, view, 16, geometry, (19.0, 48.5)).viewport,
            Viewport::new(2, 2)
        );
        assert_eq!(
            request(0, view, 16, geometry, (f32::MAX, f32::MAX)).viewport,
            Viewport::new(300, 150)
        );
        assert_eq!(candidate().viewport, Viewport::new(9, 3));
    }

    #[test]
    fn preflight_rejects_without_mutation_and_drop_then_success_is_exact() {
        let mut terminal = measured_terminal();
        terminal.feed(b"test");
        let before = terminal.frame();
        let old_history = terminal.history_text().unwrap();
        let mut stale = candidate();
        stale.expected_revision = 1;
        assert_eq!(
            terminal.prepare_geometry(stale).err(),
            Some(GeometryError::StaleDisplayRevision)
        );
        stale = candidate();
        stale.expected_viewport = Viewport::new(10, 4);
        assert_eq!(
            terminal.prepare_geometry(stale).err(),
            Some(GeometryError::StaleViewport)
        );
        let mut same_size = candidate();
        same_size.font_size = 12;
        assert_eq!(
            terminal.prepare_geometry(same_size).err(),
            Some(GeometryError::UnchangedFontSize)
        );
        {
            let prepared = terminal.prepare_geometry(candidate()).unwrap();
            assert_eq!(prepared.viewport(), Viewport::new(9, 3));
            assert_eq!(prepared.geometry(), CellGeometry::new(9.5, 24.25).unwrap());
            assert_eq!(
                prepared.protocol_metrics(),
                Metrics {
                    width: 10,
                    height: 24
                }
            );
            // Worker failure/cancellation: no local mutation upon drop.
        }
        assert_eq!(terminal.frame(), before);
        assert_eq!(terminal.history_text().unwrap(), old_history);
        assert!(terminal.feed(&[]).is_empty());
        let frame = terminal
            .prepare_geometry(candidate())
            .unwrap()
            .apply_after_worker_resize();
        assert_eq!(frame, terminal.frame());
        assert_eq!(frame.grid_dimensions(), (9, 3));
        assert_eq!(frame.display.font_size(), 16);
        assert_eq!(
            frame.display.geometry(),
            CellGeometry::new(9.5, 24.25).unwrap()
        );
        assert_eq!(frame.display_revision, 1);
        assert_eq!(
            frame.grid_stamp().unwrap().revision(),
            before.grid_stamp().unwrap().revision() + 1
        );
        // Shortening the viewport may remove a trailing blank screen row,
        // but must not change the retained text.
        assert_eq!(terminal.history_text().unwrap().as_str(), "test\n\n");
        assert_eq!(old_history.as_str(), "test\n\n\n");
        assert_eq!(
            terminal.prepare_geometry(candidate()).err(),
            Some(GeometryError::StaleDisplayRevision)
        );
        assert_eq!(terminal.frame(), frame);
        assert!(terminal.feed(&[]).is_empty());
        assert_eq!(terminal.feed(b"\x1b[14t"), vec!["\x1b[4;72;90t"]);
    }

    #[test]
    fn preflight_follows_actual_current_viewport_and_visual_revision_not_output_revision() {
        let mut terminal = measured_terminal();
        let pending = candidate();
        terminal.feed(b"output-after-request");
        // Output revisions change, not the geometry or display revision.
        // The exclusive preparation uses the live grid and still admits.
        {
            let prepared = terminal.prepare_geometry(pending).unwrap();
            assert_eq!(prepared.viewport(), Viewport::new(9, 3));
        }
        terminal.resize(Viewport::new(20, 5));
        let actual = terminal.frame();
        assert_eq!(
            terminal.prepare_geometry(pending).err(),
            Some(GeometryError::StaleViewport)
        );
        assert_eq!(terminal.frame(), actual);
        let pending = request(
            0,
            Viewport::new(20, 5),
            16,
            CellGeometry::new(9.5, 24.25).unwrap(),
            (91.0, 76.0),
        );
        let visual = VisualSettings {
            cursor: CursorMode::Bar,
            cursor_blink: true,
            scheme: Scheme::NexaTerm,
        };
        assert_eq!(terminal.set_visual(0, visual), Some(1));
        let actual = terminal.frame();
        assert_eq!(
            terminal.prepare_geometry(pending).err(),
            Some(GeometryError::StaleDisplayRevision)
        );
        assert_eq!(terminal.frame(), actual);
    }

    #[test]
    fn same_viewport_geometry_change_invalidates_old_copy_and_search_without_reflow() {
        let mut terminal = measured_terminal();
        terminal.feed("A甲e\u{301}Z".as_bytes());
        let before = terminal.frame();
        let old_stamp = before.grid_stamp().unwrap();
        let old_history = terminal.history_text().unwrap();
        let query = SearchQuery::new("甲", true).unwrap();
        assert_eq!(terminal.search_view(old_stamp, &query).unwrap().count(), 1);
        let next = request(
            0,
            Viewport::new(12, 4),
            15,
            CellGeometry::new(8.25, 22.5).unwrap(),
            (99.0, 90.0),
        );
        let frame = terminal
            .prepare_geometry(next)
            .unwrap()
            .apply_after_worker_resize();
        assert_eq!(frame.grid_dimensions(), before.grid_dimensions());
        assert_eq!(frame.rows, before.rows);
        assert_eq!(frame.cursor_cell, before.cursor_cell);
        assert_eq!(frame.display_revision, 1);
        let stamp = frame.grid_stamp().unwrap();
        assert_eq!(stamp.revision(), old_stamp.revision() + 1);
        assert_ne!(stamp, old_stamp);
        assert_eq!(
            terminal.select_all(old_stamp).err(),
            Some(SelectAllError::Stale)
        );
        assert_eq!(
            terminal.search_view(old_stamp, &query).err(),
            Some(SearchError::Stale)
        );
        assert_eq!(terminal.history_text().unwrap(), old_history);
        let plan = terminal.search_view(stamp, &query).unwrap();
        assert_eq!(plan.count(), 1);
        assert_eq!(plan.ranges(0).unwrap()[0].columns, 1..3);
    }

    #[test]
    fn actual_reflow_retains_history_whole_wide_combining_cells_and_visual_overrides() {
        let mut terminal = measured_terminal();
        terminal.feed("old\r\nmore\r\nA甲e\u{301}ZWXYZ\r\nlast".as_bytes());
        terminal.feed(b"\x1b]11;rgb:33/44/55\x07\x1b[4 q\x1b[?1h\x1b[?2004h");
        let old_history = terminal.history_text().unwrap();
        assert!(old_history.as_str().contains("A甲e\u{301}ZWXYZ"));
        let visual = VisualSettings {
            cursor: CursorMode::Bar,
            cursor_blink: true,
            scheme: Scheme::NexaTerm,
        };
        assert_eq!(terminal.set_visual(0, visual), Some(1));
        let previous = terminal.frame();
        let next = request(
            1,
            Viewport::new(12, 4),
            16,
            CellGeometry::new(9.5, 24.25).unwrap(),
            (76.0, 97.0),
        );
        assert_eq!(next.viewport, Viewport::new(8, 4));
        let frame = terminal
            .prepare_geometry(next)
            .unwrap()
            .apply_after_worker_resize();
        assert_eq!(frame.display_revision, 2);
        assert_eq!(frame.grid_dimensions(), (8, 4));
        assert_eq!(frame.display.visual(), visual);
        assert_eq!(frame.default_background, [0x33, 0x44, 0x55]);
        assert_eq!(frame.cursor_shape, previous.cursor_shape);
        assert_eq!(frame.cursor_blinking, previous.cursor_blinking);
        assert!(terminal.application_cursor() && terminal.bracketed_paste());
        assert_eq!(terminal.history_text().unwrap(), old_history);
        let mut wide = 0;
        let mut combining = 0;
        for (index, row) in frame.rows.iter().enumerate() {
            let clusters = frame.render_clusters(index, row).unwrap();
            assert_eq!(
                clusters
                    .iter()
                    .map(|cluster| cluster.columns)
                    .sum::<usize>(),
                8
            );
            for cluster in clusters {
                if cluster.text == "甲" {
                    assert_eq!(cluster.columns, 2);
                    wide += 1;
                }
                if cluster.text == "e\u{301}" {
                    assert_eq!(cluster.columns, 1);
                    combining += 1;
                }
            }
        }
        assert_eq!((wide, combining), (1, 1));
        let stamp = frame.grid_stamp().unwrap();
        let copy = terminal.select_all(stamp).unwrap();
        assert!(copy.as_str().contains("A甲e\u{301}ZWXYZ"));
        assert!(terminal.feed(&[]).is_empty());
    }

    #[test]
    fn rejects_unmeasured_sync_drag_and_exhausted_identity_without_mutation() {
        let mut nominal = Terminal::with_display(Viewport::new(12, 4), DisplayConfig::default());
        assert_eq!(
            nominal.prepare_geometry(candidate()).err(),
            Some(GeometryError::UnmeasuredDisplay)
        );
        let mut terminal = measured_terminal();
        terminal.feed(b"\x1b[?2026hwait");
        let before = terminal.frame();
        assert!(terminal.synchronizing());
        assert_eq!(
            terminal.prepare_geometry(candidate()).err(),
            Some(GeometryError::Synchronizing)
        );
        assert_eq!(terminal.frame(), before);
        terminal.feed(b"\x1b[?2026l\x1b[?1000;1006h");
        let mut mouse = MouseInput {
            at: CellPoint { row: 1, col: 2 },
            grid: Viewport::new(12, 4),
            kind: MouseKind::PrimaryDown,
            local: false,
            alt: false,
            control: false,
        };
        assert_eq!(terminal.mouse(mouse).bytes, b"\x1b[<0;3;2M");
        let before = terminal.frame();
        assert_eq!(
            terminal.prepare_geometry(candidate()).err(),
            Some(GeometryError::MousePressed)
        );
        assert_eq!(terminal.frame(), before);
        mouse.kind = MouseKind::PrimaryUp;
        assert_eq!(terminal.mouse(mouse).bytes, b"\x1b[<0;3;2m");

        terminal.display_revision = u64::MAX;
        let mut request = candidate();
        request.expected_revision = u64::MAX;
        let before = terminal.frame();
        assert_eq!(
            terminal.prepare_geometry(request).err(),
            Some(GeometryError::RevisionExhausted)
        );
        assert_eq!(terminal.frame(), before);

        terminal.display_revision = 0;
        terminal.grid_stamp = None;
        let before = terminal.frame();
        assert_eq!(
            terminal.prepare_geometry(candidate()).err(),
            Some(GeometryError::RevisionExhausted)
        );
        assert_eq!(terminal.frame(), before);
    }
    #[test]
    fn equal_size_equal_geometry_family_change_is_revisioned_and_never_retargets_other_pane() {
        let mut first = measured_terminal();
        let second = measured_terminal();
        let before = first.frame();
        let id = FontFamilyId::new(1).unwrap();
        let geometry = before.display.geometry();
        let req = GeometryRequest::new(0, Viewport::new(12, 4), 12, geometry, 90.0, 73.0)
            .unwrap()
            .with_family(None, Some(id));
        {
            let _prepared = first.prepare_geometry(req).unwrap();
        }
        assert_eq!(first.frame().display, before.display);
        let frame = first
            .prepare_geometry(req)
            .unwrap()
            .apply_after_worker_resize();
        assert_eq!(frame.display.font_family(), Some(id));
        assert_eq!(
            crate::display::install_process_display(frame.display),
            Err(frame.display)
        );
        assert_eq!(frame.display.geometry(), geometry);
        assert_ne!(frame.grid_stamp(), before.grid_stamp());
        assert_eq!(second.frame().display.font_family(), None);
        let stale = GeometryRequest::new(1, req.viewport(), 16, geometry, 90.0, 73.0).unwrap();
        assert_eq!(
            first.prepare_geometry(stale).err(),
            Some(GeometryError::StaleDisplayRevision)
        );
        let reset = GeometryRequest::new(1, req.viewport(), 12, geometry, 90.0, 73.0)
            .unwrap()
            .with_family(Some(id), None);
        assert_eq!(
            first
                .prepare_geometry(reset)
                .unwrap()
                .apply_after_worker_resize()
                .display
                .font_family(),
            None
        );
    }
}
