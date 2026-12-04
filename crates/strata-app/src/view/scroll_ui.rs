//! The vertical scrollbar at the right edge of the page view.
//!
//! The page view scrolls by hand (`DocView::scroll` in content space), so the bar is
//! drawn here too. Its handle shows the viewport against the whole laid-out document;
//! pressing on the handle drags it, pressing elsewhere on the track jumps there (the
//! handle centres on the pointer, as egui's own scroll areas do) and keeps dragging.

use egui::{Id, Rect, Sense, StrokeKind, Ui, pos2, vec2};

use super::DocView;

/// Width of the strip the bar takes at the right of the page view.
pub(super) const BAR_W: f32 = 14.0;
/// Space between the strip's edges and the handle.
const INSET: f32 = 3.0;
/// Shortest handle, so that it stays easy to grab in documents of thousands of pages.
const MIN_HANDLE: f32 = 24.0;

/// The handle of a scrollbar whose track is `track` long, for a `view` of `content`
/// scrolled by `scroll`: the offset of its top from the track's top, and its length.
/// `None` when everything fits.
pub(super) fn handle_span(track: f32, view: f32, content: f32, scroll: f32) -> Option<(f32, f32)> {
    let max = content - view;
    if max <= 0.5 || track <= 0.0 {
        return None;
    }
    let len = (track * view / content).clamp(MIN_HANDLE.min(track), track);
    let top = (scroll / max).clamp(0.0, 1.0) * (track - len);
    Some((top, len))
}

/// The scroll offset that puts the top of a handle `len` long at `top` (the inverse
/// of [`handle_span`]).
pub(super) fn scroll_for(track: f32, view: f32, content: f32, len: f32, top: f32) -> f32 {
    let max = (content - view).max(0.0);
    let travel = track - len;
    if travel <= 0.0 {
        return 0.0;
    }
    (top / travel).clamp(0.0, 1.0) * max
}

impl DocView {
    fn bar_track(&self) -> Rect {
        self.bar.shrink(INSET)
    }

    /// The handle's rectangle on screen for the current scroll.
    fn bar_handle(&self) -> Option<Rect> {
        let track = self.bar_track();
        let (top, len) = handle_span(track.height(), self.viewport.height(), self.layout.height, self.scroll.y)?;
        Some(Rect::from_min_size(pos2(track.min.x, track.min.y + top), vec2(track.width(), len)))
    }

    /// Press and drag on the bar. Runs before the scroll is clamped (which also keeps
    /// the paged view on the row chosen here); [`Self::paint_scrollbar`] draws the result.
    pub(super) fn scrollbar_input(&mut self, ui: &Ui) -> egui::Response {
        let resp = ui.interact(self.bar, Id::new(("vscroll", self.id)), Sense::click_and_drag());
        let (Some(pos), Some(handle)) = (resp.interact_pointer_pos(), self.bar_handle()) else {
            self.bar_grab = None;
            return resp;
        };
        let track = self.bar_track();
        let len = handle.height();
        // Where the pointer holds the handle, from the handle's top.
        let grab = *self.bar_grab.get_or_insert_with(|| {
            if (handle.min.y..=handle.max.y).contains(&pos.y) {
                pos.y - handle.min.y
            } else {
                pos.y - (pos.y - len * 0.5).clamp(track.min.y, track.max.y - len)
            }
        });
        let vh = self.viewport.height();
        let content = self.layout.height;
        let y = scroll_for(track.height(), vh, content, len, pos.y - grab - track.min.y);
        self.scroll.y = y;
        if self.paged && !self.layout.rows.is_empty() {
            // Probe from the top of the view at the top of the track to its bottom at the
            // bottom, so that both ends reach the first and the last row.
            let f = if content > vh { y / (content - vh) } else { 0.0 };
            self.cur_row = self.layout.row_at(y + vh * f);
        }
        resp
    }

    /// Draw the bar, and the page number beside the handle while it is held.
    pub(super) fn paint_scrollbar(&self, ui: &Ui, resp: &egui::Response) {
        let v = ui.visuals();
        let painter = ui.painter_at(self.bar);
        painter.rect_filled(self.bar, 0.0, v.panel_fill);
        let edge = self.bar.left();
        painter.vline(edge, self.bar.y_range(), v.widgets.noninteractive.bg_stroke);
        let Some(handle) = self.bar_handle() else { return };
        let held = resp.is_pointer_button_down_on();
        let over_handle = resp.hovered() && ui.input(|i| i.pointer.latest_pos().is_some_and(|p| handle.contains(p)));
        let (w, alpha) = if held {
            (&v.widgets.active, 0.85)
        } else if over_handle {
            (&v.widgets.hovered, 0.65)
        } else {
            (&v.widgets.inactive, 0.45)
        };
        // Thinner while the pointer is elsewhere, as egui's scroll bars are.
        let handle = if held || resp.hovered() { handle } else { handle.shrink2(vec2(1.0, 0.0)) };
        painter.rect_filled(handle, handle.width() * 0.5, w.fg_stroke.color.gamma_multiply(alpha));

        if held {
            let text = format!("{} / {}", self.current_page() + 1, self.page_count());
            let painter = ui.painter_at(self.viewport.union(self.bar));
            let galley = painter.layout_no_wrap(text, egui::FontId::proportional(14.0), v.text_color());
            let pad = vec2(8.0, 4.0);
            let size = galley.size() + pad * 2.0;
            let y = (handle.center().y - size.y * 0.5).clamp(self.viewport.min.y + 4.0, (self.viewport.max.y - size.y - 4.0).max(self.viewport.min.y));
            let r = Rect::from_min_size(pos2(edge - 6.0 - size.x, y), size);
            painter.rect(r, 4.0, v.window_fill, v.window_stroke, StrokeKind::Inside);
            painter.galley(r.min + pad, galley, v.text_color());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_handle_when_everything_fits() {
        assert_eq!(handle_span(500.0, 800.0, 800.0, 0.0), None);
        assert_eq!(handle_span(500.0, 800.0, 600.0, 0.0), None);
    }

    #[test]
    fn handle_shows_the_view_in_the_content() {
        // A quarter of the content is in view: the handle is a quarter of the track.
        let (top, len) = handle_span(400.0, 100.0, 400.0, 0.0).unwrap();
        assert_eq!((top, len), (0.0, 100.0));
        let (top, _) = handle_span(400.0, 100.0, 400.0, 300.0).unwrap();
        assert_eq!(top, 300.0);
        let (top, _) = handle_span(400.0, 100.0, 400.0, 150.0).unwrap();
        assert_eq!(top, 150.0);
        // Scroll beyond either end (the paged view centres short rows) stays on the track.
        assert_eq!(handle_span(400.0, 100.0, 400.0, -40.0).unwrap().0, 0.0);
        assert_eq!(handle_span(400.0, 100.0, 400.0, 900.0).unwrap().0, 300.0);
    }

    #[test]
    fn long_documents_keep_a_handle_to_grab() {
        // 2,000 pages of 1,000 points in an 800-point view.
        let (top, len) = handle_span(800.0, 800.0, 2_000_000.0, 1_000_000.0 - 400.0).unwrap();
        assert_eq!(len, MIN_HANDLE);
        assert!((top - (800.0 - MIN_HANDLE) * 0.5).abs() < 0.01);
    }

    #[test]
    fn dragging_the_handle_inverts_its_placement() {
        let (track, view, content) = (600.0, 900.0, 250_000.0);
        for scroll in [0.0, 1234.5, 100_000.0, content - view] {
            let (top, len) = handle_span(track, view, content, scroll).unwrap();
            let back = scroll_for(track, view, content, len, top);
            assert!((back - scroll).abs() < 0.5, "{scroll} -> {top} -> {back}");
        }
        // Past the ends of the track.
        let len = handle_span(track, view, content, 0.0).unwrap().1;
        assert_eq!(scroll_for(track, view, content, len, -50.0), 0.0);
        assert_eq!(scroll_for(track, view, content, len, track), content - view);
    }
}
