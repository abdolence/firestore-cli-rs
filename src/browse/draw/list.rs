use super::footer::{draw_list_footer, Hint};
use super::popup::draw_list_popup;
use super::{
    pane_title, ListLevel, Viewport, Wait, WaitLabel, BROWSE_SCROLL_PADDING, CURSOR_BAR,
    SELECTION_MARKER,
};
use crate::browse::list::{Named, NarrowedList, Reading};
use crate::browse::state::RequestId;
use crate::errors::FsqError;
use crate::render::cut_middle;
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, HighlightSpacing, List, ListItem, Paragraph, Wrap};
use ratatui::Frame;
use std::time::Instant;

/// What a list calls its rows.
pub(super) struct ListWords {
    pub singular: &'static str,
    pub plural: &'static str,
    /// Said when a list that was read holds no row at all.
    pub none_read: &'static str,
}

/// A list of names over the whole screen: a header, the rows in a pane, the keys and what went
/// wrong under it.
pub(super) struct ListPane<'a, Row> {
    pub level: ListLevel,
    pub list: &'a NarrowedList<Row>,
    pub header: String,
    pub words: ListWords,
    /// The call that makes the client of a database the list is opening, which the title shows
    /// before the listing.
    pub opening: Option<RequestId>,
    pub errors: Vec<&'a FsqError>,
    /// What the reader should know about the rows, such as the places that could not be listed.
    /// Any makes the title say the list is incomplete.
    pub warnings: Vec<String>,
    /// The keys of this list besides those every list has.
    pub hints: Vec<Hint>,
    /// The rows as items, given the rows shown and the columns each has.
    pub items: &'a dyn Fn(&[&Row], usize) -> Vec<ListItem<'static>>,
}

impl<Row: Named> ListPane<'_, Row> {
    pub(super) fn draw(self, frame: &mut Frame, viewport: &mut Viewport, now: Instant) {
        let list = self.list;
        let pending = match (self.opening, list.reading()) {
            (Some(request), _) => Some((request, "opening")),
            (None, Reading::Pending(request)) => Some((*request, "listing")),
            _ => None,
        };
        let waited = Wait::track(
            &mut viewport.list(self.level).wait,
            pending.map(|(request, _)| request),
            now,
        );

        let area = frame.area();
        let width = usize::from(area.width);
        let mut problems: Vec<Line> = self
            .errors
            .iter()
            .flat_map(|error| error.footer_lines(width))
            .collect();
        problems.extend(
            self.warnings
                .iter()
                .map(|warning| Line::from(cut_middle(warning, width)).yellow()),
        );
        let [header, body, footer, problem_area] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Fill(1),
            Constraint::Length(1),
            Constraint::Length(u16::try_from(problems.len()).unwrap_or(u16::MAX)),
        ])
        .areas(area);

        frame.render_widget(
            Line::from(Span::from(cut_middle(&self.header, width)).bold()),
            header,
        );

        let shown = list.shown();
        let count = match (list.narrowing(), list.total()) {
            (_, 0) => None,
            (None, total) => Some(format!("{}/{total}", list.selected() + 1)),
            (Some(_), total) if shown.is_empty() => Some(format!("0 of {total}")),
            (Some(_), total) => Some(format!(
                "{}/{} of {total}",
                list.selected() + 1,
                shown.len()
            )),
        };
        let state = match (pending.zip(waited), list.reading()) {
            (Some(((_, what), waited)), _) => {
                Some(Span::from(WaitLabel { what, waited }.to_string()).yellow())
            }
            (None, Reading::Stopped) => Some(Span::from("stopped").dim()),
            (None, Reading::Failed(_)) => Some(Span::from("failed").red()),
            (None, Reading::Read) if !self.warnings.is_empty() => {
                Some(Span::from("incomplete").yellow())
            }
            (None, Reading::Read | Reading::Pending(_)) => None,
        };
        let block = Block::bordered()
            .title(pane_title(Some(self.words.plural), count, state))
            .border_style(Style::new().cyan());
        viewport.page_rows = usize::from(block.inner(body).height);

        match self.nothing_to_show(&shown) {
            Some(note) => frame.render_widget(
                Paragraph::new(note)
                    .dim()
                    .wrap(Wrap { trim: true })
                    .block(block),
                body,
            ),
            None => {
                let room = usize::from(block.inner(body).width)
                    .saturating_sub(Span::from(SELECTION_MARKER).width());
                let items = (self.items)(&shown, room);
                let selection = &mut viewport.list(self.level).selection;
                selection.select(Some(list.selected()));
                frame.render_stateful_widget(
                    List::new(items)
                        .block(block)
                        .highlight_style(CURSOR_BAR)
                        .highlight_symbol(SELECTION_MARKER)
                        .highlight_spacing(HighlightSpacing::Always)
                        .scroll_padding(BROWSE_SCROLL_PADDING),
                    body,
                    selection,
                );
            }
        }

        match list.popup() {
            Some(popup) => draw_list_popup(frame, body, viewport, popup, &self.errors),
            None => viewport.popup = None,
        }
        let hints = self.footer_hints(!shown.is_empty(), pending.is_some());
        draw_list_footer(frame, footer, viewport, list.narrowing(), hints);
        frame.render_widget(Paragraph::new(problems), problem_area);
    }

    /// Why no row shows, and what to do about it. `None` while the first reading is still
    /// pending, which the title shows, and when there are rows.
    fn nothing_to_show(&self, shown: &[&Row]) -> Option<String> {
        if !shown.is_empty() {
            return None;
        }
        match self.list.reading() {
            Reading::Read if self.list.total() == 0 => Some(self.words.none_read.to_string()),
            Reading::Read => Some(format!(
                "no {} matches · Esc shows them all",
                self.words.singular
            )),
            Reading::Stopped => Some("stopped before the first answer · r reads again".to_string()),
            Reading::Failed(_) => Some("the listing failed · r reads again".to_string()),
            Reading::Pending(_) => None,
        }
    }

    fn footer_hints(&self, has_rows: bool, waiting: bool) -> Vec<Hint> {
        let list = self.list;
        let mut hints = vec![Hint::new("↑↓", "move", 1)];
        if has_rows {
            hints.push(Hint::new("→", "open", 2));
        }
        if list.total() > 0 {
            hints.push(Hint::new("/", "narrow", 4));
        }
        hints.push(Hint::new("r", "reload", 1));
        hints.extend(self.hints.iter().copied());
        if list.narrowing().is_some() {
            hints.push(Hint::new("Esc", "clear", 5));
        }
        if !self.errors.is_empty() {
            hints.push(Hint::new("Ctrl-G", "error", 5));
        }
        if waiting {
            hints.push(Hint::new("Ctrl-C", "stop", 6));
        }
        hints
    }
}

#[cfg(test)]
pub(super) mod fixtures {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    /// The lines `draw` puts on a screen `width` columns wide, with `viewport` kept for the next
    /// frame.
    pub fn drawn(
        width: u16,
        viewport: &mut Viewport,
        now: Instant,
        draw: impl FnOnce(&mut Frame, &mut Viewport, Instant),
    ) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, 12)).expect("a test terminal");
        terminal
            .draw(|frame| draw(frame, viewport, now))
            .expect("a frame");
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect()
            })
            .collect()
    }
}
