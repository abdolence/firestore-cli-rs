//! The list of the root collections of the database, the level above the browser of a
//! collection.

use super::editor::FilterHistory;
use super::state::{Effect, Message, RequestId};
use super::tree::Listing;
use crate::describe::CollectionPath;
use crate::errors::FsqResult;
use firestore::FirestoreCollectionId;

/// The root collections of the database, listed once, with a cursor on one of them. It holds the
/// filter history while no browser does.
#[derive(Debug, Default)]
pub struct Collections {
    listing: Listing,
    selected: usize,
    last_request: RequestId,
    documents_path: String,
    /// The filters of the browsers opened from this list, for the next one to recall. A browser
    /// holds them while it is open.
    history: FilterHistory,
}

impl Collections {
    /// A collections of the collections under `documents_path`, and the listing that reads them.
    pub fn open(documents_path: &str, history: FilterHistory) -> (Self, Effect) {
        let request = RequestId::default().following();
        let collections = Self {
            listing: Listing::Pending(request),
            selected: 0,
            last_request: request,
            documents_path: documents_path.to_string(),
            history,
        };
        (collections, Effect::ListRootCollections { request })
    }

    pub fn update(&mut self, message: Message) -> Option<Effect> {
        match message {
            Message::Move(movement) => {
                self.selected = movement.applied_to(self.selected, self.collection_ids().len());
            }
            Message::Expand | Message::Open => return self.open_selected(),
            Message::Reload => {
                self.last_request = self.last_request.following();
                self.listing = Listing::Pending(self.last_request);
                return Some(Effect::ListRootCollections {
                    request: self.last_request,
                });
            }
            Message::SubcollectionsListed { request, outcome } => self.listed(request, outcome),
            Message::Interrupt => return self.interrupt(),
            Message::Quit => return Some(Effect::Quit),
            _ => {}
        }
        None
    }

    fn open_selected(&self) -> Option<Effect> {
        let collection_id = self.collection_ids().get(self.selected)?;
        Some(Effect::OpenCollection(CollectionPath::from(
            collection_id.clone(),
        )))
    }

    /// Keeps the outcome of the listing `request`, unless the list stopped waiting for it, and
    /// keeps the cursor inside the collections.
    fn listed(&mut self, request: RequestId, outcome: FsqResult<Vec<FirestoreCollectionId>>) {
        if !matches!(self.listing, Listing::Pending(pending) if pending == request) {
            return;
        }
        self.listing = match outcome {
            Ok(collection_ids) => Listing::Listed(collection_ids),
            Err(error) => Listing::Failed(error),
        };
        self.selected = self
            .selected
            .min(self.collection_ids().len().saturating_sub(1));
    }

    /// Ctrl-C stops waiting for the listing, and quits when none is pending.
    fn interrupt(&mut self) -> Option<Effect> {
        if self.is_waiting() {
            self.listing = Listing::NotListed;
            return Some(Effect::Cancel);
        }
        Some(Effect::Quit)
    }

    /// The collections listed, none while the listing is pending, failed or stopped.
    pub fn collection_ids(&self) -> &[FirestoreCollectionId] {
        match &self.listing {
            Listing::Listed(collection_ids) => collection_ids,
            Listing::NotListed | Listing::Pending(_) | Listing::Failed(_) => &[],
        }
    }

    pub fn listing(&self) -> &Listing {
        &self.listing
    }

    pub fn selected(&self) -> usize {
        self.selected
    }

    pub fn is_waiting(&self) -> bool {
        matches!(self.listing, Listing::Pending(_))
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
    use crate::browse::fixtures::firestore_error;
    use crate::browse::state::Movement;
    use crate::describe::CollectionPath;
    use crate::render::fixtures::DOCUMENTS_PATH;

    fn collection(path: &str) -> CollectionPath {
        path.parse().expect("a collection path")
    }

    /// A collections that has listed `ids`.
    fn listed(ids: &[&str]) -> Collections {
        let (mut collections, effect) = Collections::open(DOCUMENTS_PATH, FilterHistory::default());
        let Effect::ListRootCollections { request } = effect else {
            panic!("no listing: {effect:?}")
        };
        collections.update(Message::SubcollectionsListed {
            request,
            outcome: Ok(ids
                .iter()
                .map(|id| id.parse().expect("a collection ID"))
                .collect()),
        });
        collections
    }

    fn request_of(effect: Option<Effect>) -> RequestId {
        match effect {
            Some(Effect::ListRootCollections { request }) => request,
            other => panic!("no listing: {other:?}"),
        }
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
    fn the_cursor_stays_inside_the_list() {
        let mut collections = listed(&["authors", "books"]);

        collections.update(Message::Move(Movement::Down(5)));
        assert_eq!(collections.selected(), 1);
        collections.update(Message::Move(Movement::Up(5)));
        assert_eq!(collections.selected(), 0);
        collections.update(Message::Move(Movement::Last));
        assert_eq!(collections.selected(), 1);
    }

    #[test]
    fn nothing_opens_while_the_list_is_pending_empty_or_failed() {
        let (mut pending, _) = Collections::open(DOCUMENTS_PATH, FilterHistory::default());
        let mut empty = listed(&[]);
        let mut failed = listed(&["books"]);
        let reloaded = request_of(failed.update(Message::Reload));
        failed.update(Message::SubcollectionsListed {
            request: reloaded,
            outcome: Err(firestore_error("Missing or insufficient permissions")),
        });

        for collections in [&mut pending, &mut empty, &mut failed] {
            assert_eq!(collections.update(Message::Open), None);
        }
    }

    #[test]
    fn the_answer_to_a_listing_that_was_read_again_is_ignored() {
        let (mut collections, first) = Collections::open(DOCUMENTS_PATH, FilterHistory::default());
        let first = request_of(Some(first));
        let second = request_of(collections.update(Message::Reload));

        collections.update(Message::SubcollectionsListed {
            request: first,
            outcome: Ok(vec!["stale".parse().expect("a collection ID")]),
        });
        assert!(collections.is_waiting());
        collections.update(Message::SubcollectionsListed {
            request: second,
            outcome: Ok(vec!["books".parse().expect("a collection ID")]),
        });

        assert!(!collections.is_waiting());
        assert_eq!(
            collections.update(Message::Open),
            Some(Effect::OpenCollection(collection("books")))
        );
    }

    #[test]
    fn a_failed_listing_is_read_again_with_r() {
        let (mut collections, first) = Collections::open(DOCUMENTS_PATH, FilterHistory::default());
        let first = request_of(Some(first));
        collections.update(Message::SubcollectionsListed {
            request: first,
            outcome: Err(firestore_error("The database is not reachable from here")),
        });

        let second = request_of(collections.update(Message::Reload));

        assert_ne!(first, second);
        assert!(collections.is_waiting());
    }

    #[test]
    fn ctrl_c_stops_waiting_for_the_listing_and_then_quits() {
        let (mut collections, _) = Collections::open(DOCUMENTS_PATH, FilterHistory::default());

        assert_eq!(collections.update(Message::Interrupt), Some(Effect::Cancel));
        assert!(!collections.is_waiting());
        assert_eq!(collections.update(Message::Interrupt), Some(Effect::Quit));
    }

    #[test]
    fn q_quits() {
        let mut collections = listed(&["books"]);

        assert_eq!(collections.update(Message::Quit), Some(Effect::Quit));
    }
}
