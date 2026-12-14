//! The list of the root collections of the database, the level above the browser of a
//! collection.

use super::editor::FilterHistory;
use super::list::{ListPopup, Named, NarrowedList};
use super::state::{Effect, Message, Mode};
use crate::describe::CollectionPath;
use firestore::FirestoreCollectionId;

impl Named for FirestoreCollectionId {
    fn name(&self) -> &str {
        self.as_ref()
    }
}

/// The root collections of the database, with a cursor on one of them. It holds the filter
/// history while no browser does.
#[derive(Debug, Default)]
pub struct Collections {
    list: NarrowedList<FirestoreCollectionId>,
    documents_path: String,
    /// The filters of the browsers opened from this list, for the next one to recall. A browser
    /// holds them while it is open.
    history: FilterHistory,
}

impl Collections {
    /// A list of the collections under `documents_path`, and the listing that reads them.
    pub fn open(documents_path: &str, history: FilterHistory) -> (Self, Effect) {
        let (list, request) = NarrowedList::open(None);
        let collections = Self {
            list,
            documents_path: documents_path.to_string(),
            history,
        };
        (collections, Effect::ListRootCollections { request })
    }

    /// This list, coming from `collection_id`.
    pub fn coming_from(mut self, collection_id: FirestoreCollectionId) -> Self {
        self.list = self.list.coming_from(collection_id);
        self
    }

    pub fn list(&self) -> &NarrowedList<FirestoreCollectionId> {
        &self.list
    }

    pub fn mode(&self) -> Mode {
        self.list.mode()
    }

    pub fn update(&mut self, message: Message) -> Option<Effect> {
        match message {
            Message::Expand | Message::Open => return self.open_selected(),
            Message::Back if self.list.narrowing().is_some() => self.list.clear_narrowing(),
            Message::Back | Message::Collapse => return Some(Effect::BackToDatabases),
            Message::Reload => {
                let request = self.list.reload();
                return Some(Effect::ListRootCollections { request });
            }
            Message::CollectionsListed { request, outcome } => self.list.listed(request, outcome),
            Message::ShowError if self.list.error().is_some() => self.list.show(ListPopup::Error),
            other => return self.list.update(other),
        }
        None
    }

    fn open_selected(&self) -> Option<Effect> {
        let collection_id = self.list.selected_row()?;
        Some(Effect::OpenCollection(CollectionPath::from(
            collection_id.clone(),
        )))
    }

    pub fn is_waiting(&self) -> bool {
        self.list.is_waiting()
    }

    pub fn documents_path(&self) -> &str {
        &self.documents_path
    }

    pub fn take_history(&mut self) -> FilterHistory {
        std::mem::take(&mut self.history)
    }

    /// This list, with the filters of the browser that was closed to return to it.
    pub fn recalling(mut self, history: FilterHistory) -> Self {
        self.history = history;
        self
    }

    pub fn into_history(self) -> FilterHistory {
        self.history
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browse::editor::LineEdit;
    use crate::browse::fixtures::firestore_error;
    use crate::browse::state::{Movement, RequestId};
    use crate::render::fixtures::DOCUMENTS_PATH;

    fn collection(path: &str) -> CollectionPath {
        path.parse().expect("a collection path")
    }

    fn collection_ids(ids: &[&str]) -> Vec<FirestoreCollectionId> {
        ids.iter()
            .map(|id| id.parse().expect("a collection ID"))
            .collect()
    }

    fn request_of(effect: Effect) -> RequestId {
        match effect {
            Effect::ListRootCollections { request } => request,
            other => panic!("no listing: {other:?}"),
        }
    }

    /// A list that has listed `ids`.
    fn listed(ids: &[&str]) -> Collections {
        let (mut collections, effect) = Collections::open(DOCUMENTS_PATH, FilterHistory::default());
        collections.update(Message::CollectionsListed {
            request: request_of(effect),
            outcome: Ok(collection_ids(ids)),
        });
        collections
    }

    #[test]
    fn enter_and_right_open_the_collection_under_the_cursor() {
        for open in [Message::Open, Message::Expand] {
            let mut collections = listed(&["authors", "books", "orders"]);
            collections.update(Message::Move(Movement::Down(1)));

            assert_eq!(
                collections.update(open),
                Some(Effect::OpenCollection(collection("books")))
            );
        }
    }

    #[test]
    fn nothing_opens_while_the_list_is_pending_empty_failed_or_narrowed_to_nothing() {
        let (mut pending, _) = Collections::open(DOCUMENTS_PATH, FilterHistory::default());
        let mut empty = listed(&[]);
        let (mut failed, effect) = Collections::open(DOCUMENTS_PATH, FilterHistory::default());
        failed.update(Message::CollectionsListed {
            request: request_of(effect),
            outcome: Err(firestore_error("Missing or insufficient permissions")),
        });
        let mut narrowed = listed(&["authors", "books"]);
        narrowed.update(Message::EditFilter);
        narrowed.update(Message::Edit(LineEdit::Insert('z')));
        narrowed.update(Message::RunFilter);

        for collections in [&mut pending, &mut empty, &mut failed, &mut narrowed] {
            assert_eq!(collections.update(Message::Open), None);
        }
    }

    #[test]
    fn left_goes_up_to_the_databases_and_so_does_esc_once_no_narrowing_is_left_to_clear() {
        let mut collections = listed(&["authors", "books"]);
        assert_eq!(
            collections.update(Message::Collapse),
            Some(Effect::BackToDatabases)
        );

        collections.update(Message::EditFilter);
        collections.update(Message::Edit(LineEdit::Insert('b')));
        assert_eq!(collections.update(Message::Back), None);
        assert!(collections.list().narrowing().is_none());
        assert_eq!(
            collections.update(Message::Back),
            Some(Effect::BackToDatabases)
        );
    }

    #[test]
    fn a_reload_lists_the_root_collections_again() {
        let mut collections = listed(&["books"]);

        let request = request_of(collections.update(Message::Reload).expect("a listing"));

        assert!(collections.is_waiting());
        assert!(collections.list().awaits(request));
    }

    #[test]
    fn a_listing_that_failed_leaves_the_collection_left_as_the_only_row_and_it_opens() {
        let (collections, effect) = Collections::open(DOCUMENTS_PATH, FilterHistory::default());
        let mut collections = collections.coming_from("books".parse().expect("a collection ID"));
        collections.update(Message::CollectionsListed {
            request: request_of(effect),
            outcome: Err(firestore_error("Missing or insufficient permissions")),
        });

        assert_eq!(
            collections.update(Message::Open),
            Some(Effect::OpenCollection(collection("books")))
        );
    }

    #[test]
    fn ctrl_g_shows_the_error_of_a_failed_listing_and_does_nothing_without_one() {
        let mut collections = listed(&["books"]);
        collections.update(Message::ShowError);
        assert_eq!(collections.mode(), Mode::Panes);

        let request = request_of(collections.update(Message::Reload).expect("a listing"));
        collections.update(Message::CollectionsListed {
            request,
            outcome: Err(firestore_error("Missing or insufficient permissions")),
        });
        collections.update(Message::ShowError);

        assert_eq!(collections.mode(), Mode::Popup);
    }
}
