use super::list::{ListPane, ListWords};
use super::{ListLevel, Viewport};
use crate::browse::databases::{Databases, Opening};
use crate::browse::list::Reading;
use crate::connection::DatabaseId;
use crate::databases::DatabaseRow;
use crate::render::cut_middle;
use ratatui::style::Stylize;
use ratatui::text::{Line, Span};
use ratatui::widgets::ListItem;
use ratatui::Frame;
use std::time::Instant;

/// Shown where a listed database has nothing to report for a column.
const NOT_REPORTED: &str = "-";
const COLUMN_GAP: &str = "  ";
/// Marks the database the browser is on, ahead of its ID. Every other row is padded to match.
const CURRENT_MARKER: &str = "* ";

impl Databases {
    /// Draws the project in the header, the databases in a pane under it, the keys in the footer,
    /// and under that what went wrong: a listing or an opening that failed, and the locations
    /// that could not be listed.
    pub fn draw(&self, frame: &mut Frame, viewport: &mut Viewport, now: Instant) {
        let mut errors = Vec::new();
        if let Reading::Failed(error) = self.list().reading() {
            errors.push(error);
        }
        if let Opening::Failed(error) = self.opening() {
            errors.push(error);
        }
        let warnings = match self.unreachable() {
            [] => Vec::new(),
            unreachable => vec![format!(
                "not listed, unreachable: {}",
                unreachable.join(", ")
            )],
        };
        let opening = match self.opening() {
            Opening::Connecting { request } => Some(*request),
            Opening::Idle | Opening::Failed(_) => None,
        };
        ListPane {
            level: ListLevel::Databases,
            list: self.list(),
            header: format!("projects/{}", self.project()),
            words: ListWords {
                singular: "database",
                plural: "databases",
                none_read: "no databases in this project",
            },
            opening,
            errors,
            warnings,
            hints: Vec::new(),
            items: &|rows, room| {
                let columns = Columns::of(rows, room);
                rows.iter()
                    .map(|row| ListItem::new(columns.line(row, self.current())))
                    .collect()
            },
        }
        .draw(frame, viewport, now);
    }
}

/// What a row shows besides its ID.
struct Cells {
    edition: String,
    database_type: String,
    location: String,
}

impl Cells {
    fn of(row: &DatabaseRow) -> Self {
        let or_not_reported =
            |text: Option<String>| text.unwrap_or_else(|| NOT_REPORTED.to_string());
        Self {
            edition: or_not_reported(row.edition_name()),
            database_type: or_not_reported(row.type_name()),
            location: or_not_reported(row.location_name().map(str::to_string)),
        }
    }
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
            edition: widest(|row| Cells::of(row).edition),
            database_type: widest(|row| Cells::of(row).database_type),
        }
    }

    fn line(&self, row: &DatabaseRow, current: Option<&DatabaseId>) -> Line<'static> {
        let marker = if current == Some(&row.id) {
            CURRENT_MARKER
        } else {
            "  "
        };
        let id = cut_middle(row.id.as_str(), self.id);
        let id_padding = self.id.saturating_sub(Span::from(id.clone()).width());
        let cells = Cells::of(row);
        let details = format!(
            "{COLUMN_GAP}{edition:<edition_width$}{COLUMN_GAP}{kind:<type_width$}{COLUMN_GAP}{location}",
            edition = cells.edition,
            edition_width = self.edition,
            kind = cells.database_type,
            type_width = self.database_type,
            location = cells.location,
        );
        Line::from(vec![
            Span::from(format!("{marker}{id}{}", " ".repeat(id_padding))),
            Span::from(details).dim(),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browse::collections::Collections;
    use crate::browse::databases::tests::listing;
    use crate::browse::draw::list::fixtures::drawn;
    use crate::browse::editor::{FilterHistory, LineEdit};
    use crate::browse::fixtures::firestore_error;
    use crate::browse::state::{Effect, Message, Movement};
    use crate::connection::ProjectId;
    use crate::databases::DatabaseListing;
    use crate::errors::FsqResult;
    use crate::render::fixtures::DOCUMENTS_PATH;
    use firestore::{
        FirestoreDatabaseEdition, FirestoreDatabaseId, FirestoreDatabaseListing,
        FirestoreDatabaseType, FirestoreListedDatabase, FirestoreLocationId,
    };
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

    fn screen(databases: &Databases) -> String {
        drawn(
            70,
            &mut Viewport::default(),
            Instant::now(),
            |frame, viewport, now| databases.draw(frame, viewport, now),
        )
        .join("\n")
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
    fn a_wait_for_one_list_does_not_carry_over_to_the_other() {
        let (collections, _) = Collections::open(DOCUMENTS_PATH, FilterHistory::default());
        let databases = databases(None);
        let mut viewport = Viewport::default();
        let start = Instant::now();
        drawn(70, &mut viewport, start, |frame, viewport, now| {
            collections.draw(frame, viewport, now)
        });

        let later = drawn(
            70,
            &mut viewport,
            start + Duration::from_secs(3),
            |frame, viewport, now| databases.draw(frame, viewport, now),
        )
        .join("\n");

        assert!(later.contains("listing"), "{later}");
        assert!(!later.contains("3 s"), "{later}");
    }

    #[test]
    fn a_project_without_databases_says_so() {
        let (mut list, Effect::ListDatabases { request }) = Databases::missing(
            ProjectId::from("latestbit"),
            firestore_error("The database no-such-database does not exist"),
            FilterHistory::default(),
        ) else {
            panic!("no listing")
        };
        list.update(Message::DatabasesListed {
            request,
            outcome: Ok(listing(&[])),
        });
        let shown = screen(&list);

        assert!(shown.contains("no databases"), "{shown}");
    }

    #[test]
    fn a_list_being_narrowed_shows_the_matches_and_how_many_of_all() {
        let mut list = databases(Some(Ok(listing(&["(default)", "orders-eu", "stock"]))));
        list.update(Message::EditFilter);
        for letter in "or".chars() {
            list.update(Message::Edit(LineEdit::Insert(letter)));
        }
        let shown = screen(&list);

        assert!(shown.contains("databases 1/1 of 3"), "{shown}");
        assert!(shown.contains("orders-eu"), "{shown}");
        assert!(!shown.contains("stock"), "{shown}");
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
