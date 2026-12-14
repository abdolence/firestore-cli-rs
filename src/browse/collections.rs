//! The list of the root collections of the database, the level above the browser of a
//! collection.

use super::editor::FilterHistory;
use super::narrowing::Narrowing;
use super::state::{Effect, Message, Mode, RequestId};
use super::tree::Listing;
use crate::describe::CollectionPath;
use crate::errors::FsqResult;
use firestore::FirestoreCollectionId;

/// The root collections of the database, listed once, with a cursor on one of them, narrowed to
/// the names that contain a text when one is typed. It holds the filter history while no browser
/// does.
#[derive(Debug, Default)]
pub struct Collections {
    listing: Listing,
    /// The position of the cursor among the collections [`Self::shown`] returns.
    selected: usize,
    last_request: RequestId,
    documents_path: String,
    /// The filters of the browsers opened from this list, for the next one to recall. A browser
    /// holds them while it is open.
    history: FilterHistory,
    narrowing: Option<Narrowing>,
    /// The collection the cursor goes to when the first listing arrives.
    cursor_on: Option<FirestoreCollectionId>,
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
            narrowing: None,
            cursor_on: None,
        };
        (collections, Effect::ListRootCollections { request })
    }

    /// This list with the cursor on `collection_id` once it is listed, when it is one of them.
    pub fn starting_at(mut self, collection_id: FirestoreCollectionId) -> Self {
        self.cursor_on = Some(collection_id);
        self
    }

    /// The collections the narrowing leaves, all of them while there is none.
    pub fn shown(&self) -> Vec<&FirestoreCollectionId> {
        self.collection_ids()
            .iter()
            .filter(|id| {
                self.narrowing
                    .as_ref()
                    .is_none_or(|narrowing| narrowing.admits(id.as_ref()))
            })
            .collect()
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
            Message::CancelFilter => self.narrow(|narrowing| *narrowing = None),
            Message::Back if self.narrowing.is_some() => self.narrow(|narrowing| *narrowing = None),
            Message::Back | Message::Collapse => return Some(Effect::BackToDatabases),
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
        let collection_id = self.shown().get(self.selected).copied()?;
        Some(Effect::OpenCollection(CollectionPath::from(
            collection_id.clone(),
        )))
    }

    /// Changes the narrowing with `change`, and keeps the cursor on its collection when that is
    /// still shown, else puts it on the first.
    fn narrow(&mut self, change: impl FnOnce(&mut Option<Narrowing>)) {
        let kept = self.shown().get(self.selected).copied().cloned();
        change(&mut self.narrowing);
        self.selected = kept
            .and_then(|kept| self.position_of(&kept))
            .unwrap_or_default();
    }

    fn position_of(&self, collection_id: &FirestoreCollectionId) -> Option<usize> {
        self.shown()
            .iter()
            .position(|shown| *shown == collection_id)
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
        self.selected = self.selected.min(self.shown().len().saturating_sub(1));
        if matches!(self.listing, Listing::Listed(_)) {
            let position = self
                .cursor_on
                .take()
                .and_then(|collection_id| self.position_of(&collection_id));
            self.selected = position.unwrap_or(self.selected);
        }
    }

    /// Ctrl-C stops waiting for the listing, else drops the narrowing being typed, else quits.
    fn interrupt(&mut self) -> Option<Effect> {
        if self.is_waiting() {
            self.listing = Listing::NotListed;
            return Some(Effect::Cancel);
        }
        if self.mode() == Mode::Narrowing {
            self.narrow(|narrowing| *narrowing = None);
            return None;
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
    use crate::browse::editor::LineEdit;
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

    fn narrow(collections: &mut Collections, typed: &str) {
        collections.update(Message::EditFilter);
        for character in typed.chars() {
            collections.update(Message::Edit(LineEdit::Insert(character)));
        }
    }

    fn shown(collections: &Collections) -> Vec<String> {
        collections
            .shown()
            .iter()
            .map(|id| id.to_string())
            .collect()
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
    fn typing_after_slash_narrows_the_list_to_the_names_that_contain_it_in_either_case() {
        let mut collections = listed(&["authors", "Bookshelves", "books", "orders"]);

        narrow(&mut collections, "BOOK");

        assert_eq!(collections.mode(), Mode::Narrowing);
        assert_eq!(shown(&collections), ["Bookshelves", "books"]);
        collections.update(Message::Edit(LineEdit::DeleteToStart));
        assert_eq!(
            shown(&collections),
            ["authors", "Bookshelves", "books", "orders"]
        );
    }

    #[test]
    fn the_cursor_stays_on_its_collection_while_the_list_narrows_and_else_goes_to_the_first() {
        let mut collections = listed(&["authors", "books", "orders", "reviews"]);
        collections.update(Message::Move(Movement::Down(2)));

        narrow(&mut collections, "r");
        assert_eq!(shown(&collections), ["authors", "orders", "reviews"]);
        assert_eq!(collections.selected(), 1, "still on orders");

        collections.update(Message::Edit(LineEdit::Insert('e')));
        assert_eq!(shown(&collections), ["reviews"]);
        assert_eq!(collections.selected(), 0, "orders left, so the first match");
    }

    #[test]
    fn up_and_down_move_through_the_matches_and_enter_keeps_them_for_the_cursor_to_open() {
        let mut collections = listed(&["authors", "books", "orders", "reviews"]);
        narrow(&mut collections, "o");
        collections.update(Message::Move(Movement::Down(1)));

        assert_eq!(collections.update(Message::RunFilter), None);

        assert_eq!(collections.mode(), Mode::Panes);
        assert_eq!(shown(&collections), ["authors", "books", "orders"]);
        assert_eq!(
            collections.update(Message::Open),
            Some(Effect::OpenCollection(collection("books")))
        );
    }

    #[test]
    fn back_drops_the_narrowing_and_leaves_the_cursor_on_the_same_collection() {
        for typing in [true, false] {
            let mut collections = listed(&["authors", "books", "orders"]);
            narrow(&mut collections, "ord");
            if !typing {
                collections.update(Message::RunFilter);
            }

            collections.update(Message::Back);

            assert_eq!(collections.mode(), Mode::Panes);
            assert_eq!(shown(&collections), ["authors", "books", "orders"]);
            assert_eq!(collections.selected(), 2, "typing: {typing}");
        }
    }

    #[test]
    fn slash_again_edits_the_text_that_was_kept_and_an_empty_text_keeps_no_narrowing() {
        let mut collections = listed(&["authors", "books"]);
        narrow(&mut collections, "bo");
        collections.update(Message::RunFilter);

        collections.update(Message::EditFilter);
        collections.update(Message::Edit(LineEdit::Insert('x')));
        assert_eq!(shown(&collections), Vec::<String>::new());
        collections.update(Message::Edit(LineEdit::DeleteToStart));
        collections.update(Message::RunFilter);

        assert!(collections.narrowing().is_none());
        assert_eq!(shown(&collections), ["authors", "books"]);
    }

    #[test]
    fn nothing_opens_while_no_collection_matches() {
        let mut collections = listed(&["authors", "books"]);
        narrow(&mut collections, "zzz");
        collections.update(Message::RunFilter);

        assert_eq!(collections.update(Message::Open), None);
    }

    #[test]
    fn a_paste_narrows_as_typed_text_does() {
        let mut collections = listed(&["authors", "books"]);
        collections.update(Message::EditFilter);

        collections.update(Message::Paste("auth\n".to_string()));

        assert_eq!(shown(&collections), ["authors"]);
    }

    #[test]
    fn the_narrowing_survives_a_listing_read_again_with_the_cursor_inside_the_matches() {
        let mut collections = listed(&["authors", "books", "orders"]);
        narrow(&mut collections, "o");
        collections.update(Message::RunFilter);
        collections.update(Message::Move(Movement::Last));
        let request = request_of(collections.update(Message::Reload));

        collections.update(Message::SubcollectionsListed {
            request,
            outcome: Ok(["authors", "books", "reviews"]
                .iter()
                .map(|id| id.parse().expect("a collection ID"))
                .collect()),
        });

        assert_eq!(shown(&collections), ["authors", "books"]);
        assert_eq!(collections.selected(), 1);
    }

    #[test]
    fn ctrl_c_closes_the_editor_of_the_narrowing_before_it_quits() {
        let mut collections = listed(&["authors", "books"]);
        narrow(&mut collections, "bo");

        assert_eq!(collections.update(Message::Interrupt), None);
        assert_eq!(collections.mode(), Mode::Panes);
        assert_eq!(shown(&collections), ["authors", "books"]);
        assert_eq!(collections.update(Message::Interrupt), Some(Effect::Quit));
    }

    #[test]
    fn the_cursor_goes_to_the_collection_asked_for_once_it_is_listed() {
        let (collections, effect) = Collections::open(DOCUMENTS_PATH, FilterHistory::default());
        let mut collections = collections.starting_at("orders".parse().expect("a collection ID"));
        let request = request_of(Some(effect));

        collections.update(Message::SubcollectionsListed {
            request,
            outcome: Ok(["authors", "books", "orders"]
                .iter()
                .map(|id| id.parse().expect("a collection ID"))
                .collect()),
        });

        assert_eq!(collections.selected(), 2);
    }

    #[test]
    fn the_cursor_stays_on_the_first_when_the_collection_asked_for_is_not_listed() {
        let (collections, effect) = Collections::open(DOCUMENTS_PATH, FilterHistory::default());
        let mut collections = collections.starting_at("empty".parse().expect("a collection ID"));
        let request = request_of(Some(effect));

        collections.update(Message::SubcollectionsListed {
            request,
            outcome: Ok(["authors", "books"]
                .iter()
                .map(|id| id.parse().expect("a collection ID"))
                .collect()),
        });

        assert_eq!(collections.selected(), 0);
    }

    #[test]
    fn a_listing_that_failed_first_still_puts_the_cursor_on_the_collection_asked_for() {
        let (collections, effect) = Collections::open(DOCUMENTS_PATH, FilterHistory::default());
        let mut collections = collections.starting_at("books".parse().expect("a collection ID"));
        collections.update(Message::SubcollectionsListed {
            request: request_of(Some(effect)),
            outcome: Err(firestore_error("Missing or insufficient permissions")),
        });
        let request = request_of(collections.update(Message::Reload));

        collections.update(Message::SubcollectionsListed {
            request,
            outcome: Ok(["authors", "books"]
                .iter()
                .map(|id| id.parse().expect("a collection ID"))
                .collect()),
        });

        assert_eq!(collections.selected(), 1);
    }

    #[test]
    fn left_goes_up_to_the_databases_and_esc_does_once_no_narrowing_is_left_to_clear() {
        let mut collections = listed(&["authors", "books"]);
        assert_eq!(
            collections.update(Message::Collapse),
            Some(Effect::BackToDatabases)
        );

        narrow(&mut collections, "bo");
        assert_eq!(collections.update(Message::CancelFilter), None);
        assert_eq!(
            collections.update(Message::Back),
            Some(Effect::BackToDatabases)
        );
    }

    #[test]
    fn q_quits() {
        let mut collections = listed(&["books"]);

        assert_eq!(collections.update(Message::Quit), Some(Effect::Quit));
    }
}
