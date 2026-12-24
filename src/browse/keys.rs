//! The keys of the browser: what each asks of it, in each [`Mode`].

use super::editor::{LineEdit, Recall};
use super::state::{Copied, Message, Mode, Movement};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// What `key` asks of the browser in `mode`. A letter with Ctrl is a key of its own, which does
/// nothing unless it is bound, as Ctrl-C is. Raw mode delivers Ctrl-C as a key rather than a
/// signal.
pub(super) fn message_for(key: KeyEvent, mode: Mode, page_rows: usize) -> Option<Message> {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    let boxed = matches!(
        mode,
        Mode::Popup | Mode::Confirmation | Mode::ExternalEditor | Mode::FieldType
    );
    match key.code {
        KeyCode::Char('c') if control => return Some(Message::Interrupt),
        // Ctrl-G rather than a letter, which the filter editor would take as text. less and vim
        // show what they know about the file on Ctrl-G. A box shows its own error.
        KeyCode::Char('g') if control && !boxed => return Some(Message::ShowError),
        _ => {}
    }
    match mode {
        Mode::Popup => match key.code {
            KeyCode::Esc => Some(Message::ClosePopup),
            KeyCode::Char('y') if !control => Some(Message::Copy(Copied::Value)),
            KeyCode::Char('Y') if !control => Some(Message::Copy(Copied::Path)),
            KeyCode::Char('e') if !control => Some(Message::EditValue),
            KeyCode::Char('E') if !control => Some(Message::EditExternally),
            KeyCode::Char('a') if !control => Some(Message::AddField),
            KeyCode::Char('d') if !control => Some(Message::Delete),
            _ => None,
        },
        Mode::Confirmation | Mode::ExternalEditor => confirmation_message_for(key, control),
        Mode::FilterEditor => match key.code {
            KeyCode::Up => Some(Message::Recall(Recall::Older)),
            KeyCode::Down => Some(Message::Recall(Recall::Newer)),
            _ => line_message_for(key, control, Message::RunFilter, Message::CancelFilter),
        },
        // The filter editor's keys, except that ↑ and ↓ move through the names the text leaves.
        Mode::Narrowing => match key.code {
            KeyCode::Up => Some(Message::Move(Movement::Up(1))),
            KeyCode::Down => Some(Message::Move(Movement::Down(1))),
            _ => line_message_for(key, control, Message::RunFilter, Message::CancelFilter),
        },
        Mode::ValueEditor => {
            line_message_for(key, control, Message::SubmitValue, Message::CancelValue)
        }
        Mode::FieldName => line_message_for(
            key,
            control,
            Message::SubmitFieldName,
            Message::CancelNewField,
        ),
        Mode::FieldType => field_type_message_for(key, page_rows),
        Mode::Panes => pane_message_for(key, control, page_rows),
    }
}

fn field_type_message_for(key: KeyEvent, page_rows: usize) -> Option<Message> {
    match key.code {
        KeyCode::Enter => Some(Message::PickFieldType),
        KeyCode::Esc => Some(Message::CancelNewField),
        _ => movement_for(key, page_rows).map(Message::Move),
    }
}

/// What `key` asks of a line being typed, which Enter ends with `enter` and Esc with `escape`.
fn line_message_for(
    key: KeyEvent,
    control: bool,
    enter: Message,
    escape: Message,
) -> Option<Message> {
    match key.code {
        KeyCode::Enter => Some(enter),
        KeyCode::Esc => Some(escape),
        _ => line_edit_for(key, control).map(Message::Edit),
    }
}

/// The edit of the line being typed that `key` asks for, in either editor.
fn line_edit_for(key: KeyEvent, control: bool) -> Option<LineEdit> {
    let edit = match key.code {
        KeyCode::Char('w') if control => LineEdit::DeleteWordBefore,
        KeyCode::Char('u') if control => LineEdit::DeleteToStart,
        KeyCode::Char(typed) if !control => LineEdit::Insert(typed),
        KeyCode::Backspace => LineEdit::DeleteBefore,
        KeyCode::Delete => LineEdit::DeleteAfter,
        KeyCode::Left => LineEdit::Left,
        KeyCode::Right => LineEdit::Right,
        KeyCode::Home => LineEdit::Start,
        KeyCode::End => LineEdit::End,
        _ => return None,
    };
    Some(edit)
}

/// What `key` asks of a confirmation: `y` writes, `R` deletes a document with everything under
/// it, `e` edits again, and `n` or Esc discards. A text the external editor saved that did not
/// read takes the same keys, and has nothing for `y` and `R` to write.
fn confirmation_message_for(key: KeyEvent, control: bool) -> Option<Message> {
    match key.code {
        KeyCode::Esc => Some(Message::Discard),
        KeyCode::Char(_) if control => None,
        KeyCode::Char('y') => Some(Message::Confirm),
        KeyCode::Char('R') => Some(Message::ConfirmRecursive),
        KeyCode::Char('e') => Some(Message::EditAgain),
        KeyCode::Char('n') => Some(Message::Discard),
        _ => None,
    }
}

fn pane_message_for(key: KeyEvent, control: bool, page_rows: usize) -> Option<Message> {
    if let Some(movement) = movement_for(key, page_rows) {
        return Some(Message::Move(movement));
    }
    let message = match key.code {
        KeyCode::Char(_) if control => return None,
        KeyCode::Right | KeyCode::Char('l') => Message::Expand,
        KeyCode::Enter => Message::Open,
        KeyCode::Char(' ') => Message::Toggle,
        KeyCode::Left | KeyCode::Char('h') => Message::Collapse,
        KeyCode::Tab | KeyCode::BackTab => Message::SwitchPane,
        KeyCode::Char('/') => Message::EditFilter,
        KeyCode::Char('f') => Message::FilterOnValue,
        KeyCode::Char('e') => Message::EditValue,
        KeyCode::Char('E') => Message::EditExternally,
        KeyCode::Char('d') => Message::Delete,
        KeyCode::Char('a') => Message::AddField,
        KeyCode::Char('n') => Message::NewDocument,
        KeyCode::Char('D') => Message::DuplicateDocument,
        KeyCode::Char('y') => Message::Copy(Copied::Value),
        KeyCode::Char('Y') => Message::Copy(Copied::Path),
        KeyCode::Char('r') => Message::Reload,
        KeyCode::Char('?') => Message::ShowHelp,
        KeyCode::Esc | KeyCode::Backspace => Message::Back,
        KeyCode::Char('q') => Message::Quit,
        _ => return None,
    };
    Some(message)
}

/// The move of the cursor, or of the text of a popup, that `key` asks for, where a page is
/// `page_rows` rows.
pub(super) fn movement_for(key: KeyEvent, page_rows: usize) -> Option<Movement> {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    let half_page = (page_rows / 2).max(1);
    let movement = match key.code {
        KeyCode::Up => Movement::Up(1),
        KeyCode::Down => Movement::Down(1),
        KeyCode::PageUp => Movement::Up(page_rows),
        KeyCode::PageDown => Movement::Down(page_rows),
        KeyCode::Home => Movement::First,
        KeyCode::End => Movement::Last,
        KeyCode::Char('u') if control => Movement::Up(half_page),
        KeyCode::Char('d') if control => Movement::Down(half_page),
        _ if control => return None,
        KeyCode::Char('k') => Movement::Up(1),
        KeyCode::Char('j') => Movement::Down(1),
        KeyCode::Char('g') => Movement::First,
        KeyCode::Char('G') => Movement::Last,
        _ => return None,
    };
    Some(movement)
}
