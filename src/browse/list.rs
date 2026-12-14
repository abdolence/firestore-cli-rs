//! What the lists of collections and of databases share: names to choose from, narrowed by typing,
//! with a cursor.

use super::narrowing::Narrowing;
use super::state::{Effect, Message, Mode, RequestId};
use crate::errors::{FsqError, FsqResult};

/// What a list shows as a row. The name is what the narrowing matches and the cursor finds the row
/// by, so it is unique in its list.
pub trait Named {
    fn name(&self) -> &str;
}

#[derive(Debug, Default)]
pub enum Reading {
    #[default]
    Stopped,
    Pending(RequestId),
    Read,
    Failed(FsqError),
}

/// A box over the list that takes every key until Esc or Ctrl-C closes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListPopup {
    Help,
    Error,
}

/// Rows read from Firestore, narrowed to the names that contain a text when one is typed, with a
/// cursor on one of them.
#[derive(Debug)]
pub struct NarrowedList<Row> {
    rows: Vec<Row>,
    reading: Reading,
    last_request: RequestId,
    /// The position of the cursor among the rows [`Self::shown`] returns.
    selected: usize,
    narrowing: Option<Narrowing>,
    /// The row the user came from: the cursor goes to it when the rows are first read, and it is the
    /// only row when they cannot be read.
    came_from: Option<Row>,
    landed: bool,
    popup: Option<ListPopup>,
}

impl<Row: Named> NarrowedList<Row> {
    pub fn open(came_from: Option<Row>) -> (Self, RequestId) {
        let request = RequestId::default().following();
        let list = Self {
            rows: Vec::new(),
            reading: Reading::Pending(request),
            last_request: request,
            selected: 0,
            narrowing: None,
            came_from,
            landed: false,
            popup: None,
        };
        (list, request)
    }

    pub fn coming_from(mut self, row: Row) -> Self {
        self.came_from = Some(row);
        self
    }

    pub fn came_from(&self) -> Option<&Row> {
        self.came_from.as_ref()
    }

    /// The rows read so far, which a reading that fails or stops leaves as they are. When there
    /// are none, the row the user came from, so that there is a way back.
    fn rows(&self) -> &[Row] {
        match &self.reading {
            Reading::Stopped | Reading::Failed(_) if self.rows.is_empty() => {
                self.came_from.as_slice()
            }
            Reading::Stopped | Reading::Pending(_) | Reading::Read | Reading::Failed(_) => {
                &self.rows
            }
        }
    }

    pub fn shown(&self) -> Vec<&Row> {
        self.rows()
            .iter()
            .filter(|row| {
                self.narrowing
                    .as_ref()
                    .is_none_or(|narrowing| narrowing.admits(row.name()))
            })
            .collect()
    }

    /// How many rows there are before the narrowing.
    pub fn total(&self) -> usize {
        self.rows().len()
    }

    pub fn selected(&self) -> usize {
        self.selected
    }

    pub fn selected_row(&self) -> Option<&Row> {
        self.shown().get(self.selected).copied()
    }

    /// What the keys go to: the popup while one is open, the text of the narrowing while it is
    /// typed, else the list.
    pub fn mode(&self) -> Mode {
        match (&self.popup, &self.narrowing) {
            (Some(_), _) => Mode::Popup,
            (None, Some(narrowing)) if narrowing.is_typing() => Mode::Narrowing,
            (None, Some(_) | None) => Mode::Panes,
        }
    }

    pub fn popup(&self) -> Option<ListPopup> {
        self.popup
    }

    pub fn show(&mut self, popup: ListPopup) {
        self.popup = Some(popup);
    }

    pub fn narrowing(&self) -> Option<&Narrowing> {
        self.narrowing.as_ref()
    }

    pub fn reading(&self) -> &Reading {
        &self.reading
    }

    pub fn error(&self) -> Option<&FsqError> {
        match &self.reading {
            Reading::Failed(error) => Some(error),
            Reading::Stopped | Reading::Pending(_) | Reading::Read => None,
        }
    }

    pub fn is_waiting(&self) -> bool {
        matches!(self.reading, Reading::Pending(_))
    }

    pub fn awaits(&self, request: RequestId) -> bool {
        matches!(self.reading, Reading::Pending(pending) if pending == request)
    }

    /// A request that no earlier one of this list shares.
    pub fn next_request(&mut self) -> RequestId {
        self.last_request = self.last_request.following();
        self.last_request
    }

    /// Waits for another reading, which the request returned names.
    pub fn reload(&mut self) -> RequestId {
        let request = self.next_request();
        self.reading = Reading::Pending(request);
        request
    }

    /// Takes the outcome of the reading `request`, unless the list stopped waiting for it. The
    /// cursor stays on its row, and else keeps its position among the rows.
    pub fn listed(&mut self, request: RequestId, outcome: FsqResult<Vec<Row>>) {
        if !self.awaits(request) {
            return;
        }
        let kept = self.selected_row().map(|row| row.name().to_string());
        match outcome {
            Ok(rows) => {
                self.rows = rows;
                self.reading = Reading::Read;
            }
            Err(error) => self.reading = Reading::Failed(error),
        }
        self.selected = kept
            .and_then(|kept| self.position_of(&kept))
            .unwrap_or_else(|| self.selected.min(self.shown().len().saturating_sub(1)));
        if matches!(self.reading, Reading::Read) {
            self.land();
        }
    }

    /// Puts the cursor on the row the user came from, once, when the first rows arrive.
    fn land(&mut self) {
        if std::mem::replace(&mut self.landed, true) {
            return;
        }
        let position = self
            .came_from
            .as_ref()
            .and_then(|came_from| self.position_of(came_from.name()));
        self.selected = position.unwrap_or(self.selected);
    }

    pub fn clear_narrowing(&mut self) {
        self.narrow(|narrowing| *narrowing = None);
    }

    /// Takes what moves the cursor and what narrows the list.
    pub fn update(&mut self, message: Message) -> Option<Effect> {
        match message {
            Message::Move(movement) => {
                self.selected = movement.applied_to(self.selected, self.shown().len());
            }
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
            Message::CancelFilter => self.clear_narrowing(),
            Message::ShowHelp => self.show(ListPopup::Help),
            Message::ClosePopup => self.popup = None,
            Message::Interrupt => return self.interrupt(false),
            Message::Quit => return Some(Effect::Quit),
            _ => {}
        }
        None
    }

    /// Ctrl-C stops waiting for the reading, or for what the caller also waits for when
    /// `waiting_otherwise`, else closes the popup, else drops the narrowing being typed, else
    /// quits.
    pub fn interrupt(&mut self, waiting_otherwise: bool) -> Option<Effect> {
        let was_waiting = self.is_waiting();
        if was_waiting {
            self.reading = Reading::Stopped;
        }
        if was_waiting || waiting_otherwise {
            return Some(Effect::Cancel);
        }
        if self.popup.take().is_some() {
            return None;
        }
        if self.mode() == Mode::Narrowing {
            self.clear_narrowing();
            return None;
        }
        Some(Effect::Quit)
    }

    /// Changes the narrowing with `change`, and keeps the cursor on its row when that is still
    /// shown, else puts it on the first.
    fn narrow(&mut self, change: impl FnOnce(&mut Option<Narrowing>)) {
        let kept = self.selected_row().map(|row| row.name().to_string());
        change(&mut self.narrowing);
        self.selected = kept
            .and_then(|kept| self.position_of(&kept))
            .unwrap_or_default();
    }

    fn position_of(&self, name: &str) -> Option<usize> {
        self.shown().iter().position(|row| row.name() == name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browse::editor::LineEdit;
    use crate::browse::fixtures::firestore_error;
    use crate::browse::state::Movement;

    impl Named for String {
        fn name(&self) -> &str {
            self
        }
    }

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(ToString::to_string).collect()
    }

    fn listed(read: &[&str]) -> NarrowedList<String> {
        let (mut list, request) = NarrowedList::open(None);
        list.listed(request, Ok(names(read)));
        list
    }

    fn narrow(list: &mut NarrowedList<String>, typed: &str) {
        list.update(Message::EditFilter);
        for character in typed.chars() {
            list.update(Message::Edit(LineEdit::Insert(character)));
        }
    }

    fn shown(list: &NarrowedList<String>) -> Vec<&str> {
        list.shown().iter().map(|row| row.as_str()).collect()
    }

    #[test]
    fn the_answer_to_a_reading_that_was_started_again_is_ignored() {
        let (mut list, first) = NarrowedList::<String>::open(None);
        let second = list.reload();

        list.listed(first, Ok(names(&["stale"])));
        assert!(list.is_waiting());
        list.listed(second, Ok(names(&["books"])));

        assert!(!list.is_waiting());
        assert_eq!(shown(&list), ["books"]);
    }

    #[test]
    fn ctrl_c_stops_waiting_for_the_reading_and_then_quits() {
        let (mut list, _) = NarrowedList::<String>::open(None);

        assert_eq!(list.update(Message::Interrupt), Some(Effect::Cancel));
        assert!(!list.is_waiting());
        assert_eq!(list.update(Message::Interrupt), Some(Effect::Quit));
    }

    #[test]
    fn typing_after_slash_narrows_the_list_to_the_names_that_contain_it_in_either_case() {
        let mut list = listed(&["authors", "Bookshelves", "books", "orders"]);

        narrow(&mut list, "BOOK");

        assert_eq!(list.mode(), Mode::Narrowing);
        assert_eq!(shown(&list), ["Bookshelves", "books"]);
        assert_eq!(list.total(), 4);
        list.update(Message::Edit(LineEdit::DeleteToStart));
        assert_eq!(shown(&list), ["authors", "Bookshelves", "books", "orders"]);
    }

    #[test]
    fn the_cursor_stays_on_its_row_while_the_list_narrows_and_else_goes_to_the_first() {
        let mut list = listed(&["authors", "books", "orders", "reviews"]);
        list.update(Message::Move(Movement::Down(2)));

        narrow(&mut list, "r");
        assert_eq!(shown(&list), ["authors", "orders", "reviews"]);
        assert_eq!(list.selected(), 1, "still on orders");

        list.update(Message::Edit(LineEdit::Insert('e')));
        assert_eq!(shown(&list), ["reviews"]);
        assert_eq!(list.selected(), 0, "orders left, so the first match");
    }

    #[test]
    fn up_and_down_move_through_the_matches_and_enter_keeps_them() {
        let mut list = listed(&["authors", "books", "orders", "reviews"]);
        narrow(&mut list, "o");
        list.update(Message::Move(Movement::Down(1)));

        assert_eq!(list.update(Message::RunFilter), None);

        assert_eq!(list.mode(), Mode::Panes);
        assert_eq!(shown(&list), ["authors", "books", "orders"]);
        assert_eq!(list.selected_row().map(String::as_str), Some("books"));
    }

    #[test]
    fn dropping_the_narrowing_leaves_the_cursor_on_the_same_row() {
        for typing in [true, false] {
            let mut list = listed(&["authors", "books", "orders"]);
            narrow(&mut list, "ord");
            if !typing {
                list.update(Message::RunFilter);
            }

            list.update(Message::CancelFilter);

            assert_eq!(list.mode(), Mode::Panes);
            assert_eq!(shown(&list), ["authors", "books", "orders"]);
            assert_eq!(list.selected(), 2, "typing: {typing}");
        }
    }

    #[test]
    fn slash_again_edits_the_text_that_was_kept_and_an_empty_text_keeps_no_narrowing() {
        let mut list = listed(&["authors", "books"]);
        narrow(&mut list, "bo");
        list.update(Message::RunFilter);

        list.update(Message::EditFilter);
        list.update(Message::Edit(LineEdit::Insert('x')));
        assert!(shown(&list).is_empty());
        list.update(Message::Edit(LineEdit::DeleteToStart));
        list.update(Message::RunFilter);

        assert!(list.narrowing().is_none());
        assert_eq!(shown(&list), ["authors", "books"]);
    }

    #[test]
    fn a_paste_narrows_as_typed_text_does() {
        let mut list = listed(&["authors", "books"]);
        list.update(Message::EditFilter);

        list.update(Message::Paste("auth\n".to_string()));

        assert_eq!(shown(&list), ["authors"]);
    }

    #[test]
    fn the_narrowing_survives_a_reading_started_again_with_the_cursor_inside_the_matches() {
        let mut list = listed(&["authors", "books", "orders"]);
        narrow(&mut list, "o");
        list.update(Message::RunFilter);
        list.update(Message::Move(Movement::Last));
        let request = list.reload();

        list.listed(request, Ok(names(&["authors", "books", "reviews"])));

        assert_eq!(shown(&list), ["authors", "books"]);
        assert_eq!(list.selected(), 1);
    }

    #[test]
    fn a_reading_that_started_again_keeps_the_cursor_on_its_row_and_else_near_where_it_was() {
        let mut list = listed(&["authors", "books", "orders"]);
        list.update(Message::Move(Movement::Last));

        let request = list.reload();
        list.listed(
            request,
            Ok(names(&["accounts", "authors", "books", "orders"])),
        );
        assert_eq!(list.selected_row().map(String::as_str), Some("orders"));

        let request = list.reload();
        list.listed(request, Ok(names(&["authors", "books"])));
        assert_eq!(list.selected_row().map(String::as_str), Some("books"));
    }

    #[test]
    fn ctrl_c_closes_the_editor_of_the_narrowing_before_it_quits() {
        let mut list = listed(&["authors", "books"]);
        narrow(&mut list, "bo");

        assert_eq!(list.update(Message::Interrupt), None);
        assert_eq!(list.mode(), Mode::Panes);
        assert_eq!(shown(&list), ["authors", "books"]);
        assert_eq!(list.update(Message::Interrupt), Some(Effect::Quit));
    }

    #[test]
    fn the_cursor_goes_to_the_row_the_user_came_from_once_it_is_read_and_else_stays_on_the_first() {
        for (left, position) in [("orders", 2), ("empty", 0)] {
            let (mut list, request) = NarrowedList::open(Some(left.to_string()));

            list.listed(request, Ok(names(&["authors", "books", "orders"])));

            assert_eq!(list.selected(), position, "{left}");
        }
    }

    #[test]
    fn a_reading_that_failed_first_still_puts_the_cursor_on_the_row_the_user_came_from() {
        let (mut list, request) = NarrowedList::open(Some("books".to_string()));
        list.listed(
            request,
            Err(firestore_error("Missing or insufficient permissions")),
        );
        let request = list.reload();

        list.listed(request, Ok(names(&["authors", "books"])));

        assert_eq!(list.selected(), 1);
    }

    #[test]
    fn a_reading_that_failed_or_stopped_leaves_the_row_the_user_came_from_and_else_none() {
        for left in [Some("books".to_string()), None] {
            let held: Vec<&str> = left.as_deref().into_iter().collect();
            let (mut failed, request) = NarrowedList::open(left.clone());
            failed.listed(
                request,
                Err(firestore_error("Missing or insufficient permissions")),
            );
            let (mut stopped, _) = NarrowedList::open(left.clone());
            stopped.update(Message::Interrupt);

            assert_eq!(shown(&failed), held);
            assert_eq!(shown(&stopped), held);
        }
    }

    #[test]
    fn a_reload_keeps_the_rows_read_until_the_new_ones_arrive_and_when_they_do_not() {
        let mut list = listed(&["authors", "books"]);
        list.update(Message::Move(Movement::Last));

        let request = list.reload();
        assert_eq!(shown(&list), ["authors", "books"]);
        list.listed(
            request,
            Err(firestore_error("The database is not reachable from here")),
        );
        assert_eq!(shown(&list), ["authors", "books"]);

        let request = list.reload();
        list.update(Message::Interrupt);
        assert_eq!(shown(&list), ["authors", "books"]);
        assert!(!list.awaits(request));
        assert_eq!(list.selected(), 1);
    }

    #[test]
    fn the_keys_popup_takes_every_key_until_esc_or_ctrl_c_closes_it() {
        let mut list = listed(&["books"]);

        list.update(Message::ShowHelp);
        assert_eq!(list.mode(), Mode::Popup);
        list.update(Message::ClosePopup);
        assert_eq!(list.mode(), Mode::Panes);

        list.update(Message::ShowHelp);
        assert_eq!(list.update(Message::Interrupt), None);
        assert_eq!(list.mode(), Mode::Panes);
        assert_eq!(list.update(Message::Interrupt), Some(Effect::Quit));
    }
}
