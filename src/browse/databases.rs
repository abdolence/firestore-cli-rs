//! The list of the databases of the project, the level above the list of collections.

use super::editor::FilterHistory;
use super::narrowing::Narrowing;
use super::state::{Effect, Message, Mode, RequestId};
use crate::connection::{DatabaseId, ProjectId};
use crate::databases::{DatabaseListing, DatabaseRow};
use crate::errors::{FsqError, FsqResult};

/// What the list knows of the databases of the project.
#[derive(Debug)]
pub enum Reading {
    /// The listing was stopped before it answered.
    NotRead,
    Pending(RequestId),
    Read(DatabaseListing),
    Failed(FsqError),
}

/// Where opening the database under the cursor stands.
#[derive(Debug)]
pub enum Opening {
    Idle,
    /// Making the client of the database, for the call `request`.
    Connecting {
        request: RequestId,
    },
    /// The client could not be made.
    Failed(FsqError),
}

/// The databases of the project, listed once, with a cursor on one of them, narrowed to the IDs
/// that contain a text when one is typed. When the listing fails the list holds the database the
/// browser is on, so that going back down is still possible. It holds the filter history while no
/// browser does.
#[derive(Debug)]
pub struct Databases {
    project: ProjectId,
    /// The database the browser is on, which the list marks.
    current: DatabaseId,
    /// The only row of a list that failed to read.
    current_row: DatabaseRow,
    reading: Reading,
    opening: Opening,
    /// The position of the cursor among the rows [`Self::shown`] returns.
    selected: usize,
    last_request: RequestId,
    history: FilterHistory,
    narrowing: Option<Narrowing>,
    /// The database the cursor goes to when the first listing arrives.
    cursor_on: Option<DatabaseId>,
}

impl Databases {
    /// A list of the databases of `project`, with the cursor on `current` once it is listed, and
    /// the listing that reads them.
    pub fn open(project: ProjectId, current: DatabaseId, history: FilterHistory) -> (Self, Effect) {
        let request = RequestId::default().following();
        let databases = Self {
            project,
            current_row: DatabaseRow::from(current.clone()),
            cursor_on: Some(current.clone()),
            current,
            reading: Reading::Pending(request),
            opening: Opening::Idle,
            selected: 0,
            last_request: request,
            history,
            narrowing: None,
        };
        (databases, Effect::ListDatabases { request })
    }

    fn rows(&self) -> &[DatabaseRow] {
        match &self.reading {
            Reading::Read(listing) => listing.rows(),
            Reading::Failed(_) => std::slice::from_ref(&self.current_row),
            Reading::NotRead | Reading::Pending(_) => &[],
        }
    }

    /// The databases the narrowing leaves, all of them while there is none.
    pub fn shown(&self) -> Vec<&DatabaseRow> {
        self.rows()
            .iter()
            .filter(|row| {
                self.narrowing
                    .as_ref()
                    .is_none_or(|narrowing| narrowing.admits(row.id.as_str()))
            })
            .collect()
    }

    /// How many databases there are before the narrowing.
    pub fn total(&self) -> usize {
        self.rows().len()
    }

    /// What the keys go to: the text of the narrowing while it is typed, else the list.
    pub fn mode(&self) -> Mode {
        match &self.narrowing {
            Some(narrowing) if narrowing.is_typing() => Mode::Narrowing,
            Some(_) | None => Mode::Panes,
        }
    }

    pub fn narrowing(&self) -> Option<&Narrowing> {
        self.narrowing.as_ref()
    }

    pub fn update(&mut self, message: Message) -> Option<Effect> {
        match message {
            Message::Move(movement) => {
                self.selected = movement.applied_to(self.selected, self.shown().len());
            }
            Message::Expand | Message::Open => return self.open_selected(),
            Message::EditFilter => self.narrow(|narrowing| match narrowing {
                Some(narrowing) => narrowing.resume_typing(),
                None => *narrowing = Some(Narrowing::start()),
            }),
            Message::Edit(edit) if self.mode() == Mode::Narrowing => self.narrow(|narrowing| {
                if let Some(narrowing) = narrowing {
                    narrowing.apply(edit);
                }
            }),
            Message::Paste(pasted) if self.mode() == Mode::Narrowing => self.narrow(|narrowing| {
                if let Some(narrowing) = narrowing {
                    narrowing.paste(&pasted);
                }
            }),
            Message::RunFilter => self.narrow(|narrowing| match narrowing {
                Some(kept) if kept.text().is_empty() => *narrowing = None,
                Some(kept) => kept.stop_typing(),
                None => {}
            }),
            Message::CancelFilter | Message::Back => self.narrow(|narrowing| *narrowing = None),
            Message::Reload if !matches!(self.opening, Opening::Connecting { .. }) => {
                self.last_request = self.last_request.following();
                self.reading = Reading::Pending(self.last_request);
                return Some(Effect::ListDatabases {
                    request: self.last_request,
                });
            }
            Message::DatabasesListed { request, outcome } => self.listed(request, outcome),
            Message::DatabaseNotOpened { request, error } if self.is_connecting(request) => {
                self.opening = Opening::Failed(error);
            }
            Message::Interrupt => return self.interrupt(),
            Message::Quit => return Some(Effect::Quit),
            _ => {}
        }
        None
    }

    /// Asks to open the database under the cursor, unless one is being opened already.
    fn open_selected(&mut self) -> Option<Effect> {
        if matches!(self.opening, Opening::Connecting { .. }) {
            return None;
        }
        let database = self.shown().get(self.selected)?.id.clone();
        self.last_request = self.last_request.following();
        self.opening = Opening::Connecting {
            request: self.last_request,
        };
        Some(Effect::OpenDatabase {
            request: self.last_request,
            database,
        })
    }

    /// Changes the narrowing with `change`, and keeps the cursor on its database when that is
    /// still shown, else puts it on the first.
    fn narrow(&mut self, change: impl FnOnce(&mut Option<Narrowing>)) {
        let kept = self.shown().get(self.selected).map(|row| row.id.clone());
        change(&mut self.narrowing);
        self.selected = kept
            .and_then(|kept| self.position_of(&kept))
            .unwrap_or_default();
    }

    fn position_of(&self, database: &DatabaseId) -> Option<usize> {
        self.shown().iter().position(|row| row.id == *database)
    }

    /// Keeps the outcome of the listing `request`, unless the list stopped waiting for it, and
    /// keeps the cursor inside the databases.
    fn listed(&mut self, request: RequestId, outcome: FsqResult<DatabaseListing>) {
        if !matches!(self.reading, Reading::Pending(pending) if pending == request) {
            return;
        }
        self.reading = match outcome {
            Ok(listing) => Reading::Read(listing),
            Err(error) => Reading::Failed(error),
        };
        let position = self
            .cursor_on
            .take()
            .and_then(|database| self.position_of(&database));
        self.selected = position.unwrap_or(self.selected.min(self.shown().len().saturating_sub(1)));
    }

    /// Ctrl-C stops waiting for Firestore, else drops the narrowing being typed, else quits.
    fn interrupt(&mut self) -> Option<Effect> {
        if self.is_waiting() {
            if matches!(self.reading, Reading::Pending(_)) {
                self.reading = Reading::NotRead;
            }
            if matches!(self.opening, Opening::Connecting { .. }) {
                self.opening = Opening::Idle;
            }
            return Some(Effect::Cancel);
        }
        if self.mode() == Mode::Narrowing {
            self.narrow(|narrowing| *narrowing = None);
            return None;
        }
        Some(Effect::Quit)
    }

    /// The locations Firestore could not list databases from, none unless the listing arrived.
    pub fn unreachable(&self) -> &[String] {
        match &self.reading {
            Reading::Read(listing) => listing.unreachable(),
            Reading::NotRead | Reading::Pending(_) | Reading::Failed(_) => &[],
        }
    }

    pub fn reading(&self) -> &Reading {
        &self.reading
    }

    pub fn opening(&self) -> &Opening {
        &self.opening
    }

    pub fn project(&self) -> &ProjectId {
        &self.project
    }

    pub fn current(&self) -> &DatabaseId {
        &self.current
    }

    pub fn selected(&self) -> usize {
        self.selected
    }

    /// Whether the list waits for Firestore: for the listing, or for the client of a database.
    pub fn is_waiting(&self) -> bool {
        matches!(self.reading, Reading::Pending(_))
            || matches!(self.opening, Opening::Connecting { .. })
    }

    /// Whether the list waits for the client of the database that the call `request` makes.
    pub fn is_connecting(&self, request: RequestId) -> bool {
        matches!(&self.opening, Opening::Connecting { request: connecting, .. } if *connecting == request)
    }

    pub fn take_history(&mut self) -> FilterHistory {
        std::mem::take(&mut self.history)
    }

    pub fn into_history(self) -> FilterHistory {
        self.history
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::browse::editor::LineEdit;
    use crate::browse::fixtures::firestore_error;
    use crate::browse::state::Movement;
    use firestore::{
        FirestoreDatabaseEdition, FirestoreDatabaseId, FirestoreDatabaseListing,
        FirestoreDatabaseType, FirestoreListedDatabase,
    };

    pub fn listing(ids: &[&str]) -> DatabaseListing {
        DatabaseListing::from(FirestoreDatabaseListing {
            databases: ids
                .iter()
                .map(|id| FirestoreListedDatabase {
                    id: FirestoreDatabaseId::new((*id).to_string()),
                    edition: FirestoreDatabaseEdition::Standard,
                    database_type: Some(FirestoreDatabaseType::FirestoreNative),
                    location_id: None,
                })
                .collect(),
            unreachable: Vec::new(),
        })
    }

    fn database(id: &str) -> DatabaseId {
        DatabaseId::from(id)
    }

    fn request_of(effect: Option<Effect>) -> RequestId {
        match effect {
            Some(Effect::ListDatabases { request }) => request,
            other => panic!("no listing: {other:?}"),
        }
    }

    /// Databases on `current` that have listed `ids`.
    fn listed(current: &str, ids: &[&str]) -> Databases {
        let (mut databases, effect) = Databases::open(
            ProjectId::from("latestbit"),
            database(current),
            FilterHistory::default(),
        );
        databases.update(Message::DatabasesListed {
            request: request_of(Some(effect)),
            outcome: Ok(listing(ids)),
        });
        databases
    }

    fn shown(databases: &Databases) -> Vec<String> {
        databases
            .shown()
            .iter()
            .map(|row| row.id.to_string())
            .collect()
    }

    fn opened(effect: Option<Effect>) -> (RequestId, DatabaseId) {
        match effect {
            Some(Effect::OpenDatabase { request, database }) => (request, database),
            other => panic!("no database opened: {other:?}"),
        }
    }

    #[test]
    fn enter_and_right_open_the_database_under_the_cursor() {
        for open in [Message::Open, Message::Expand] {
            let mut databases = listed("(default)", &["(default)", "orders", "stock"]);
            databases.update(Message::Move(Movement::Down(1)));

            let (_, chosen) = opened(databases.update(open));

            assert_eq!(chosen, database("orders"));
            assert!(databases.is_waiting());
        }
    }

    #[test]
    fn the_cursor_starts_on_the_current_database_and_else_on_the_first() {
        assert_eq!(
            listed("orders", &["(default)", "orders", "stock"]).selected(),
            1
        );
        assert_eq!(listed("gone", &["(default)", "orders"]).selected(), 0);
    }

    #[test]
    fn a_listing_that_failed_leaves_the_current_database_as_the_only_row_and_it_opens() {
        let (mut databases, effect) = Databases::open(
            ProjectId::from("latestbit"),
            database("orders"),
            FilterHistory::default(),
        );
        databases.update(Message::DatabasesListed {
            request: request_of(Some(effect)),
            outcome: Err(firestore_error("Missing datastore.databases.list")),
        });

        assert!(matches!(databases.reading(), Reading::Failed(_)));
        assert_eq!(shown(&databases), ["orders"]);
        let (_, chosen) = opened(databases.update(Message::Open));
        assert_eq!(chosen, database("orders"));
    }

    #[test]
    fn nothing_opens_while_the_listing_is_pending_empty_or_stopped() {
        let (mut pending, _) = Databases::open(
            ProjectId::from("latestbit"),
            database("orders"),
            FilterHistory::default(),
        );
        let mut empty = listed("orders", &[]);
        let mut stopped = listed("orders", &["orders"]);
        stopped.update(Message::Reload);
        stopped.update(Message::Interrupt);

        for databases in [&mut pending, &mut empty, &mut stopped] {
            assert_eq!(databases.update(Message::Open), None);
        }
    }

    #[test]
    fn the_answer_to_a_listing_that_was_read_again_is_ignored() {
        let (mut databases, first) = Databases::open(
            ProjectId::from("latestbit"),
            database("orders"),
            FilterHistory::default(),
        );
        let first = request_of(Some(first));
        let second = request_of(databases.update(Message::Reload));

        databases.update(Message::DatabasesListed {
            request: first,
            outcome: Ok(listing(&["stale"])),
        });
        assert!(databases.is_waiting());
        databases.update(Message::DatabasesListed {
            request: second,
            outcome: Ok(listing(&["orders"])),
        });

        assert!(!databases.is_waiting());
        assert_eq!(shown(&databases), ["orders"]);
    }

    #[test]
    fn typing_after_slash_narrows_the_list_to_the_ids_that_contain_it_in_either_case() {
        let mut databases = listed(
            "(default)",
            &["(default)", "Orders-eu", "orders-us", "stock"],
        );

        databases.update(Message::EditFilter);
        for letter in "ORD".chars() {
            databases.update(Message::Edit(LineEdit::Insert(letter)));
        }

        assert_eq!(databases.mode(), Mode::Narrowing);
        assert_eq!(shown(&databases), ["Orders-eu", "orders-us"]);
        assert_eq!(databases.total(), 4);
    }

    #[test]
    fn the_cursor_stays_on_its_database_while_the_list_narrows() {
        let mut databases = listed("stock", &["(default)", "orders", "stock"]);

        databases.update(Message::EditFilter);
        databases.update(Message::Edit(LineEdit::Insert('o')));

        assert_eq!(shown(&databases), ["orders", "stock"]);
        assert_eq!(databases.selected(), 1, "still on stock");
        databases.update(Message::Edit(LineEdit::Insert('r')));
        assert_eq!(shown(&databases), ["orders"]);
        assert_eq!(databases.selected(), 0, "stock left, so the first match");
    }

    #[test]
    fn back_drops_the_narrowing_and_otherwise_stays_on_the_top_level() {
        let mut databases = listed("orders", &["(default)", "orders"]);
        databases.update(Message::EditFilter);
        databases.update(Message::Edit(LineEdit::Insert('o')));
        databases.update(Message::RunFilter);

        assert_eq!(databases.update(Message::Back), None);
        assert!(databases.narrowing().is_none());
        assert_eq!(databases.selected(), 1);
        assert_eq!(databases.update(Message::Back), None);
        assert_eq!(databases.update(Message::Collapse), None);
    }

    #[test]
    fn a_database_that_could_not_be_opened_keeps_the_list_and_opens_again() {
        let mut databases = listed("(default)", &["(default)", "orders"]);
        databases.update(Message::Move(Movement::Down(1)));
        let (request, _) = opened(databases.update(Message::Open));

        databases.update(Message::DatabaseNotOpened {
            request,
            error: firestore_error("No credentials"),
        });

        assert!(matches!(databases.opening(), Opening::Failed(_)));
        assert!(!databases.is_waiting());
        let (again, chosen) = opened(databases.update(Message::Open));
        assert_ne!(again, request);
        assert_eq!(chosen, database("orders"));
    }

    #[test]
    fn the_answer_for_a_database_no_longer_waited_for_is_ignored() {
        let mut databases = listed("(default)", &["(default)", "orders"]);
        let (request, _) = opened(databases.update(Message::Open));
        databases.update(Message::Interrupt);

        databases.update(Message::DatabaseNotOpened {
            request,
            error: firestore_error("No credentials"),
        });

        assert!(matches!(databases.opening(), Opening::Idle));
    }

    #[test]
    fn ctrl_c_stops_waiting_then_closes_the_narrowing_and_then_quits() {
        let mut databases = listed("(default)", &["(default)", "orders"]);
        databases.update(Message::Open);
        assert_eq!(databases.update(Message::Interrupt), Some(Effect::Cancel));
        assert!(!databases.is_waiting());

        databases.update(Message::EditFilter);
        assert_eq!(databases.update(Message::Interrupt), None);
        assert_eq!(databases.mode(), Mode::Panes);
        assert_eq!(databases.update(Message::Interrupt), Some(Effect::Quit));
    }

    #[test]
    fn a_reload_reads_the_list_again_and_keeps_the_cursor_on_its_database() {
        let mut databases = listed("(default)", &["(default)", "orders", "stock"]);
        databases.update(Message::Move(Movement::Last));
        let request = request_of(databases.update(Message::Reload));

        databases.update(Message::DatabasesListed {
            request,
            outcome: Ok(listing(&["(default)", "orders", "stock"])),
        });

        assert_eq!(databases.selected(), 2);
    }

    #[test]
    fn q_quits() {
        let mut databases = listed("(default)", &["(default)"]);

        assert_eq!(databases.update(Message::Quit), Some(Effect::Quit));
    }
}
