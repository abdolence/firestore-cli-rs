//! The list of the databases of the project, the level above the list of collections.

use super::list::{ListPopup, Named, NarrowedList, Reading};
use super::state::{Effect, Message, Mode};
use super::BrowseTarget;
use crate::connection::{DatabaseId, ProjectId};
use crate::databases::DatabaseRow;
use crate::errors::FsqError;
use std::time::Instant;

impl Named for DatabaseRow {
    fn name(&self) -> &str {
        self.id.as_str()
    }
}

#[derive(Debug)]
pub enum Opening {
    Idle,
    /// Making the client of the database.
    Connecting {
        since: Instant,
    },
    Failed(FsqError),
}

/// The databases of the project, with a cursor on one of them. The database the browser is on is
/// the row the list comes from, so that the list holds it when the listing fails.
#[derive(Debug)]
pub struct Databases {
    project: ProjectId,
    list: NarrowedList<DatabaseRow>,
    opening: Opening,
    /// The locations Firestore could not list databases from, as the last listing reported them.
    unreachable: Vec<String>,
    /// What the browser was asked to open, which opens on the database chosen from here.
    target: BrowseTarget,
}

impl Databases {
    pub fn open(project: ProjectId, current: DatabaseId) -> (Self, Effect) {
        let databases = Self {
            project,
            list: NarrowedList::open(Some(DatabaseRow::from(current))),
            opening: Opening::Idle,
            unreachable: Vec::new(),
            target: BrowseTarget::default(),
        };
        (databases, Effect::ListDatabases)
    }

    /// A list of the databases of `project`, for a browser whose database could not be opened,
    /// and the listing that reads them. The database chosen from it opens `target`.
    pub fn missing(project: ProjectId, error: FsqError, target: BrowseTarget) -> (Self, Effect) {
        let databases = Self {
            project,
            list: NarrowedList::open(None),
            opening: Opening::Failed(error),
            unreachable: Vec::new(),
            target,
        };
        (databases, Effect::ListDatabases)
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
                self.list.reload();
                return Some(Effect::ListDatabases);
            }
            Message::DatabasesListed { outcome } if self.list.is_waiting() => {
                if let Ok(listing) = &outcome {
                    self.unreachable = listing.unreachable().to_vec();
                }
                let kept = self.list.came_from();
                let rows = outcome.map(|listing| listing.rows_including(kept));
                self.list.listed(rows);
            }
            Message::DatabaseNotOpened { error } if self.is_connecting() => {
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
        self.opening = Opening::Connecting {
            since: Instant::now(),
        };
        Some(Effect::OpenDatabase { database })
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

    pub fn target(&self) -> &BrowseTarget {
        &self.target
    }

    pub fn project(&self) -> &ProjectId {
        &self.project
    }

    pub fn current(&self) -> Option<&DatabaseId> {
        self.list.came_from().map(|row| &row.id)
    }

    pub fn is_waiting(&self) -> bool {
        self.list.is_waiting() || self.is_connecting()
    }

    /// Whether the client of the database chosen is being made.
    pub fn is_connecting(&self) -> bool {
        matches!(self.opening, Opening::Connecting { .. })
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

    fn opened(effect: Option<Effect>) -> DatabaseId {
        match effect {
            Some(Effect::OpenDatabase { database }) => database,
            other => panic!("no database opened: {other:?}"),
        }
    }

    fn opening(current: &str) -> Databases {
        let (databases, _) = Databases::open(ProjectId::from("latestbit"), database(current));
        databases
    }

    fn listed(current: &str, ids: &[&str]) -> Databases {
        let mut databases = opening(current);
        databases.update(Message::DatabasesListed {
            outcome: Ok(listing(ids)),
        });
        databases
    }

    fn listed_for_missing(ids: &[&str]) -> Databases {
        let (mut databases, _) = Databases::missing(
            ProjectId::from("latestbit"),
            firestore_error("The database no-such-database does not exist"),
            BrowseTarget::default(),
        );
        databases.update(Message::DatabasesListed {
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

            let chosen = opened(databases.update(open));

            assert_eq!(chosen, database("orders"));
            assert!(databases.is_waiting());
        }
    }

    #[test]
    fn nothing_opens_while_the_listing_is_pending_or_empty() {
        let mut pending = opening("orders");
        let mut empty = listed_for_missing(&[]);

        for databases in [&mut pending, &mut empty] {
            assert_eq!(databases.update(Message::Open), None);
        }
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
        opened(databases.update(Message::Open));

        databases.update(Message::DatabaseNotOpened {
            error: firestore_error("No credentials"),
        });

        assert!(matches!(databases.opening(), Opening::Failed(_)));
        assert!(!databases.is_waiting());
        let chosen = opened(databases.update(Message::Open));
        assert_eq!(chosen, database("orders"));
    }

    #[test]
    fn the_answer_for_a_database_no_longer_waited_for_is_ignored() {
        let mut databases = listed("(default)", &["(default)", "orders"]);
        opened(databases.update(Message::Open));
        databases.update(Message::Interrupt);

        databases.update(Message::DatabaseNotOpened {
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
    fn a_listing_without_the_current_database_still_holds_it_in_the_order_of_the_ids() {
        let databases = listed("middle", &["(default)", "orders"]);

        assert_eq!(shown(&databases), ["(default)", "middle", "orders"]);
        assert_eq!(databases.list().selected(), 1);
    }

    #[test]
    fn a_reload_clears_the_error_of_an_opening_that_failed() {
        let mut databases = listed("(default)", &["(default)", "orders"]);
        opened(databases.update(Message::Open));
        databases.update(Message::DatabaseNotOpened {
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
        let chosen = opened(databases.update(Message::Open));
        assert_eq!(chosen, database("(default)"));
    }

    #[test]
    fn ctrl_c_that_stops_the_listing_or_closes_the_popup_leaves_a_failed_opening() {
        let (mut databases, _) = Databases::missing(
            ProjectId::from("latestbit"),
            firestore_error("The database no-such-database does not exist"),
            BrowseTarget::default(),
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

        opened(databases.update(Message::Open));
        databases.update(Message::DatabaseNotOpened {
            error: firestore_error("No credentials"),
        });
        databases.update(Message::ShowError);

        assert_eq!(databases.mode(), Mode::Popup);
    }
}
