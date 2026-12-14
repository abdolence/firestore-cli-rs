use super::footer::{draw_list_footer, Hint};
use super::{
    pane_title, Viewport, Wait, WaitLabel, BROWSE_SCROLL_PADDING, CURSOR_BAR, SELECTION_MARKER,
};
use crate::browse::databases::{Databases, Opening, Reading};
use crate::databases::{DatabaseRow, EditionName, TypeName};
use crate::render::cut_middle;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, HighlightSpacing, List, ListItem, Paragraph, Wrap};
use ratatui::Frame;
use std::time::Instant;

/// Shown where a listed database has nothing to report for a column.
const NOT_REPORTED: &str = "-";
/// The gap between the columns of a row.
const COLUMN_GAP: &str = "  ";
/// Marks the database the browser is on, ahead of its ID. Every other row is padded to match.
const CURRENT_MARKER: &str = "* ";

impl Databases {
    /// Draws the project in the header, the databases in a pane under it, the keys in the footer,
    /// and under that what went wrong: a listing or an opening that failed, and the locations
    /// that could not be listed.
    pub fn draw(&self, frame: &mut Frame, viewport: &mut Viewport, now: Instant) {
        let pending = match (self.reading(), self.opening()) {
            (_, Opening::Connecting { request, .. }) | (Reading::Pending(request), _) => {
                Some(*request)
            }
            _ => None,
        };
        let waited = Wait::track(&mut viewport.listing_wait, pending, now);

        let area = frame.area();
        let width = usize::from(area.width);
        let mut problems = Vec::new();
        if let Reading::Failed(error) = self.reading() {
            problems.extend(error.footer_lines(width));
        }
        if let Opening::Failed(error) = self.opening() {
            problems.extend(error.footer_lines(width));
        }
        if !self.unreachable().is_empty() {
            let text = format!("not listed, unreachable: {}", self.unreachable().join(", "));
            problems.push(Line::from(cut_middle(&text, width)).yellow());
        }
        let [header, body, footer, problem_area] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Fill(1),
            Constraint::Length(1),
            Constraint::Length(u16::try_from(problems.len()).unwrap_or(u16::MAX)),
        ])
        .areas(area);

        let project = format!("projects/{}", self.project());
        frame.render_widget(
            Line::from(Span::from(cut_middle(&project, width)).bold()),
            header,
        );

        let shown = self.shown();
        let count = match (self.narrowing(), self.total()) {
            (_, 0) => None,
            (None, total) => Some(format!("{}/{total}", self.selected() + 1)),
            (Some(_), total) if shown.is_empty() => Some(format!("0 of {total}")),
            (Some(_), total) => Some(format!(
                "{}/{} of {total}",
                self.selected() + 1,
                shown.len()
            )),
        };
        let state = match (self.opening(), self.reading(), waited) {
            (Opening::Connecting { .. }, _, waited) => Some(waiting("opening", waited)),
            (_, Reading::Pending(_), waited) => Some(waiting("listing", waited)),
            (_, Reading::NotRead, _) => Some(Span::from("stopped").dim()),
            (_, Reading::Failed(_), _) => Some(Span::from("failed").red()),
            (_, Reading::Read(_), _) if !self.unreachable().is_empty() => {
                Some(Span::from("incomplete").yellow())
            }
            (_, Reading::Read(_), _) => None,
        };
        let block = Block::bordered()
            .title(pane_title(Some("databases"), count, state))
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
                let inner = usize::from(block.inner(body).width)
                    .saturating_sub(Span::from(SELECTION_MARKER).width());
                let columns = Columns::of(&shown, inner);
                let items: Vec<ListItem> = shown
                    .iter()
                    .map(|row| ListItem::new(columns.line(row, self.current())))
                    .collect();
                viewport.databases.select(Some(self.selected()));
                frame.render_stateful_widget(
                    List::new(items)
                        .block(block)
                        .highlight_style(CURSOR_BAR)
                        .highlight_symbol(SELECTION_MARKER)
                        .highlight_spacing(HighlightSpacing::Always)
                        .scroll_padding(BROWSE_SCROLL_PADDING),
                    body,
                    &mut viewport.databases,
                );
            }
        }

        self.draw_footer(frame, footer, viewport, &shown);
        frame.render_widget(Paragraph::new(problems), problem_area);
    }

    /// Why no database shows, and what to do about it. `None` while the first listing is still
    /// pending, which the title shows, and when there are databases.
    fn nothing_to_show(&self, shown: &[&DatabaseRow]) -> Option<&'static str> {
        match self.reading() {
            Reading::Read(_) if self.total() == 0 => Some("no databases in this project"),
            Reading::Read(_) if shown.is_empty() => {
                Some("no database matches · Esc shows them all")
            }
            Reading::NotRead => Some("stopped before the first answer · r reads again"),
            Reading::Pending(_) | Reading::Read(_) | Reading::Failed(_) => None,
        }
    }

    fn draw_footer(
        &self,
        frame: &mut Frame,
        area: Rect,
        viewport: &mut Viewport,
        shown: &[&DatabaseRow],
    ) {
        let mut hints = vec![Hint::new("↑↓", "move", 1)];
        if !shown.is_empty() {
            hints.push(Hint::new("→", "open", 2));
        }
        if self.total() > 0 {
            hints.push(Hint::new("/", "narrow", 4));
        }
        if self.narrowing().is_some() {
            hints.push(Hint::new("Esc", "clear", 5));
        }
        if self.is_waiting() {
            hints.push(Hint::new("Ctrl-C", "stop", 3));
        }
        draw_list_footer(frame, area, viewport, self.mode(), self.narrowing(), hints);
    }
}

/// The spinner and what the list waits for, then how long it has waited once that is a second or
/// more. Before the first frame has timed the wait it is the name alone.
fn waiting(what: &'static str, waited: Option<std::time::Duration>) -> Span<'static> {
    let label = match waited {
        Some(waited) => WaitLabel { what, waited }.to_string(),
        None => what.to_string(),
    };
    Span::from(label).yellow()
}

/// The widths the columns of the rows share, so that the rows line up.
struct Columns {
    id: usize,
    edition: usize,
    database_type: usize,
}

impl Columns {
    /// The widths for `rows` in `room` columns, where an ID never takes more than half.
    fn of(rows: &[&DatabaseRow], room: usize) -> Self {
        let widest = |text: fn(&DatabaseRow) -> String| {
            rows.iter()
                .map(|row| Span::from(text(row)).width())
                .max()
                .unwrap_or_default()
        };
        Self {
            id: widest(|row| row.id.to_string()).min((room / 2).max(CURRENT_MARKER.len())),
            edition: widest(edition_text),
            database_type: widest(type_text),
        }
    }

    fn line(&self, row: &DatabaseRow, current: &crate::connection::DatabaseId) -> Line<'static> {
        let marker = if row.id == *current {
            CURRENT_MARKER
        } else {
            "  "
        };
        let id = cut_middle(row.id.as_str(), self.id);
        let id_padding = self.id.saturating_sub(Span::from(id.clone()).width());
        let details = format!(
            "{COLUMN_GAP}{edition:<edition_width$}{COLUMN_GAP}{kind:<type_width$}{COLUMN_GAP}{location}",
            edition = edition_text(row),
            edition_width = self.edition,
            kind = type_text(row),
            type_width = self.database_type,
            location = row.location_name().unwrap_or(NOT_REPORTED),
        );
        Line::from(vec![
            Span::from(format!("{marker}{id}{}", " ".repeat(id_padding))),
            Span::from(details).dim(),
        ])
    }
}

fn edition_text(row: &DatabaseRow) -> String {
    row.edition.map_or(NOT_REPORTED.to_string(), |edition| {
        EditionName(edition).to_string()
    })
}

fn type_text(row: &DatabaseRow) -> String {
    row.database_type
        .map_or(NOT_REPORTED.to_string(), |database_type| {
            TypeName(database_type).to_string()
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browse::databases::tests::listing;
    use crate::browse::editor::FilterHistory;
    use crate::browse::editor::LineEdit;
    use crate::browse::fixtures::firestore_error;
    use crate::browse::state::{Effect, Message, Movement};
    use crate::connection::{DatabaseId, ProjectId};
    use crate::databases::DatabaseListing;
    use crate::errors::FsqResult;
    use firestore::{
        FirestoreDatabaseEdition, FirestoreDatabaseId, FirestoreDatabaseListing,
        FirestoreDatabaseType, FirestoreListedDatabase, FirestoreLocationId,
    };
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use std::time::Duration;

    /// The databases of `latestbit`, on `(default)`, after `answer` to their listing, or still
    /// waiting for it.
    fn databases(answer: Option<FsqResult<DatabaseListing>>) -> Databases {
        let (mut databases, Effect::ListDatabases { request }) = Databases::open(
            ProjectId::from("latestbit"),
            DatabaseId::from("(default)"),
            FilterHistory::default(),
        ) else {
            panic!("no listing")
        };
        if let Some(outcome) = answer {
            databases.update(Message::DatabasesListed { request, outcome });
        }
        databases
    }

    fn drawn(databases: &Databases, now: Instant, viewport: &mut Viewport) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(70, 12)).expect("a test terminal");
        terminal
            .draw(|frame| databases.draw(frame, viewport, now))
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

    fn screen(databases: &Databases) -> String {
        drawn(databases, Instant::now(), &mut Viewport::default()).join("\n")
    }

    fn typed(databases: &mut Databases, text: &str) {
        databases.update(Message::EditFilter);
        for character in text.chars() {
            databases.update(Message::Edit(LineEdit::Insert(character)));
        }
    }

    #[test]
    fn each_database_shows_its_edition_type_and_location_and_the_current_one_is_marked() {
        let mut list = databases(Some(Ok(DatabaseListing::from(FirestoreDatabaseListing {
            databases: vec![
                FirestoreListedDatabase {
                    id: FirestoreDatabaseId::new("(default)".to_string()),
                    edition: FirestoreDatabaseEdition::Standard,
                    database_type: Some(FirestoreDatabaseType::FirestoreNative),
                    location_id: Some(FirestoreLocationId::new("europe-west3".to_string())),
                },
                FirestoreListedDatabase {
                    id: FirestoreDatabaseId::new("orders".to_string()),
                    edition: FirestoreDatabaseEdition::Enterprise,
                    database_type: None,
                    location_id: None,
                },
            ],
            unreachable: Vec::new(),
        }))));
        let shown = screen(&list);

        assert!(shown.contains("projects/latestbit"), "{shown}");
        assert!(shown.contains("databases 1/2"), "{shown}");
        assert!(shown.contains("▌* (default)"), "{shown}");
        assert!(shown.contains("standard"), "{shown}");
        assert!(shown.contains("native"), "{shown}");
        assert!(shown.contains("europe-west3"), "{shown}");
        assert!(shown.contains("   orders"), "{shown}");
        assert!(shown.contains("enterprise"), "{shown}");
        assert!(shown.contains("q quit"), "{shown}");

        list.update(Message::Move(Movement::Down(1)));
        assert!(screen(&list).contains("▌  orders"), "the marker moves");
    }

    #[test]
    fn a_refused_listing_shows_firestores_error_and_the_current_database_alone() {
        let shown = screen(&databases(Some(Err(firestore_error(
            "Missing datastore.databases.list",
        )))));

        assert!(shown.contains("failed"), "{shown}");
        assert!(shown.contains("databases.list"), "{shown}");
        assert!(shown.contains("▌* (default)"), "{shown}");
        assert!(shown.contains("→ open"), "{shown}");
        assert!(shown.contains("databases 1/1"), "{shown}");
    }

    #[test]
    fn locations_that_could_not_be_listed_show_so_the_list_does_not_look_complete() {
        let shown = screen(&databases(Some(Ok(DatabaseListing::from(
            FirestoreDatabaseListing {
                databases: Vec::new(),
                unreachable: vec!["projects/latestbit/locations/europe-west1".to_string()],
            },
        )))));

        assert!(shown.contains("incomplete"), "{shown}");
        assert!(shown.contains("locations/europe-west1"), "{shown}");
    }

    #[test]
    fn a_project_without_databases_says_so() {
        let shown = screen(&databases(Some(Ok(listing(&[])))));

        assert!(shown.contains("no databases"), "{shown}");
    }

    #[test]
    fn a_list_being_narrowed_shows_the_matches_the_text_typed_and_how_many_of_all() {
        let mut list = databases(Some(Ok(listing(&["(default)", "orders-eu", "stock"]))));
        typed(&mut list, "or");
        let shown = screen(&list);

        assert!(shown.contains("databases 1/1 of 3"), "{shown}");
        assert!(shown.contains("orders-eu"), "{shown}");
        assert!(!shown.contains("stock"), "{shown}");
        assert!(shown.contains("/ or"), "{shown}");
        assert!(shown.contains("Enter keep"), "{shown}");
    }

    #[test]
    fn an_id_no_database_contains_says_so_and_how_to_show_them_all() {
        let mut list = databases(Some(Ok(listing(&["(default)", "stock"]))));
        typed(&mut list, "zzz");
        list.update(Message::RunFilter);
        let shown = screen(&list);

        assert!(shown.contains("no database matches"), "{shown}");
        assert!(shown.contains("Esc shows them all"), "{shown}");
    }

    #[test]
    fn a_pending_listing_shows_how_long_it_has_waited() {
        let list = databases(None);
        let mut viewport = Viewport::default();
        let start = Instant::now();
        drawn(&list, start, &mut viewport);

        let later = drawn(&list, start + Duration::from_secs(3), &mut viewport).join("\n");

        assert!(later.contains("listing"), "{later}");
        assert!(later.contains("3 s"), "{later}");
        assert!(later.contains("Ctrl-C stop"), "{later}");
    }

    #[test]
    fn opening_a_database_shows_that_it_waits_and_a_failure_to_open_shows_its_error() {
        let mut list = databases(Some(Ok(listing(&["(default)", "orders"]))));
        list.update(Message::Move(Movement::Down(1)));
        let Some(Effect::OpenDatabase { request, .. }) = list.update(Message::Open) else {
            panic!("no database opened")
        };
        let opening = screen(&list);
        assert!(opening.contains("opening"), "{opening}");
        assert!(opening.contains("Ctrl-C stop"), "{opening}");

        list.update(Message::DatabaseNotOpened {
            request,
            error: firestore_error("The credentials were refused"),
        });
        let failed = screen(&list);
        assert!(failed.contains("credentials were refused"), "{failed}");
        assert!(!failed.contains("opening"), "{failed}");
    }
}
