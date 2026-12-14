use super::footer::{Hint, Hints};
use super::{
    pane_title, Viewport, Wait, WaitLabel, BROWSE_SCROLL_PADDING, CURSOR_BAR, SELECTION_MARKER,
};
use crate::browse::collections::Collections;
use crate::browse::tree::Listing;
use crate::render::cut_middle;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, HighlightSpacing, List, ListItem, Paragraph, Wrap};
use ratatui::Frame;
use std::time::Instant;

impl Collections {
    /// Draws the database in the header, the collections in a pane under it, the keys in the
    /// footer, and under that the error of a listing that failed.
    pub fn draw(&self, frame: &mut Frame, viewport: &mut Viewport, now: Instant) {
        let pending = match self.listing() {
            Listing::Pending(request) => Some(*request),
            Listing::NotListed | Listing::Listed(_) | Listing::Failed(_) => None,
        };
        let waited = Wait::track(&mut viewport.listing_wait, pending, now);

        let area = frame.area();
        let error = match self.listing() {
            Listing::Failed(error) => error.footer_lines(usize::from(area.width)),
            Listing::NotListed | Listing::Pending(_) | Listing::Listed(_) => Vec::new(),
        };
        let [header, body, footer, error_area] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Fill(1),
            Constraint::Length(1),
            Constraint::Length(u16::try_from(error.len()).unwrap_or(u16::MAX)),
        ])
        .areas(area);

        let database = self.documents_path().trim_end_matches("/documents");
        let database = cut_middle(database, usize::from(area.width));
        frame.render_widget(Line::from(Span::from(database).bold()), header);

        let count = (!self.collection_ids().is_empty())
            .then(|| format!("{}/{}", self.selected() + 1, self.collection_ids().len()));
        let state = match (self.listing(), waited) {
            (Listing::Pending(_), Some(waited)) => {
                let listing = WaitLabel {
                    what: "listing",
                    waited,
                };
                Some(Span::from(listing.to_string()).yellow())
            }
            (Listing::NotListed, _) => Some(Span::from("stopped").dim()),
            (Listing::Failed(_), _) => Some(Span::from("failed").red()),
            (Listing::Pending(_) | Listing::Listed(_), _) => None,
        };
        let block = Block::bordered()
            .title(pane_title(Some("collections"), count, state))
            .border_style(Style::new().cyan());
        viewport.page_rows = usize::from(block.inner(body).height);

        match self.nothing_to_show() {
            Some(note) => frame.render_widget(
                Paragraph::new(note)
                    .dim()
                    .wrap(Wrap { trim: true })
                    .block(block),
                body,
            ),
            None => {
                let width = usize::from(block.inner(body).width)
                    .saturating_sub(Span::from(SELECTION_MARKER).width());
                let items: Vec<ListItem> = self
                    .collection_ids()
                    .iter()
                    .map(|id| ListItem::new(cut_middle(id.as_ref(), width)))
                    .collect();
                viewport.collections.select(Some(self.selected()));
                frame.render_stateful_widget(
                    List::new(items)
                        .block(block)
                        .highlight_style(CURSOR_BAR)
                        .highlight_symbol(SELECTION_MARKER)
                        .highlight_spacing(HighlightSpacing::Always)
                        .scroll_padding(BROWSE_SCROLL_PADDING),
                    body,
                    &mut viewport.collections,
                );
            }
        }

        self.draw_footer(frame, footer);
        frame.render_widget(Paragraph::new(error), error_area);
    }

    /// Why no collection shows, and what to do about it. `None` while the first listing is still
    /// pending, which the title shows, and when there are collections.
    fn nothing_to_show(&self) -> Option<&'static str> {
        match self.listing() {
            Listing::Listed(collection_ids) if collection_ids.is_empty() => {
                Some("no collections in this database")
            }
            Listing::NotListed => Some("stopped before the first answer · r reads again"),
            Listing::Failed(_) => Some("the listing failed · r reads again"),
            Listing::Pending(_) | Listing::Listed(_) => None,
        }
    }

    fn draw_footer(&self, frame: &mut Frame, area: Rect) {
        let mut hints = vec![Hint::new("↑↓", "move", 1)];
        if !self.collection_ids().is_empty() {
            hints.push(Hint::new("→", "open", 2));
        }
        if self.is_waiting() {
            hints.push(Hint::new("Ctrl-C", "stop", 3));
        }
        let pinned = Hints(vec![Hint::new("q", "quit", 0)]);
        let [left, right] =
            Layout::horizontal([Constraint::Fill(1), Constraint::Length(pinned.columns())])
                .spacing(2)
                .areas(area);
        frame.render_widget(Hints(hints).fitted(usize::from(left.width)).line(), left);
        frame.render_widget(pinned.line(), right);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browse::editor::FilterHistory;
    use crate::browse::fixtures::firestore_error;
    use crate::browse::state::{Effect, Message, Movement};
    use crate::errors::FsqResult;
    use crate::render::fixtures::DOCUMENTS_PATH;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use std::time::Duration;

    /// The collections after `answer` to their listing, or still waiting for it.
    fn collections(answer: Option<FsqResult<&[&str]>>) -> Collections {
        let (mut collections, Effect::ListRootCollections { request }) =
            Collections::open(DOCUMENTS_PATH, FilterHistory::default())
        else {
            panic!("no listing")
        };
        if let Some(outcome) = answer {
            collections.update(Message::SubcollectionsListed {
                request,
                outcome: outcome.map(|ids| {
                    ids.iter()
                        .map(|id| id.parse().expect("a collection ID"))
                        .collect()
                }),
            });
        }
        collections
    }

    fn drawn(collections: &Collections, now: Instant, viewport: &mut Viewport) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(60, 12)).expect("a test terminal");
        terminal
            .draw(|frame| collections.draw(frame, viewport, now))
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

    fn screen(collections: &Collections) -> String {
        drawn(collections, Instant::now(), &mut Viewport::default()).join("\n")
    }

    #[test]
    fn the_collections_show_under_the_database_with_the_cursor_on_the_first() {
        let mut list = collections(Some(Ok(&["authors", "books", "orders"])));
        let shown = screen(&list);

        assert!(
            shown.contains("projects/latestbit/databases/books-db"),
            "{shown}"
        );
        assert!(shown.contains("collections 1/3"), "{shown}");
        assert!(shown.contains("▌authors"), "{shown}");
        assert!(shown.contains(" books"), "{shown}");
        assert!(shown.contains("q quit"), "{shown}");

        list.update(Message::Move(Movement::Down(1)));
        assert!(screen(&list).contains("▌books"), "the marker moves");
    }

    #[test]
    fn an_empty_database_says_so() {
        let screen = screen(&collections(Some(Ok(&[]))));

        assert!(screen.contains("no collections"), "{screen}");
    }

    #[test]
    fn a_failed_listing_shows_its_error_and_that_r_reads_again() {
        let screen = screen(&collections(Some(Err(firestore_error(
            "Missing or insufficient permissions",
        )))));

        assert!(screen.contains("failed"), "{screen}");
        assert!(screen.contains("insufficient permissions"), "{screen}");
        assert!(screen.contains("r reads again"), "{screen}");
    }

    #[test]
    fn a_pending_listing_shows_how_long_it_has_waited() {
        let list = collections(None);
        let mut viewport = Viewport::default();
        let start = Instant::now();
        drawn(&list, start, &mut viewport);

        let later = drawn(&list, start + Duration::from_secs(3), &mut viewport).join("\n");

        assert!(later.contains("listing"), "{later}");
        assert!(later.contains("3 s"), "{later}");
        assert!(later.contains("Ctrl-C stop"), "{later}");
    }
}
