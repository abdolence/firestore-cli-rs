//! The list of the databases of the project, the level above the list of collections.

use super::editor::FilterHistory;
use super::list::{ListPopup, Named, NarrowedList, Reading};
use super::state::{Effect, Message, Mode, RequestId};
use crate::connection::{DatabaseId, ProjectId};
use crate::databases::DatabaseRow;
use crate::errors::FsqError;

impl Named for DatabaseRow {
    fn name(&self) -> &str {
        self.id.as_str()
    }
}

#[derive(Debug)]
pub enum Opening {
    Idle,
    /// Making the client of the database, for the call `request`.
    Connecting {
        request: RequestId,
    },
    Failed(FsqError),
}

/// The databases of the project, with a cursor on one of them. The database the browser is on is
/// the row the list comes from, so that the list holds it when the listing fails. It holds the
/// filter history while no browser does.
#[derive(Debug)]
pub struct Databases {
    project: ProjectId,
    list: NarrowedList<DatabaseRow>,
    opening: Opening,
    /// The locations Firestore could not list databases from, as the last listing reported them.
    unreachable: Vec<String>,
    history: FilterHistory,
}

impl Databases {
    pub fn open(project: ProjectId, current: DatabaseId, history: FilterHistory) -> (Self, Effect) {
        let (list, request) = NarrowedList::open(Some(DatabaseRow::from(current)));
        let databases = Self {
            project,
            list,
            opening: Opening::Idle,
            unreachable: Vec::new(),
            history,
        };
        (databases, Effect::ListDatabases { request })
    }

    /// A list of the databases of `project`, for a browser whose database could not be opened,
    /// and the listing that reads them.
    pub fn missing(project: ProjectId, error: FsqError, history: FilterHistory) -> (Self, Effect) {
        let (list, request) = NarrowedList::open(None);
        let databases = Self {
            project,
            list,
            opening: Opening::Failed(error),
            unreachable: Vec::new(),
            history,
        };
        (databases, Effect::ListDatabases { request })
    }

    pub fn list(&self) -> &NarrowedList<DatabaseRow> {
        &self.list
    }

    pub fn mode(&self) -> Mode {
        self.list.mode()
    }

    pub fn update(&mut self, message: Message) -> Option<Effect> {
        match message {
            Message::Expand | Message::Open => return self.open_selected(),
            Message::Back => self.list.clear_narrowing(),
            Message::Reload if !self.is_connecting() => {
                self.opening = Opening::Idle;
                let request = self.list.reload();
                return Some(Effect::ListDatabases { request });
            }
            Message::DatabasesListed { request, outcome } if self.list.awaits(request) => {
                if let Ok(listing) = &outcome {
                    self.unreachable = listing.unreachable().to_vec();
                }
                let kept = self.list.left();
                let rows = outcome.map(|listing| listing.rows_including(kept));
                self.list.listed(request, rows);
            }
            Message::DatabaseNotOpened { request, error } if self.awaits_client(request) => {
                self.opening = Opening::Failed(error);
            }
            Message::ShowError if !self.errors().is_empty() => self.list.show(ListPopup::Error),
            Message::Interrupt => {
                let connecting = self.is_connecting();
                if connecting {
                    self.opening = Opening::Idle;
                }
                return self.list.interrupt(connecting);
            }
            other => return self.list.update(other),
        }
        None
    }

    /// Asks to open the database under the cursor, unless one is being opened already.
    fn open_selected(&mut self) -> Option<Effect> {
        if self.is_connecting() {
            return None;
        }
        let database = self.list.selected_row()?.id.clone();
        let request = self.list.next_request();
        self.opening = Opening::Connecting { request };
        Some(Effect::OpenDatabase { request, database })
    }

    /// The locations Firestore could not list databases from, none unless the listing arrived.
    pub fn unreachable(&self) -> &[String] {
        match self.list.reading() {
            Reading::Read => &self.unreachable,
            Reading::Stopped | Reading::Pending(_) | Reading::Failed(_) => &[],
        }
    }

    /// What failed: the listing, then the opening.
    pub fn errors(&self) -> Vec<&FsqError> {
        let opening = match &self.opening {
            Opening::Failed(error) => Some(error),
            Opening::Idle | Opening::Connecting { .. } => None,
        };
        self.list.error().into_iter().chain(opening).collect()
    }

    pub fn opening(&self) -> &Opening {
        &self.opening
    }

    pub fn project(&self) -> &ProjectId {
        &self.project
    }

    pub fn current(&self) -> Option<&DatabaseId> {
        self.list.left().map(|row| &row.id)
    }

    pub fn is_waiting(&self) -> bool {
        self.list.is_waiting() || self.is_connecting()
    }

    fn is_connecting(&self) -> bool {
        matches!(self.opening, Opening::Connecting { .. })
    }

    pub fn awaits_client(&self, request: RequestId) -> bool {
        matches!(&self.opening, Opening::Connecting { request: connecting } if *connecting == request)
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
    use crate::browse::fixtures::firestore_error;
    use crate::browse::state::Movement;
    use crate::databases::DatabaseListing;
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

    fn request_of(effect: Effect) -> RequestId {
        match effect {
            Effect::ListDatabases { request } => request,
            other => panic!("no listing: {other:?}"),
        }
    }

    fn opened(effect: Option<Effect>) -> (RequestId, DatabaseId) {
        match effect {
            Some(Effect::OpenDatabase { request, database }) => (request, database),
            other => panic!("no database opened: {other:?}"),
        }
    }

    fn opening(current: &str) -> (Databases, RequestId) {
        let (databases, effect) = Databases::open(
            ProjectId::from("latestbit"),
            database(current),
            FilterHistory::default(),
        );
        (databases, request_of(effect))
    }

    fn listed(current: &str, ids: &[&str]) -> Databases {
        let (mut databases, request) = opening(current);
        databases.update(Message::DatabasesListed {
            request,
            outcome: Ok(listing(ids)),
        });
        databases
    }

    fn listed_for_missing(ids: &[&str]) -> Databases {
        let (mut databases, effect) = Databases::missing(
            ProjectId::from("latestbit"),
            firestore_error("The database no-such-database does not exist"),
            FilterHistory::default(),
        );
        databases.update(Message::DatabasesListed {
            request: request_of(effect),
            outcome: Ok(listing(ids)),
        });
        databases
    }

    fn shown(databases: &Databases) -> Vec<String> {
        databases
            .list()
            .shown()
            .iter()
            .map(|row| row.id.to_string())
            .collect()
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
    fn the_cursor_starts_on_the_current_database() {
        assert_eq!(
            listed("orders", &["(default)", "orders", "stock"])
                .list()
                .selected(),
            1
        );
    }

    #[test]
    fn a_listing_that_failed_leaves_the_current_database_as_the_only_row_and_it_opens() {
        let (mut databases, request) = opening("orders");
        databases.update(Message::DatabasesListed {
            request,
            outcome: Err(firestore_error("Missing datastore.databases.list")),
        });

        assert!(matches!(databases.list().reading(), Reading::Failed(_)));
        assert_eq!(shown(&databases), ["orders"]);
        let (_, chosen) = opened(databases.update(Message::Open));
        assert_eq!(chosen, database("orders"));
    }

    #[test]
    fn nothing_opens_while_the_listing_is_pending_or_empty() {
        let (mut pending, _) = opening("orders");
        let mut empty = listed_for_missing(&[]);

        for databases in [&mut pending, &mut empty] {
            assert_eq!(databases.update(Message::Open), None);
        }
    }

    #[test]
    fn the_listing_that_arrives_is_the_one_asked_for_last() {
        let (mut databases, first) = opening("orders");
        let second = request_of(databases.update(Message::Reload).expect("a listing"));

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
    fn back_and_left_go_nowhere_from_the_top_level() {
        let mut databases = listed("orders", &["(default)", "orders"]);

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
    fn ctrl_c_stops_an_opening_and_then_quits() {
        let mut databases = listed("(default)", &["(default)", "orders"]);
        databases.update(Message::Open);

        assert_eq!(databases.update(Message::Interrupt), Some(Effect::Cancel));
        assert!(!databases.is_waiting());
        assert_eq!(databases.update(Message::Interrupt), Some(Effect::Quit));
    }

    #[test]
    fn a_listing_stopped_before_it_answered_leaves_the_current_database_to_go_back_to() {
        let (mut databases, _) = opening("orders");

        assert_eq!(databases.update(Message::Interrupt), Some(Effect::Cancel));

        assert_eq!(shown(&databases), ["orders"]);
        let (_, chosen) = opened(databases.update(Message::Open));
        assert_eq!(chosen, database("orders"));
    }

    #[test]
    fn a_listing_without_the_current_database_still_holds_it_in_the_order_of_the_ids() {
        let databases = listed("middle", &["(default)", "orders"]);

        assert_eq!(shown(&databases), ["(default)", "middle", "orders"]);
        assert_eq!(databases.list().selected(), 1);
    }

    #[test]
    fn a_reload_clears_the_error_of_an_opening_that_failed() {
        let mut databases = listed("(default)", &["(default)", "orders"]);
        let (request, _) = opened(databases.update(Message::Open));
        databases.update(Message::DatabaseNotOpened {
            request,
            error: firestore_error("No credentials"),
        });

        databases.update(Message::Reload);

        assert!(matches!(databases.opening(), Opening::Idle));
    }

    #[test]
    fn a_database_that_does_not_exist_leaves_its_error_and_no_current_row() {
        let mut databases = listed_for_missing(&["(default)", "orders"]);

        assert!(matches!(databases.opening(), Opening::Failed(_)));
        assert_eq!(databases.current(), None);
        assert_eq!(shown(&databases), ["(default)", "orders"]);
        assert_eq!(databases.list().selected(), 0);
        let (_, chosen) = opened(databases.update(Message::Open));
        assert_eq!(chosen, database("(default)"));
    }

    #[test]
    fn ctrl_c_that_stops_the_listing_or_closes_the_popup_leaves_a_failed_opening() {
        let (mut databases, _) = Databases::missing(
            ProjectId::from("latestbit"),
            firestore_error("The database no-such-database does not exist"),
            FilterHistory::default(),
        );
        assert_eq!(databases.update(Message::Interrupt), Some(Effect::Cancel));
        assert!(matches!(databases.opening(), Opening::Failed(_)));

        databases.update(Message::ShowError);
        assert_eq!(databases.mode(), Mode::Popup);
        assert_eq!(databases.update(Message::Interrupt), None);

        assert_eq!(databases.mode(), Mode::Panes);
        assert!(matches!(databases.opening(), Opening::Failed(_)));
    }

    #[test]
    fn ctrl_g_shows_the_error_of_a_failed_listing_or_opening_and_does_nothing_without_one() {
        let mut databases = listed("(default)", &["(default)", "orders"]);
        databases.update(Message::ShowError);
        assert_eq!(databases.mode(), Mode::Panes);

        let (request, _) = opened(databases.update(Message::Open));
        databases.update(Message::DatabaseNotOpened {
            request,
            error: firestore_error("No credentials"),
        });
        databases.update(Message::ShowError);

        assert_eq!(databases.mode(), Mode::Popup);
    }
}
