use super::footer::Hint;
use super::list::{ListPane, ListWords};
use super::{ListLevel, Viewport};
use crate::browse::collections::Collections;
use crate::browse::list::Reading;
use crate::render::cut_middle;
use ratatui::widgets::ListItem;
use ratatui::Frame;
use std::time::Instant;

impl Collections {
    /// Draws the database in the header, the collections in a pane under it, the keys in the
    /// footer, and under that the error of a listing that failed.
    pub fn draw(&self, frame: &mut Frame, viewport: &mut Viewport, now: Instant) {
        let errors = match self.list().reading() {
            Reading::Failed(error) => vec![error],
            Reading::Stopped | Reading::Pending(_) | Reading::Read => Vec::new(),
        };
        ListPane {
            level: ListLevel::Collections,
            list: self.list(),
            header: self
                .documents_path()
                .trim_end_matches("/documents")
                .to_string(),
            words: ListWords {
                singular: "collection",
                plural: "collections",
                none_read: "no collections in this database",
            },
            opening: None,
            errors,
            warnings: Vec::new(),
            hints: vec![Hint::new("←", "databases", 3)],
            items: &|collections, room| {
                collections
                    .iter()
                    .map(|id| ListItem::new(cut_middle(id.as_ref(), room)))
                    .collect()
            },
        }
        .draw(frame, viewport, now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browse::draw::list::fixtures::drawn;
    use crate::browse::editor::{FilterHistory, LineEdit};
    use crate::browse::fixtures::firestore_error;
    use crate::browse::state::{Effect, Message, Movement};
    use crate::errors::FsqResult;
    use crate::render::fixtures::DOCUMENTS_PATH;
    use std::time::Duration;

    /// The collections after `answer` to their listing, or still waiting for it.
    fn collections(answer: Option<FsqResult<&[&str]>>) -> Collections {
        let (mut collections, Effect::ListRootCollections { request }) =
            Collections::open(DOCUMENTS_PATH, FilterHistory::default())
        else {
            panic!("no listing")
        };
        if let Some(outcome) = answer {
            collections.update(Message::CollectionsListed {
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

    fn screen(collections: &Collections) -> String {
        drawn(
            70,
            &mut Viewport::default(),
            Instant::now(),
            |frame, viewport, now| collections.draw(frame, viewport, now),
        )
        .join("\n")
    }

    fn narrowed(ids: &[&str], typed: &str, kept: bool) -> Collections {
        let mut list = collections(Some(Ok(ids)));
        list.update(Message::EditFilter);
        for character in typed.chars() {
            list.update(Message::Edit(LineEdit::Insert(character)));
        }
        if kept {
            list.update(Message::RunFilter);
        }
        list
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
        assert!(shown.contains("← databases"), "{shown}");
        assert!(shown.contains("r reload"), "{shown}");
        assert!(shown.contains("? help"), "{shown}");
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
        assert!(screen.contains("Ctrl-G error"), "{screen}");
    }

    #[test]
    fn the_keys_popup_shows_what_the_list_takes_and_ctrl_g_shows_the_whole_error() {
        let mut list = collections(Some(Err(firestore_error(
            "Missing or insufficient permissions to list the collections",
        ))));

        list.update(Message::ShowHelp);
        let keys = screen(&list);
        assert!(keys.contains("move the cursor"), "{keys}");
        assert!(keys.contains("Esc close"), "{keys}");

        list.update(Message::ClosePopup);
        list.update(Message::ShowError);
        let error = screen(&list);
        assert!(
            error.contains("permissions to list the collections"),
            "{error}"
        );
        assert!(error.contains("Esc close"), "{error}");
    }

    #[test]
    fn a_list_being_narrowed_shows_the_matches_the_text_typed_and_how_many_of_all() {
        let shown = screen(&narrowed(
            &["authors", "books", "orders", "reviews"],
            "or",
            false,
        ));

        assert!(shown.contains("collections 1/2 of 4"), "{shown}");
        assert!(shown.contains("▌authors"), "{shown}");
        assert!(shown.contains(" orders"), "{shown}");
        assert!(!shown.contains("│ books"), "{shown}");
        assert!(shown.contains("/ or"), "{shown}");
        assert!(shown.contains("Enter keep"), "{shown}");
        assert!(shown.contains("Esc clear"), "{shown}");
    }

    #[test]
    fn a_narrowing_that_was_kept_shows_its_text_beside_the_keys_that_clear_and_edit_it() {
        let shown = screen(&narrowed(&["authors", "books", "orders"], "bo", true));

        assert!(shown.contains("/ bo"), "{shown}");
        assert!(shown.contains("▌books"), "{shown}");
        assert!(shown.contains("Esc clear"), "{shown}");
        assert!(shown.contains("→ open"), "{shown}");
        assert!(!shown.contains("Enter keep"), "{shown}");
    }

    #[test]
    fn a_text_no_collection_contains_says_so_and_how_to_show_them_all() {
        let shown = screen(&narrowed(&["authors", "books"], "zzz", true));

        assert!(shown.contains("no collection matches"), "{shown}");
        assert!(shown.contains("Esc shows them all"), "{shown}");
        assert!(shown.contains("collections 0 of 2"), "{shown}");
        assert!(!shown.contains("→ open"), "{shown}");
    }

    #[test]
    fn a_list_that_is_not_narrowed_offers_slash() {
        let shown = screen(&collections(Some(Ok(&["authors", "books"]))));

        assert!(shown.contains("/ narrow"), "{shown}");
    }

    #[test]
    fn a_pending_listing_shows_how_long_it_has_waited() {
        let list = collections(None);
        let mut viewport = Viewport::default();
        let start = Instant::now();
        drawn(70, &mut viewport, start, |frame, viewport, now| {
            list.draw(frame, viewport, now)
        });

        let later = drawn(
            70,
            &mut viewport,
            start + Duration::from_secs(3),
            |frame, viewport, now| list.draw(frame, viewport, now),
        )
        .join("\n");

        assert!(later.contains("listing"), "{later}");
        assert!(later.contains("3 s"), "{later}");
        assert!(later.contains("Ctrl-C stop"), "{later}");
    }
}
