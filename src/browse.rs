//! The full-screen browser of `\browse` and `fsq browse`: the documents of a collection on the
//! left, the values of the selected one as a tree on the right, and the subcollections of each
//! document one level further down. The collections of the database, and above them the databases
//! of the project, are lists to choose from one level up.

mod collections;
mod databases;
mod draw;
mod editor;
mod external;
#[cfg(test)]
mod fixtures;
mod hex;
mod list;
mod matching;
mod narrowing;
mod new_field;
mod recursive;
mod state;
mod tree;
mod write;

use crate::connection::{Connection, DatabaseId, MissingDatabase, ProjectId};
use crate::databases::DatabaseListing;
use crate::describe::CollectionPath;
use crate::errors::{is_existing_document, is_failed_precondition, FsqError, FsqResult};
use crate::render::ANIMATION_TICK;
use crate::walk::Walk;
use collections::Collections;
use crossterm::clipboard::CopyToClipboard;
use crossterm::event::{
    DisableBracketedPaste, EnableBracketedPaste, Event, EventStream, KeyCode, KeyEvent,
    KeyEventKind, KeyModifiers,
};
use crossterm::execute;
use crossterm::terminal::{enable_raw_mode, EnterAlternateScreen};
use databases::Databases;
use draw::Viewport;
pub use editor::FilterHistory;
use editor::{LineEdit, Recall};
use external::{EditorCommand, EditorFile, EditorOutcome};
use firestore::{FirestoreCollectionId, FirestoreDb, FirestoreDocument, FirestoreSqlOptions};
use futures::channel::mpsc::{self, UnboundedReceiver};
use futures::StreamExt;
use ratatui::backend::CrosstermBackend;
use ratatui::{DefaultTerminal, Frame, Terminal};
pub use state::FilterTail;
use state::{
    Browser, Copied, DocumentsQuery, Effect, Message, Mode, Movement, RequestId,
    BROWSE_DOCUMENT_LIMIT,
};
use std::future::Future;
use std::io::IsTerminal;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;
use write::{DocumentWrite, RecursiveDelete, RecursiveOutcome, WriteOperation, WriteOutcome};

#[derive(Debug, Clone, Default, PartialEq, Eq, clap::Args)]
pub struct BrowseTarget {
    #[arg(
        help = "Collection path, such as `books` or `users/alice/orders`; without one, the collections of the database to choose from"
    )]
    pub collection: Option<CollectionPath>,

    #[arg(
        long,
        requires = "collection",
        default_value_t,
        hide_default_value = true,
        help = "The end of a SELECT after its FROM, such as \"WHERE genre = 'sf' ORDER BY title LIMIT 20\"; without a LIMIT, the first 100 documents"
    )]
    pub filter: FilterTail,
}

/// Browses `target` until the user quits, with the filters of `history` to recall, and adds the
/// filters that ran to it. Fails before it draws anything when stdin or stdout is not a terminal.
pub async fn run(
    connection: &Connection,
    target: BrowseTarget,
    history: &mut FilterHistory,
) -> FsqResult<()> {
    require_terminal()?;
    let documents_path = connection.db.get_documents_path();
    let (page, first_effect) = match target.collection {
        Some(collection) => {
            let (browser, query) = Browser::open(
                collection,
                target.filter,
                documents_path,
                std::mem::take(history),
            );
            (
                Page::Browsing {
                    browser: Box::new(browser),
                    list: None,
                },
                query,
            )
        }
        None => {
            let (list, listing) = Collections::open(documents_path);
            (Page::Collections(list), listing)
        }
    };
    let on = Origin {
        project: &connection.project,
        database: &connection.database,
        db: connection.db.clone(),
    };
    drive(on, page, first_effect, history).await
}

/// Browses the databases of the project of `missing`, to choose one that exists, with the error
/// Firestore gave for `missing` shown. The database chosen opens `target`. Fails as [`run`] does.
pub async fn run_missing(
    missing: MissingDatabase,
    target: BrowseTarget,
    history: &mut FilterHistory,
) -> FsqResult<()> {
    require_terminal()?;
    let (databases, listing) = Databases::missing(missing.project.clone(), missing.error, target);
    let on = Origin {
        project: &missing.project,
        database: &missing.database,
        db: missing.db,
    };
    drive(on, Page::Databases(Box::new(databases)), listing, history).await
}

fn require_terminal() -> FsqResult<()> {
    if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        Ok(())
    } else {
        Err(FsqError::BrowseNeedsTerminal)
    }
}

/// Where the browser starts: the database it has a client for. Opening another database replaces
/// the client in the browser alone, and leaves the connection of the session as it was.
struct Origin<'a> {
    project: &'a ProjectId,
    database: &'a DatabaseId,
    db: FirestoreDb,
}

async fn drive(
    on: Origin<'_>,
    mut page: Page,
    first_effect: Effect,
    history: &mut FilterHistory,
) -> FsqResult<()> {
    let browsed = BROWSER_TASK
        .scope((), browse(on, &mut page, first_effect, history))
        .await;
    page.return_history(history);
    browsed
}

/// The level of the browser that shows: the databases of the project, the root collections of
/// one, or the documents of one collection. Going up returns to the level above, and choosing from
/// a list opens the level below.
enum Page {
    Databases(Box<Databases>),
    Collections(Collections),
    Browsing {
        browser: Box<Browser>,
        /// The list the collection was chosen from, which going up from it returns to as it was
        /// left. `None` when the collection was named, and the list is read when going up.
        list: Option<Collections>,
    },
}

impl Page {
    fn update(&mut self, message: Message) -> Option<Effect> {
        match self {
            Self::Databases(databases) => databases.update(message),
            Self::Collections(list) => list.update(message),
            Self::Browsing { browser, .. } => browser.update(message),
        }
    }

    fn is_waiting(&self) -> bool {
        match self {
            Self::Databases(databases) => databases.is_waiting(),
            Self::Collections(list) => list.is_waiting(),
            Self::Browsing { browser, .. } => browser.is_waiting(),
        }
    }

    fn pressed(&mut self, viewport: &mut Viewport, key: KeyEvent) -> Option<Effect> {
        match self {
            Self::Databases(databases) => {
                let message = list_message_for(viewport, databases.mode(), key)?;
                databases.update(message)
            }
            Self::Collections(collections) => {
                let message = list_message_for(viewport, collections.mode(), key)?;
                collections.update(message)
            }
            Self::Browsing { browser, .. } => pressed(browser, viewport, key),
        }
    }

    /// Opens the collection chosen from the list, with the filters of `history` to recall, which it
    /// takes.
    fn open_collection(
        &mut self,
        collection: CollectionPath,
        history: &mut FilterHistory,
        viewport: &mut Viewport,
    ) -> Option<Effect> {
        let Self::Collections(list) = self else {
            return None;
        };
        let (browser, query) = Browser::open(
            collection,
            FilterTail::default(),
            list.documents_path(),
            std::mem::take(history),
        );
        let browsing = Self::Browsing {
            browser: Box::new(browser),
            list: None,
        };
        if let Self::Collections(chosen_from) = std::mem::replace(self, browsing) {
            if let Self::Browsing { list, .. } = self {
                *list = Some(chosen_from);
            }
        }
        viewport.end_waits();
        Some(query)
    }

    /// Goes up from the browser of a root collection to the list of the root collections, and
    /// returns the listing that reads it, unless the browser was opened from the list and the list
    /// had been read. A list that was still being read when the collection opened is read again,
    /// since the call for it was cancelled when going up. The filters of the browser go back to
    /// `history`.
    fn back_to_collections(
        &mut self,
        history: &mut FilterHistory,
        viewport: &mut Viewport,
    ) -> Option<Effect> {
        let Self::Browsing { browser, list } = self else {
            return None;
        };
        *history = browser.take_history();
        let (list, listing) = match list.take() {
            Some(mut list) => {
                let listing = list.is_waiting().then(|| list.read_again());
                (list, listing)
            }
            None => {
                let (list, listing) = Collections::open(browser.documents_path());
                let named = browser.level().path().collection_id().clone();
                (list.coming_from(named), Some(listing))
            }
        };
        *self = Self::Collections(list);
        viewport.end_waits();
        listing
    }

    fn back_to_databases(
        &mut self,
        project: ProjectId,
        current: DatabaseId,
        viewport: &mut Viewport,
    ) -> Option<Effect> {
        if !matches!(self, Self::Collections(_)) {
            return None;
        }
        let (databases, listing) = Databases::open(project, current);
        *self = Self::Databases(Box::new(databases));
        viewport.end_waits();
        Some(listing)
    }

    /// Opens what the page was asked to open in the database under `documents_path`: the
    /// collection of the target of the databases, else the list of the root collections. `None`
    /// when this page does not wait for the client the call `request` made.
    fn open_database(
        &mut self,
        documents_path: &str,
        request: RequestId,
        history: &mut FilterHistory,
        viewport: &mut Viewport,
    ) -> Option<Effect> {
        let Self::Databases(databases) = self else {
            return None;
        };
        if !databases.awaits_client(request) {
            return None;
        }
        let BrowseTarget { collection, filter } = databases.target().clone();
        let (page, first_effect) = match collection {
            Some(collection) => {
                let (browser, query) =
                    Browser::open(collection, filter, documents_path, std::mem::take(history));
                let browsing = Self::Browsing {
                    browser: Box::new(browser),
                    list: None,
                };
                (browsing, query)
            }
            None => {
                let (list, listing) = Collections::open(documents_path);
                (Self::Collections(list), listing)
            }
        };
        *self = page;
        viewport.end_waits();
        Some(first_effect)
    }

    fn draw(&self, frame: &mut Frame, viewport: &mut Viewport, now: Instant) {
        match self {
            Self::Databases(databases) => databases.draw(frame, viewport, now),
            Self::Collections(list) => list.draw(frame, viewport, now),
            Self::Browsing { browser, .. } => browser.draw(frame, viewport, now),
        }
    }

    /// Gives the filters of the browser, if one is open, back to `history`.
    fn return_history(self, history: &mut FilterHistory) {
        if let Self::Browsing { browser, .. } = self {
            *history = browser.into_history();
        }
    }
}

/// Draws after every key, message and resize, and every [`ANIMATION_TICK`] while the page waits
/// for Firestore. In between it sleeps.
async fn browse(
    on: Origin<'_>,
    page: &mut Page,
    first_effect: Effect,
    history: &mut FilterHistory,
) -> FsqResult<()> {
    let project = on.project;
    let mut db = on.db;
    let mut current = on.database.clone();
    let mut calls = Calls::default();
    let mut screen = Screen::enter()?;
    let mut viewport = Viewport::default();
    let mut effect = Some(first_effect);
    loop {
        match effect {
            Some(Effect::Query(query)) => calls.query(&db, query),
            Some(Effect::ListSubcollections { request, document }) => {
                calls.list_collections(&db, request, Some(document))
            }
            Some(Effect::ListRootCollections { request }) => {
                calls.list_collections(&db, request, None)
            }
            Some(Effect::ListDatabases { request }) => calls.list_databases(&db, request),
            Some(Effect::OpenDatabase { request, database }) if database == current => {
                effect =
                    page.open_database(db.get_documents_path(), request, history, &mut viewport);
                continue;
            }
            Some(Effect::OpenDatabase { request, database }) => {
                calls.connect(project, database, request)
            }
            Some(Effect::BackToDatabases) => {
                calls.cancel();
                effect = page.back_to_databases(project.clone(), current.clone(), &mut viewport);
                continue;
            }
            Some(Effect::OpenCollection(collection)) => {
                effect = page.open_collection(collection, history, &mut viewport);
                continue;
            }
            Some(Effect::BackToCollections) => {
                calls.cancel();
                effect = page.back_to_collections(history, &mut viewport);
                continue;
            }
            Some(Effect::Write(write)) => calls.write(&db, write),
            Some(Effect::DeleteRecursively(delete)) => calls.delete_recursively(&db, delete),
            Some(Effect::ReadDocument { request, document }) => {
                calls.read_document(&db, request, document)
            }
            Some(Effect::OpenEditor(file)) => {
                let outcome;
                (screen, outcome) = screen.hand_over(&file)?;
                effect = page.update(Message::EditorClosed(outcome));
                continue;
            }
            Some(Effect::Copy { text, .. }) => screen.copy(&text)?,
            Some(Effect::Cancel) => calls.cancel(),
            Some(Effect::AbandonRecursiveDelete) => calls.recursive = None,
            Some(Effect::Quit) => return Ok(()),
            None => {}
        }
        screen.draw(page, &mut viewport)?;
        effect = loop {
            tokio::select! {
                answer = calls.answer() => break match answer {
                    Answer::Message(message) => page.update(message),
                    Answer::Connected { request, outcome: Ok((opened, client)) } => {
                        let listing =
                            page.open_database(client.get_documents_path(), request, history, &mut viewport);
                        if listing.is_some() {
                            db = client;
                            current = opened;
                        }
                        listing
                    }
                    Answer::Connected { request, outcome: Err(error) } => {
                        page.update(Message::DatabaseNotOpened { request, error })
                    }
                },
                event = screen.next_event() => {
                    match event? {
                        Event::Key(key) if key.kind == KeyEventKind::Press => {
                            break page.pressed(&mut viewport, key);
                        }
                        Event::Paste(text) => break page.update(Message::Paste(text)),
                        Event::Resize(..) => break None,
                        _ => {}
                    }
                }
                () = tokio::time::sleep(ANIMATION_TICK), if page.is_waiting() => break None,
            }
        };
    }
}

/// What `key` asks of a list in `mode`: while its popup is open, a move scrolls the popup and asks
/// nothing of the list.
fn list_message_for(viewport: &mut Viewport, mode: Mode, key: KeyEvent) -> Option<Message> {
    let page_rows = viewport.page_rows();
    if let (Mode::Popup, Some(movement)) = (mode, movement_for(key, page_rows)) {
        viewport.scroll_popup(movement);
        return None;
    }
    message_for(key, mode, page_rows)
}

/// Takes `key`: while a box is open over the panes, a move scrolls its text, and any other key
/// goes to the browser as the message it stands for. The note of a copy shows until the next key.
fn pressed(browser: &mut Browser, viewport: &mut Viewport, key: KeyEvent) -> Option<Effect> {
    viewport.copied = None;
    let mode = browser.mode();
    let page_rows = viewport.page_rows();
    if let (Mode::Popup | Mode::Confirmation | Mode::ExternalEditor, Some(movement)) =
        (mode, movement_for(key, page_rows))
    {
        viewport.scroll_popup(movement);
        return None;
    }
    let effect = browser.update(message_for(key, mode, page_rows)?);
    if let Some(Effect::Copy { copied, .. }) = &effect {
        viewport.copied = Some(*copied);
    }
    effect
}

/// What `key` asks of the browser in `mode`. A letter with Ctrl is a key of its own, which does
/// nothing unless it is bound, as Ctrl-C is. Raw mode delivers Ctrl-C as a key rather than a
/// signal.
fn message_for(key: KeyEvent, mode: Mode, page_rows: usize) -> Option<Message> {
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
        Mode::FilterEditor => filter_message_for(key, control),
        Mode::Narrowing => narrowing_message_for(key, control),
        Mode::ValueEditor => value_message_for(key, control),
        Mode::FieldName => field_name_message_for(key, control),
        Mode::FieldType => field_type_message_for(key, page_rows),
        Mode::Panes => pane_message_for(key, control, page_rows),
    }
}

fn field_name_message_for(key: KeyEvent, control: bool) -> Option<Message> {
    match key.code {
        KeyCode::Enter => Some(Message::SubmitFieldName),
        KeyCode::Esc => Some(Message::CancelNewField),
        _ => line_edit_for(key, control).map(Message::Edit),
    }
}

fn field_type_message_for(key: KeyEvent, page_rows: usize) -> Option<Message> {
    match key.code {
        KeyCode::Enter => Some(Message::PickFieldType),
        KeyCode::Esc => Some(Message::CancelNewField),
        _ => movement_for(key, page_rows).map(Message::Move),
    }
}

fn filter_message_for(key: KeyEvent, control: bool) -> Option<Message> {
    match key.code {
        KeyCode::Enter => Some(Message::RunFilter),
        KeyCode::Esc => Some(Message::CancelFilter),
        KeyCode::Up => Some(Message::Recall(Recall::Older)),
        KeyCode::Down => Some(Message::Recall(Recall::Newer)),
        _ => line_edit_for(key, control).map(Message::Edit),
    }
}

/// Like the filter editor, except that ↑ and ↓ move through the names the text leaves.
fn narrowing_message_for(key: KeyEvent, control: bool) -> Option<Message> {
    match key.code {
        KeyCode::Enter => Some(Message::RunFilter),
        KeyCode::Esc => Some(Message::CancelFilter),
        KeyCode::Up => Some(Message::Move(Movement::Up(1))),
        KeyCode::Down => Some(Message::Move(Movement::Down(1))),
        _ => line_edit_for(key, control).map(Message::Edit),
    }
}

fn value_message_for(key: KeyEvent, control: bool) -> Option<Message> {
    match key.code {
        KeyCode::Enter => Some(Message::SubmitValue),
        KeyCode::Esc => Some(Message::CancelValue),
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
fn movement_for(key: KeyEvent, page_rows: usize) -> Option<Movement> {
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

tokio::task_local! {
    /// Set while the browser's own task runs. A panic there ends the browser, so the panic hook
    /// restores the terminal for it, and a panic in a call the browser waits for does not.
    static BROWSER_TASK: ();
}

/// Whether a [`Screen`] holds the terminal, which is what tells the panic hook that there is
/// something to restore.
static SCREEN_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Whether a panic outside the browser's task printed its message over the screen, which the
/// next frame then draws whole.
static SCREEN_OVERWRITTEN: AtomicBool = AtomicBool::new(false);

/// The terminal in raw mode on the alternate screen, with bracketed paste on, and its events,
/// until this is dropped. On a panic in the browser's own task, a panic hook restores the
/// terminal before the message prints.
struct Screen {
    terminal: DefaultTerminal,
    /// `None` only while the screen is dropped.
    events: Option<EventStream>,
    /// Whether colour is on, as for the rest of fsq: off with `NO_COLOR` set, for one.
    colour: bool,
}

impl Screen {
    fn enter() -> FsqResult<Self> {
        static PANIC_HOOK: Once = Once::new();
        // One hook for the life of the process: a hook added per `\browse` would stack up, and
        // every later panic would restore the terminal once for each of them.
        PANIC_HOOK.call_once(|| {
            let previous = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                let in_browser_task = BROWSER_TASK.try_with(|_| ()).is_ok();
                if in_browser_task && SCREEN_ACTIVE.swap(false, Ordering::SeqCst) {
                    Self::restore();
                }
                previous(info);
                // Only once the message is out, so that a frame drawn while it prints does not
                // take the flag.
                if !in_browser_task && SCREEN_ACTIVE.load(Ordering::SeqCst) {
                    SCREEN_OVERWRITTEN.store(true, Ordering::SeqCst);
                }
            }));
        });
        SCREEN_ACTIVE.store(true, Ordering::SeqCst);
        match Self::init_terminal() {
            Ok(terminal) => Ok(Self {
                terminal,
                events: Some(EventStream::new()),
                colour: console::colors_enabled(),
            }),
            Err(error) => {
                SCREEN_ACTIVE.store(false, Ordering::SeqCst);
                Self::restore();
                Err(error.into())
            }
        }
    }

    fn init_terminal() -> std::io::Result<DefaultTerminal> {
        enable_raw_mode()?;
        execute!(
            std::io::stdout(),
            EnterAlternateScreen,
            EnableBracketedPaste
        )?;
        Terminal::new(CrosstermBackend::new(std::io::stdout()))
    }

    /// The next key, paste or resize. A terminal that ends its input is an error.
    async fn next_event(&mut self) -> std::io::Result<Event> {
        let events = self
            .events
            .as_mut()
            .expect("the events end only when the screen is dropped");
        events
            .next()
            .await
            .unwrap_or_else(|| Err(std::io::ErrorKind::UnexpectedEof.into()))
    }

    fn draw(&mut self, page: &Page, viewport: &mut Viewport) -> std::io::Result<()> {
        if SCREEN_OVERWRITTEN.swap(false, Ordering::SeqCst) {
            self.terminal.clear()?;
        }
        let now = Instant::now();
        self.terminal.draw(|frame| {
            page.draw(frame, viewport, now);
            if !self.colour {
                draw::drop_hues(frame.buffer_mut());
            }
        })?;
        Ok(())
    }

    /// Puts `text` on the terminal's clipboard, between two frames, with OSC 52, the escape
    /// sequence that asks the terminal to set the system clipboard. It reaches the clipboard of
    /// the machine the terminal runs on, also over SSH, where the terminal allows it.
    fn copy(&mut self, text: &str) -> std::io::Result<()> {
        execute!(
            self.terminal.backend_mut(),
            CopyToClipboard::to_clipboard_from(text)
        )
    }

    /// Runs the editor the environment names on `file`, which has the terminal until it exits,
    /// then takes the terminal back. A variable that does not split into words is the outcome,
    /// before the terminal is handed over.
    fn hand_over(self, file: &EditorFile) -> FsqResult<(Self, FsqResult<EditorOutcome>)> {
        let command = match EditorCommand::from_environment(|name| std::env::var(name).ok()) {
            Ok(command) => command,
            Err(error) => return Ok((self, Err(error))),
        };
        // A listener of SIGINT takes the place of its default action, ending the process, for the
        // rest of the process, so that a Ctrl-C an editor leaves to the terminal does not end
        // fsq. It has to listen before the screen leaves raw mode, where Ctrl-C becomes the
        // signal.
        #[cfg(unix)]
        let _interrupts =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
        #[cfg(windows)]
        let _interrupts = tokio::signal::windows::ctrl_c()?;
        // The editor takes the terminal as a shell hands it over: off the alternate screen, out
        // of raw mode, and with no reader of crossterm's left to take its keys.
        drop(self);
        let outcome = tokio::task::block_in_place(|| command.edit(file));
        Ok((Self::enter()?, outcome))
    }

    fn restore() {
        // ratatui's restore leaves bracketed paste on. A terminal that cannot take this fails
        // that restore too, which reports the error.
        let _ = execute!(std::io::stdout(), DisableBracketedPaste);
        ratatui::restore();
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        // Dropping the stream wakes crossterm's reader, which reedline shares. When the browser
        // read a key last, nothing waits on the reader, so the wake stays queued, and reedline's
        // next prompt takes it for a timeout when it asks where the cursor is, and fails.
        // Reading until nothing is left takes the wake, and with it the keys pressed while the
        // browser was still on screen.
        self.events = None;
        while let Ok(true) = crossterm::event::poll(Duration::ZERO) {
            if crossterm::event::read().is_err() {
                break;
            }
        }
        if SCREEN_ACTIVE.swap(false, Ordering::SeqCst) {
            Self::restore();
        }
    }
}

/// The Firestore calls the browser waits for. A call replaces the call of its kind before it,
/// since the browser only waits for the latest of each.
#[derive(Default)]
struct Calls {
    query: Option<Call<Vec<FirestoreDocument>>>,
    listing: Option<Call<Vec<FirestoreCollectionId>>>,
    databases: Option<Call<DatabaseListing>>,
    /// The client of a database the browser is about to move to, with its ID.
    connecting: Option<Call<(DatabaseId, FirestoreDb)>>,
    write: Option<Call<WriteOutcome>>,
    recursive: Option<RecursiveCall>,
    read: Option<Call<Option<FirestoreDocument>>>,
}

impl Calls {
    fn query(&mut self, db: &FirestoreDb, query: DocumentsQuery) {
        let db = db.clone();
        self.query = Some(Call::spawn(query.request, async move {
            query.documents(&db).await
        }));
    }

    /// Lists the collections under the document `parent`, a full resource name, or under the root
    /// when there is none.
    fn list_collections(&mut self, db: &FirestoreDb, request: RequestId, parent: Option<String>) {
        let db = db.clone();
        self.listing = Some(Call::spawn(request, async move {
            Walk::new(&db).collection_ids(parent.as_deref()).await
        }));
    }

    fn list_databases(&mut self, db: &FirestoreDb, request: RequestId) {
        let db = db.clone();
        self.databases = Some(Call::spawn(request, async move {
            DatabaseListing::read(&db).await
        }));
    }

    fn connect(&mut self, project: &ProjectId, database: DatabaseId, request: RequestId) {
        let project = project.clone();
        self.connecting = Some(Call::spawn(request, async move {
            let client = Connection::client(&project, &database).await?;
            Ok((database, client))
        }));
    }

    fn write(&mut self, db: &FirestoreDb, write: DocumentWrite) {
        let db = db.clone();
        self.write = Some(Call::spawn(
            write.request,
            async move { write.send(&db).await },
        ));
    }

    fn delete_recursively(&mut self, db: &FirestoreDb, delete: RecursiveDelete) {
        let db = db.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let (counts, progress) = mpsc::unbounded();
        let stopped = Arc::clone(&stop);
        let call = Call::spawn(delete.request, async move {
            let count = |deleted| {
                // Fails only once the browser dropped the receiver, and with it the call.
                let _ = counts.unbounded_send(deleted);
            };
            Ok(delete.run(&db, &stopped, count).await)
        });
        self.recursive = Some(RecursiveCall {
            call,
            progress,
            stop,
        });
    }

    fn read_document(&mut self, db: &FirestoreDb, request: RequestId, document: String) {
        let db = db.clone();
        self.read = Some(Call::spawn(request, async move {
            read_document(&db, &document).await
        }));
    }

    fn cancel(&mut self) {
        self.query = None;
        self.listing = None;
        self.databases = None;
        self.connecting = None;
        self.write = None;
        self.read = None;
        if let Some(recursive) = &self.recursive {
            recursive.stop.store(true, Ordering::Relaxed);
        }
    }

    /// The answer of the first pending call to end, which never comes while none is pending.
    async fn answer(&mut self) -> Answer {
        tokio::select! {
            (request, outcome) = Call::ended(&mut self.query) => {
                Answer::Message(Message::DocumentsLoaded { request, outcome })
            }
            (request, outcome) = Call::ended(&mut self.listing) => {
                Answer::Message(Message::CollectionsListed { request, outcome })
            }
            (request, outcome) = Call::ended(&mut self.databases) => {
                Answer::Message(Message::DatabasesListed { request, outcome })
            }
            (request, outcome) = Call::ended(&mut self.connecting) => {
                Answer::Connected { request, outcome }
            }
            (request, outcome) = Call::ended(&mut self.write) => {
                Answer::Message(Message::Written { request, outcome })
            }
            message = RecursiveCall::answer(&mut self.recursive) => Answer::Message(message),
            (request, outcome) = Call::ended(&mut self.read) => {
                Answer::Message(Message::DocumentRead { request, outcome })
            }
        }
    }
}

enum Answer {
    Message(Message),
    /// The client of a database the browser asked to move to, or why there is none. The browser
    /// keeps the client itself, since the page does not hold a connection.
    Connected {
        request: RequestId,
        outcome: FsqResult<(DatabaseId, FirestoreDb)>,
    },
}

/// A Firestore call the browser waits for, stopped when it is dropped.
struct Call<T> {
    request: RequestId,
    task: JoinHandle<FsqResult<T>>,
}

impl<T: Send + 'static> Call<T> {
    fn spawn(
        request: RequestId,
        call: impl Future<Output = FsqResult<T>> + Send + 'static,
    ) -> Self {
        Self {
            request,
            task: tokio::spawn(call),
        }
    }
}

impl<T> Call<T> {
    /// Waits for the call in `slot` to end and empties the slot. Never ends while the slot is
    /// empty.
    async fn ended(slot: &mut Option<Self>) -> (RequestId, FsqResult<T>) {
        let Some(call) = slot else {
            return std::future::pending().await;
        };
        let outcome = call.outcome().await;
        let request = call.request;
        *slot = None;
        (request, outcome)
    }

    /// Waits for the call to end. A call that panicked fails with [`FsqError::CallPanicked`].
    async fn outcome(&mut self) -> FsqResult<T> {
        (&mut self.task)
            .await
            .unwrap_or_else(|error| Err(FsqError::CallPanicked(error)))
    }
}

/// A recursive delete the browser waits for, with the counts of documents it reports as it goes
/// and the flag that stops it between two requests. Dropping it aborts the delete at once, even
/// with a request in flight, whose deletes may still reach Firestore.
struct RecursiveCall {
    call: Call<RecursiveOutcome>,
    progress: UnboundedReceiver<usize>,
    stop: Arc<AtomicBool>,
}

impl RecursiveCall {
    /// The next count the delete in `slot` reports, and once they are all taken, how it ended,
    /// which empties the slot. Never ends while the slot is empty.
    async fn answer(slot: &mut Option<Self>) -> Message {
        let Some(recursive) = slot else {
            return std::future::pending().await;
        };
        let request = recursive.call.request;
        // The delete holds the sender until it ends, so the counts run out only then.
        if let Some(deleted) = recursive.progress.next().await {
            return Message::RecursiveProgress { request, deleted };
        }
        let outcome = recursive.call.outcome().await;
        *slot = None;
        Message::RecursivelyDeleted { request, outcome }
    }
}

impl<T> Drop for Call<T> {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl DocumentsQuery {
    /// Runs the query. Without a filter, a database that refuses pipelines, as a Standard edition
    /// one does, gets the first documents by ID from a listing instead.
    async fn documents(&self, db: &FirestoreDb) -> FsqResult<Vec<FirestoreDocument>> {
        let outcome = db
            .fluent()
            .sql(self.sql())
            .options(FirestoreSqlOptions::read_only())
            .query()
            .await;
        match outcome {
            Err(error) if self.filter.is_empty() && is_failed_precondition(&error) => {
                Walk::new(db)
                    .first_documents(&self.collection, BROWSE_DOCUMENT_LIMIT)
                    .await
            }
            outcome => Ok(outcome?),
        }
    }
}

impl DocumentWrite {
    /// Sends the write. A precondition that does not hold is the outcome [`WriteOutcome::Stale`],
    /// not a failure.
    async fn send(self, db: &FirestoreDb) -> FsqResult<WriteOutcome> {
        let name = DocumentName::split(&self.document);
        let precondition = self.precondition;
        let sent = match self.operation {
            WriteOperation::Update { fields, mask } => {
                let update = db.fluent().update();
                let update = match mask {
                    Some(mask) => update.fields([mask.to_string()]),
                    None => update,
                };
                let document = FirestoreDocument {
                    name: self.document.clone(),
                    fields,
                    create_time: None,
                    update_time: None,
                };
                update
                    .in_col(name.collection_id)
                    .precondition(precondition)
                    .document(document)
                    .execute()
                    .await
                    .map(WriteOutcome::Written)
            }
            WriteOperation::Delete => db
                .fluent()
                .delete()
                .from(name.collection_id)
                .parent(name.parent)
                .precondition(precondition)
                .document_id(name.document_id)
                .execute()
                .await
                .map(|()| WriteOutcome::Deleted),
        };
        match sent {
            Err(error) if is_failed_precondition(&error) || is_existing_document(&error) => {
                Ok(WriteOutcome::Stale)
            }
            sent => Ok(sent?),
        }
    }
}

/// The document named `document`, a full resource name, as stored now, `None` when it does not
/// exist.
async fn read_document(db: &FirestoreDb, document: &str) -> FsqResult<Option<FirestoreDocument>> {
    let name = DocumentName::split(document);
    Ok(db
        .fluent()
        .select()
        .by_id_in(name.collection_id)
        .parent(name.parent)
        .one(name.document_id)
        .await?)
}

/// The full resource name of a document, in the parts the firestore crate's calls take it in.
struct DocumentName<'a> {
    /// The documents path of the database, or the full resource name of the document the
    /// collection is under.
    parent: &'a str,
    collection_id: &'a str,
    document_id: &'a str,
}

impl<'a> DocumentName<'a> {
    fn split(name: &'a str) -> Self {
        let (collection, document_id) = name
            .rsplit_once('/')
            .expect("Firestore names a document <parent>/<collection ID>/<document ID>");
        let (parent, collection_id) = collection
            .rsplit_once('/')
            .expect("Firestore names a document <parent>/<collection ID>/<document ID>");
        Self {
            parent,
            collection_id,
            document_id,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browse::databases::tests::listing;
    use crate::browse::fixtures::{
        books, browser_of, field_path, firestore_error, opened, save, stored, READ_AT,
    };
    #[cfg(feature = "ci-live")]
    use crate::browse::fixtures::{live_collection, point_at};
    use crate::browse::state::{Load, Pane};
    use crate::browse::write::{Change, Confirmation, Edit};
    use crate::render::fixtures::DOCUMENTS_PATH;
    use crate::render::fixtures::{document, draft, dune, value};
    use firestore::gcloud_sdk::google::firestore::v1::value::ValueType;
    use ratatui::backend::TestBackend;
    use std::time::Duration;

    /// A browser of `books` that has read `documents`, and the viewport of a frame of it at
    /// 80 by 24, which sizes its pages.
    fn on_screen(documents: Vec<FirestoreDocument>) -> (Browser, Viewport) {
        let browser = browser_of("books", "", documents);
        let mut viewport = Viewport::default();
        drawn(&browser, &mut viewport);
        (browser, viewport)
    }

    fn drawn(browser: &Browser, viewport: &mut Viewport) {
        Terminal::new(TestBackend::new(80, 24))
            .expect("a test terminal")
            .draw(|frame| browser.draw(frame, viewport, Instant::now()))
            .expect("a frame");
    }

    fn press(browser: &mut Browser, viewport: &mut Viewport, code: KeyCode) -> Option<Effect> {
        press_with(browser, viewport, code, KeyModifiers::NONE)
    }

    fn press_with(
        browser: &mut Browser,
        viewport: &mut Viewport,
        code: KeyCode,
        modifiers: KeyModifiers,
    ) -> Option<Effect> {
        let effect = pressed(browser, viewport, KeyEvent::new(code, modifiers));
        drawn(browser, viewport);
        effect
    }

    fn selected(browser: &Browser) -> usize {
        browser.level().selected()
    }

    /// How many rows the tree of the selected document shows.
    fn tree_rows(browser: &Browser) -> usize {
        let level = browser.level();
        let document = level.selected_document().expect("a document");
        level.tree().rows(document).len()
    }

    #[test]
    fn g_and_shift_g_go_to_the_first_and_the_last_row() {
        let (mut browser, mut viewport) = on_screen(books(30));

        press(&mut browser, &mut viewport, KeyCode::Char('G'));
        assert_eq!(selected(&browser), 29);
        press(&mut browser, &mut viewport, KeyCode::Char('g'));
        assert_eq!(selected(&browser), 0);
    }

    #[test]
    fn ctrl_d_and_ctrl_u_move_half_a_page() {
        let (mut browser, mut viewport) = on_screen(books(30));
        let half_page = viewport.page_rows() / 2;
        assert!(half_page > 1);

        press_with(
            &mut browser,
            &mut viewport,
            KeyCode::Char('d'),
            KeyModifiers::CONTROL,
        );
        assert_eq!(selected(&browser), half_page);
        press_with(
            &mut browser,
            &mut viewport,
            KeyCode::Char('d'),
            KeyModifiers::CONTROL,
        );
        press_with(
            &mut browser,
            &mut viewport,
            KeyCode::Char('u'),
            KeyModifiers::CONTROL,
        );
        assert_eq!(selected(&browser), half_page);
    }

    #[test]
    fn space_opens_and_closes_the_map_under_the_cursor() {
        let (mut browser, mut viewport) = on_screen(vec![dune()]);
        press(&mut browser, &mut viewport, KeyCode::Tab);
        let collapsed = tree_rows(&browser);

        press(&mut browser, &mut viewport, KeyCode::Char(' '));
        let expanded = tree_rows(&browser);
        press(&mut browser, &mut viewport, KeyCode::Char(' '));

        assert_eq!(expanded, collapsed + 2);
        assert_eq!(tree_rows(&browser), collapsed);
    }

    #[test]
    fn left_in_the_documents_goes_up_a_level() {
        let (mut browser, mut viewport) = on_screen(vec![draft(), dune()]);
        press(&mut browser, &mut viewport, KeyCode::Down);
        press(&mut browser, &mut viewport, KeyCode::Right);
        press(&mut browser, &mut viewport, KeyCode::Char('G'));
        let Some(Effect::ListSubcollections { request, .. }) =
            press(&mut browser, &mut viewport, KeyCode::Right)
        else {
            panic!("no listing")
        };
        browser.update(Message::CollectionsListed {
            request,
            outcome: Ok(vec!["reviews".parse().expect("a collection ID")]),
        });
        press(&mut browser, &mut viewport, KeyCode::Char('G'));
        press(&mut browser, &mut viewport, KeyCode::Right);
        assert!(browser.can_go_back());
        assert_eq!(browser.focus(), Pane::Documents);

        let up = press(&mut browser, &mut viewport, KeyCode::Left);

        assert_eq!(up, Some(Effect::Cancel));
        assert_eq!(selected(&browser), 1);
        press(&mut browser, &mut viewport, KeyCode::Tab);
        assert_eq!(browser.focus(), Pane::Documents);
        assert_eq!(
            press(&mut browser, &mut viewport, KeyCode::Left),
            Some(Effect::BackToCollections)
        );
    }

    fn parsed_target(arguments: &[&str]) -> Result<BrowseTarget, clap::Error> {
        let arguments = [&["browse"], arguments].concat();
        match crate::args::CliArgs::parse_command(&arguments)? {
            Some(crate::args::CliCommand::Browse(target)) => Ok(target),
            other => panic!("not a browse: {other:?}"),
        }
    }

    #[test]
    fn the_collection_is_optional_but_the_filter_needs_one() {
        assert_eq!(parsed_target(&[]).expect("a target").collection, None);
        assert_eq!(
            parsed_target(&["books", "--filter", "LIMIT 5"])
                .expect("a target")
                .collection,
            Some("books".parse().expect("a collection path"))
        );
        assert!(parsed_target(&["--filter", "LIMIT 5"]).is_err());
    }

    /// A page of the list of the collections `ids`, listed, with the cursor on the first.
    fn listing_of(ids: &[&str]) -> Page {
        let (mut list, Effect::ListRootCollections { request }) = Collections::open(DOCUMENTS_PATH)
        else {
            panic!("no listing")
        };
        list.update(Message::CollectionsListed {
            request,
            outcome: Ok(ids
                .iter()
                .map(|id| id.parse().expect("a collection ID"))
                .collect()),
        });
        Page::Collections(list)
    }

    fn choose(page: &mut Page, history: &mut FilterHistory, viewport: &mut Viewport, id: &str) {
        let Some(effect) = page.update(Message::Open) else {
            panic!("nothing opens")
        };
        assert_eq!(
            effect,
            Effect::OpenCollection(id.parse().expect("a collection path"))
        );
        let Some(Effect::Query(query)) =
            page.open_collection(id.parse().expect("a path"), history, viewport)
        else {
            panic!("no query")
        };
        assert_eq!(query.collection.to_string(), id);
    }

    #[test]
    fn going_up_from_a_chosen_collection_returns_to_the_list_where_it_was_left() {
        let mut page = listing_of(&["authors", "books", "orders"]);
        page.update(Message::Move(Movement::Down(1)));
        choose(
            &mut page,
            &mut FilterHistory::default(),
            &mut Viewport::default(),
            "books",
        );
        assert!(matches!(page, Page::Browsing { .. }));

        assert_eq!(
            page.update(Message::Collapse),
            Some(Effect::BackToCollections)
        );
        assert_eq!(
            page.back_to_collections(&mut FilterHistory::default(), &mut Viewport::default()),
            None
        );

        assert!(matches!(page, Page::Collections(_)));
        assert_eq!(
            page.update(Message::Open),
            Some(Effect::OpenCollection("books".parse().expect("a path")))
        );
    }

    #[test]
    fn going_up_to_a_list_that_was_still_being_read_reads_it_again() {
        let mut page = listing_of(&["authors", "books"]);
        page.update(Message::Reload);
        choose(
            &mut page,
            &mut FilterHistory::default(),
            &mut Viewport::default(),
            "authors",
        );
        page.update(Message::Collapse);

        let Some(Effect::ListRootCollections { request }) =
            page.back_to_collections(&mut FilterHistory::default(), &mut Viewport::default())
        else {
            panic!("no listing")
        };

        assert!(page.is_waiting());
        page.update(Message::CollectionsListed {
            request,
            outcome: Ok(vec!["authors".parse().expect("a collection ID")]),
        });
        assert!(!page.is_waiting());
        assert_eq!(shown_by(&page), ["authors"]);
    }

    #[test]
    fn going_up_from_a_named_collection_lists_the_root_collections_with_the_cursor_on_it() {
        let (browser, _) = opened("orders", "");
        let mut page = Page::Browsing {
            browser: Box::new(browser),
            list: None,
        };

        assert_eq!(
            page.update(Message::Collapse),
            Some(Effect::BackToCollections)
        );
        let Some(Effect::ListRootCollections { request }) =
            page.back_to_collections(&mut FilterHistory::default(), &mut Viewport::default())
        else {
            panic!("no listing")
        };
        assert!(page.is_waiting());
        page.update(Message::CollectionsListed {
            request,
            outcome: Ok(["authors", "books", "orders", "reviews"]
                .iter()
                .map(|id| id.parse().expect("a collection ID"))
                .collect()),
        });

        assert_eq!(
            page.update(Message::Open),
            Some(Effect::OpenCollection("orders".parse().expect("a path")))
        );
    }

    /// The text of a frame of `page` drawn at `now`.
    fn text_of(page: &Page, viewport: &mut Viewport, now: Instant) -> String {
        let mut terminal = Terminal::new(TestBackend::new(70, 12)).expect("a test terminal");
        terminal
            .draw(|frame| page.draw(frame, viewport, now))
            .expect("a frame");
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    #[test]
    fn a_wait_for_the_documents_of_a_collection_left_does_not_pass_for_the_wait_of_the_next() {
        let mut page = listing_of(&["books", "orders"]);
        let mut viewport = Viewport::default();
        let start = Instant::now();
        choose(
            &mut page,
            &mut FilterHistory::default(),
            &mut viewport,
            "books",
        );
        text_of(&page, &mut viewport, start);
        page.update(Message::Collapse);
        page.back_to_collections(&mut FilterHistory::default(), &mut viewport);
        page.update(Message::Move(Movement::Down(1)));
        choose(
            &mut page,
            &mut FilterHistory::default(),
            &mut viewport,
            "orders",
        );

        let later = text_of(&page, &mut viewport, start + Duration::from_secs(41));

        assert!(later.contains("loading"), "{later}");
        assert!(!later.contains("41 s"), "{later}");
    }

    #[test]
    fn a_wait_for_a_list_left_does_not_pass_for_the_wait_of_the_next() {
        let mut page = listing_of(&["books"]);
        let mut viewport = Viewport::default();
        let start = Instant::now();
        page.update(Message::Reload);
        text_of(&page, &mut viewport, start);

        go_up_to_databases(&mut page, &mut viewport, "(default)", &["(default)"]);
        page.update(Message::Reload);
        let later = text_of(&page, &mut viewport, start + Duration::from_secs(3));

        assert!(later.contains("listing"), "{later}");
        assert!(!later.contains("3 s"), "{later}");
    }

    fn list_key(page: &mut Page, code: KeyCode) -> Option<Effect> {
        page.pressed(
            &mut Viewport::default(),
            KeyEvent::new(code, KeyModifiers::NONE),
        )
    }

    #[test]
    fn in_the_list_question_mark_shows_the_keys_and_esc_closes_them() {
        let mut page = listing_of(&["books"]);

        assert_eq!(list_key(&mut page, KeyCode::Char('?')), None);
        let Page::Collections(collections) = &page else {
            panic!("no list")
        };
        assert_eq!(collections.mode(), Mode::Popup);

        list_key(&mut page, KeyCode::Esc);
        let Page::Collections(collections) = &page else {
            panic!("no list")
        };
        assert_eq!(collections.mode(), Mode::Panes);
    }

    fn shown_by(page: &Page) -> Vec<String> {
        let Page::Collections(list) = page else {
            panic!("no list")
        };
        list.list()
            .shown()
            .iter()
            .map(|id| id.to_string())
            .collect()
    }

    #[test]
    fn in_the_list_slash_narrows_by_typing_and_every_letter_is_text_until_enter() {
        let mut page = listing_of(&["authors", "books", "quotes"]);

        assert_eq!(list_key(&mut page, KeyCode::Char('/')), None);
        for letter in ['q', 'u', 'o'] {
            assert_eq!(list_key(&mut page, KeyCode::Char(letter)), None);
        }
        assert_eq!(shown_by(&page), ["quotes"]);

        list_key(&mut page, KeyCode::Enter);
        assert_eq!(
            list_key(&mut page, KeyCode::Enter),
            Some(Effect::OpenCollection("quotes".parse().expect("a path")))
        );
    }

    #[test]
    fn in_the_list_esc_clears_the_narrowing_and_up_and_down_move_while_typing() {
        let mut page = listing_of(&["authors", "books", "orders"]);
        list_key(&mut page, KeyCode::Char('/'));
        list_key(&mut page, KeyCode::Char('r'));
        assert_eq!(shown_by(&page), ["authors", "orders"]);
        list_key(&mut page, KeyCode::Down);

        list_key(&mut page, KeyCode::Esc);

        assert_eq!(shown_by(&page), ["authors", "books", "orders"]);
        assert_eq!(
            list_key(&mut page, KeyCode::Enter),
            Some(Effect::OpenCollection("orders".parse().expect("a path")))
        );
    }

    #[test]
    fn the_filters_that_ran_are_recalled_by_the_next_collection_opened_from_the_list() {
        let mut history = FilterHistory::default();
        let mut page = listing_of(&["books", "orders"]);
        choose(&mut page, &mut history, &mut Viewport::default(), "books");
        let Page::Browsing { browser, .. } = &mut page else {
            panic!("no browser")
        };
        browser.update(Message::EditFilter);
        browser.update(Message::Paste("WHERE pages > 100".to_string()));
        let Some(Effect::Query(query)) = browser.update(Message::RunFilter) else {
            panic!("no query")
        };
        browser.update(Message::DocumentsLoaded {
            request: query.request,
            outcome: Ok(vec![]),
        });
        page.update(Message::Collapse);
        page.back_to_collections(&mut history, &mut Viewport::default());
        page.update(Message::Move(Movement::Down(1)));

        choose(&mut page, &mut history, &mut Viewport::default(), "orders");
        let Page::Browsing { browser, .. } = &mut page else {
            panic!("no browser")
        };
        browser.update(Message::EditFilter);
        browser.update(Message::Recall(Recall::Older));

        assert_eq!(
            browser.filter_editor().map(|editor| editor.line().text()),
            Some("WHERE pages > 100")
        );
    }

    /// Goes up from the list of collections `page` shows to the databases of `latestbit` on
    /// `current`, and lists `ids`.
    fn go_up_to_databases(page: &mut Page, viewport: &mut Viewport, current: &str, ids: &[&str]) {
        assert_eq!(
            page.update(Message::Collapse),
            Some(Effect::BackToDatabases)
        );
        let Some(Effect::ListDatabases { request }) = page.back_to_databases(
            ProjectId::from("latestbit"),
            DatabaseId::from(current),
            viewport,
        ) else {
            panic!("no listing")
        };
        page.update(Message::DatabasesListed {
            request,
            outcome: Ok(listing(ids)),
        });
    }

    #[test]
    fn going_up_from_the_list_of_collections_returns_to_the_databases_with_the_cursor_on_the_current_one(
    ) {
        let mut page = listing_of(&["books"]);

        go_up_to_databases(
            &mut page,
            &mut Viewport::default(),
            "orders",
            &["(default)", "orders", "stock"],
        );

        assert!(matches!(page, Page::Databases(_)));
        let Some(Effect::OpenDatabase { database, .. }) = page.update(Message::Open) else {
            panic!("no database opened")
        };
        assert_eq!(database, DatabaseId::from("orders"));
    }

    #[test]
    fn opening_a_database_lists_its_collections_and_ignores_a_client_nobody_waits_for() {
        const ORDERS_DOCUMENTS: &str = "projects/latestbit/databases/orders/documents";
        let mut page = listing_of(&["books"]);
        go_up_to_databases(
            &mut page,
            &mut Viewport::default(),
            "(default)",
            &["(default)", "orders"],
        );
        let Some(Effect::OpenDatabase { request, .. }) = page.update(Message::Open) else {
            panic!("no database opened")
        };

        assert_eq!(
            page.open_database(
                ORDERS_DOCUMENTS,
                request.following(),
                &mut FilterHistory::default(),
                &mut Viewport::default()
            ),
            None
        );
        assert!(matches!(page, Page::Databases(_)));
        let listing = page.open_database(
            ORDERS_DOCUMENTS,
            request,
            &mut FilterHistory::default(),
            &mut Viewport::default(),
        );

        assert!(matches!(listing, Some(Effect::ListRootCollections { .. })));
        let Page::Collections(list) = &page else {
            panic!("no list of collections")
        };
        assert_eq!(list.documents_path(), ORDERS_DOCUMENTS);
    }

    #[test]
    fn the_filters_that_ran_go_back_to_the_history_when_the_browser_closes() {
        let mut history = FilterHistory::default();
        let mut page = listing_of(&["books"]);
        choose(&mut page, &mut history, &mut Viewport::default(), "books");
        let Page::Browsing { browser, .. } = &mut page else {
            panic!("no browser")
        };
        browser.update(Message::EditFilter);
        browser.update(Message::Paste("WHERE pages > 100".to_string()));
        let Some(Effect::Query(query)) = browser.update(Message::RunFilter) else {
            panic!("no query")
        };
        browser.update(Message::DocumentsLoaded {
            request: query.request,
            outcome: Ok(vec![]),
        });

        page.return_history(&mut history);

        let (mut next, _) = Browser::open(
            "orders".parse().expect("a path"),
            FilterTail::default(),
            DOCUMENTS_PATH,
            history,
        );
        next.update(Message::EditFilter);
        next.update(Message::Recall(Recall::Older));
        assert_eq!(
            next.filter_editor().map(|editor| editor.line().text()),
            Some("WHERE pages > 100")
        );
    }

    #[test]
    fn a_database_chosen_after_a_missing_one_opens_the_collection_asked_for_with_its_filter() {
        let (mut databases, Effect::ListDatabases { request }) = Databases::missing(
            ProjectId::from("latestbit"),
            firestore_error("The database no-such-db does not exist"),
            BrowseTarget {
                collection: Some("books".parse().expect("a path")),
                filter: FilterTail::from("WHERE pages > 100"),
            },
        ) else {
            panic!("no listing")
        };
        databases.update(Message::DatabasesListed {
            request,
            outcome: Ok(listing(&["(default)"])),
        });
        let mut page = Page::Databases(Box::new(databases));
        let Some(Effect::OpenDatabase { request, .. }) = page.update(Message::Open) else {
            panic!("no database opened")
        };

        let query = page.open_database(
            DOCUMENTS_PATH,
            request,
            &mut FilterHistory::default(),
            &mut Viewport::default(),
        );

        let Some(Effect::Query(query)) = query else {
            panic!("no query: {query:?}")
        };
        assert_eq!(query.collection.to_string(), "books");
        assert_eq!(query.filter.to_string(), "WHERE pages > 100");
        assert!(matches!(page, Page::Browsing { list: None, .. }));
    }

    #[test]
    fn the_filters_that_ran_survive_a_visit_to_the_databases() {
        let mut history = FilterHistory::default();
        let mut page = listing_of(&["books"]);
        choose(&mut page, &mut history, &mut Viewport::default(), "books");
        let Page::Browsing { browser, .. } = &mut page else {
            panic!("no browser")
        };
        browser.update(Message::EditFilter);
        browser.update(Message::Paste("WHERE pages > 100".to_string()));
        let Some(Effect::Query(query)) = browser.update(Message::RunFilter) else {
            panic!("no query")
        };
        browser.update(Message::DocumentsLoaded {
            request: query.request,
            outcome: Ok(vec![]),
        });
        page.update(Message::Collapse);
        page.back_to_collections(&mut history, &mut Viewport::default());
        go_up_to_databases(
            &mut page,
            &mut Viewport::default(),
            "(default)",
            &["(default)"],
        );
        let Some(Effect::OpenDatabase { request, .. }) = page.update(Message::Open) else {
            panic!("no database opened")
        };
        let Some(Effect::ListRootCollections { request }) = page.open_database(
            DOCUMENTS_PATH,
            request,
            &mut history,
            &mut Viewport::default(),
        ) else {
            panic!("no listing")
        };
        page.update(Message::CollectionsListed {
            request,
            outcome: Ok(vec!["books".parse().expect("a collection ID")]),
        });
        choose(&mut page, &mut history, &mut Viewport::default(), "books");
        let Page::Browsing { browser, .. } = &mut page else {
            panic!("no browser")
        };
        browser.update(Message::EditFilter);
        browser.update(Message::Recall(Recall::Older));

        assert_eq!(
            browser.filter_editor().map(|editor| editor.line().text()),
            Some("WHERE pages > 100")
        );
    }

    #[test]
    fn r_reads_the_documents_again_with_their_filter_and_keeps_the_selected_one() {
        let (mut browser, mut viewport) = on_screen(vec![draft(), dune()]);
        press(&mut browser, &mut viewport, KeyCode::Down);
        press(&mut browser, &mut viewport, KeyCode::Right);
        press(&mut browser, &mut viewport, KeyCode::Right);
        let expanded = tree_rows(&browser);

        let Some(Effect::Query(query)) = press(&mut browser, &mut viewport, KeyCode::Char('r'))
        else {
            panic!("no query")
        };
        browser.update(Message::DocumentsLoaded {
            request: query.request,
            outcome: Ok(vec![document("prologue", Vec::new()), draft(), dune()]),
        });

        assert_eq!(query.filter, FilterTail::default());
        assert_eq!(selected(&browser), 2);
        assert_eq!(tree_rows(&browser), expanded);
    }

    #[test]
    fn the_keys_of_the_panes_type_into_the_filter_editor() {
        let (mut browser, mut viewport) = on_screen(vec![draft(), dune()]);
        press(&mut browser, &mut viewport, KeyCode::Char('/'));

        for typed in ['g', 'G', ' ', 'r', '?', 'q', 'j', 'l', 'y', 'Y', 'f'] {
            assert_eq!(
                press(&mut browser, &mut viewport, KeyCode::Char(typed)),
                None
            );
        }

        assert_eq!(
            browser.filter_editor().map(|editor| editor.line().text()),
            Some("gG r?qjlyYf")
        );
        assert_eq!(selected(&browser), 0);
        assert!(browser.popup().is_none());
    }

    #[test]
    fn a_letter_with_ctrl_is_not_the_letter_in_the_panes_and_the_popup() {
        let (mut browser, mut viewport) = on_screen(vec![dune()]);
        press(&mut browser, &mut viewport, KeyCode::Tab);

        for letter in ['q', 'r', 'y', 'f', 'l', '/'] {
            assert_eq!(
                press_with(
                    &mut browser,
                    &mut viewport,
                    KeyCode::Char(letter),
                    KeyModifiers::CONTROL
                ),
                None,
                "Ctrl-{letter}"
            );
        }
        assert!(browser.filter_editor().is_none());
        assert_eq!(tree_rows(&browser), dune().fields.len() + 1);
        press(&mut browser, &mut viewport, KeyCode::Enter);
        press(&mut browser, &mut viewport, KeyCode::Enter);
        assert!(browser.popup().is_some());
        assert_eq!(
            press_with(
                &mut browser,
                &mut viewport,
                KeyCode::Char('y'),
                KeyModifiers::CONTROL
            ),
            None
        );
    }

    /// The text `effect` puts on the clipboard.
    fn copied_text(effect: Option<Effect>) -> String {
        let Some(Effect::Copy { text, .. }) = effect else {
            panic!("no copy: {effect:?}")
        };
        text
    }

    #[test]
    fn y_copies_a_map_as_tagged_json_and_a_string_as_its_text() {
        let (mut browser, mut viewport) = on_screen(vec![dune()]);
        assert_eq!(press(&mut browser, &mut viewport, KeyCode::Char('y')), None);
        press(&mut browser, &mut viewport, KeyCode::Tab);

        let address = press(&mut browser, &mut viewport, KeyCode::Char('y'));
        press(&mut browser, &mut viewport, KeyCode::Right);
        press(&mut browser, &mut viewport, KeyCode::Down);
        let city = press(&mut browser, &mut viewport, KeyCode::Char('y'));

        assert_eq!(copied_text(address), r#"{"city":"London","zip":"N1 9GU"}"#);
        assert_eq!(copied_text(city), "London");
    }

    #[test]
    fn shift_y_copies_the_path_the_tree_border_shows_and_the_popup_copies_too() {
        let (mut browser, mut viewport) = on_screen(vec![dune()]);
        press(&mut browser, &mut viewport, KeyCode::Tab);
        press(&mut browser, &mut viewport, KeyCode::Right);
        press(&mut browser, &mut viewport, KeyCode::Down);
        let city = press(&mut browser, &mut viewport, KeyCode::Char('Y'));
        press(&mut browser, &mut viewport, KeyCode::Up);
        press(&mut browser, &mut viewport, KeyCode::Left);
        press(&mut browser, &mut viewport, KeyCode::Down);
        press(&mut browser, &mut viewport, KeyCode::Down);
        press(&mut browser, &mut viewport, KeyCode::Enter);
        let popup_path = press(&mut browser, &mut viewport, KeyCode::Char('Y'));
        let popup_value = press(&mut browser, &mut viewport, KeyCode::Char('y'));

        assert_eq!(copied_text(city), "address.city");
        assert_eq!(copied_text(popup_path), "blurb");
        assert_eq!(
            copied_text(popup_value),
            "A desert planet, a spice that extends life,\nand a duke's son"
        );
    }

    #[test]
    fn f_opens_the_editor_with_a_where_on_a_leaf_and_does_nothing_on_a_map() {
        let (mut browser, mut viewport) = on_screen(vec![dune()]);
        press(&mut browser, &mut viewport, KeyCode::Tab);

        press(&mut browser, &mut viewport, KeyCode::Char('f'));
        assert!(browser.filter_editor().is_none());
        for _ in 0..6 {
            press(&mut browser, &mut viewport, KeyCode::Down);
        }
        press(&mut browser, &mut viewport, KeyCode::Char('f'));

        assert_eq!(
            browser.filter_editor().map(|editor| editor.line().text()),
            Some("WHERE pages = 412")
        );
    }

    async fn panicking_query() -> FsqResult<Vec<FirestoreDocument>> {
        panic!("a bug in the query")
    }

    #[tokio::test]
    async fn a_call_that_panics_fails_its_load() {
        let (mut browser, query) = opened("books", "");
        let mut calls = Calls {
            query: Some(Call::spawn(query.request, panicking_query())),
            ..Calls::default()
        };

        let answer = tokio::time::timeout(Duration::from_secs(5), calls.answer())
            .await
            .expect("an answer from the call");
        let Answer::Message(answer) = answer else {
            panic!("a call of the browser's own")
        };
        browser.update(answer);

        assert!(matches!(
            browser.level().load(),
            Load::Failed {
                error: FsqError::CallPanicked(_),
                ..
            }
        ));
    }

    #[test]
    fn e_d_y_n_and_esc_edit_delete_write_and_discard() {
        let (mut browser, mut viewport) = on_screen(vec![stored(dune(), READ_AT)]);
        press(&mut browser, &mut viewport, KeyCode::Tab);
        press(&mut browser, &mut viewport, KeyCode::Char('G'));
        press(&mut browser, &mut viewport, KeyCode::Up);
        press(&mut browser, &mut viewport, KeyCode::Char('e'));
        assert_eq!(browser.mode(), Mode::ValueEditor);
        press(&mut browser, &mut viewport, KeyCode::Char('!'));
        press(&mut browser, &mut viewport, KeyCode::Enter);
        assert_eq!(browser.mode(), Mode::Confirmation);
        press(&mut browser, &mut viewport, KeyCode::Char('e'));
        assert_eq!(browser.mode(), Mode::ValueEditor);
        press(&mut browser, &mut viewport, KeyCode::Esc);
        assert_eq!(browser.mode(), Mode::Panes);

        for discard in [KeyCode::Char('n'), KeyCode::Esc] {
            press(&mut browser, &mut viewport, KeyCode::Char('d'));
            assert_eq!(browser.mode(), Mode::Confirmation);
            assert_eq!(press(&mut browser, &mut viewport, discard), None);
            assert_eq!(browser.mode(), Mode::Panes);
        }
        press(&mut browser, &mut viewport, KeyCode::Char('d'));
        let written = press(&mut browser, &mut viewport, KeyCode::Char('y'));

        assert!(matches!(written, Some(Effect::Write(_))), "{written:?}");
    }

    #[test]
    fn e_on_a_number_edits_it_as_a_number_of_the_type_of_its_field() {
        let (mut browser, mut viewport) = on_screen(vec![stored(dune(), READ_AT)]);
        press(&mut browser, &mut viewport, KeyCode::Tab);
        let mut changes = Vec::new();
        for (row, typed) in [(6, "500"), (8, "4")] {
            press(&mut browser, &mut viewport, KeyCode::Char('g'));
            for _ in 0..row {
                press(&mut browser, &mut viewport, KeyCode::Down);
            }
            press(&mut browser, &mut viewport, KeyCode::Char('e'));
            press_with(
                &mut browser,
                &mut viewport,
                KeyCode::Char('u'),
                KeyModifiers::CONTROL,
            );
            for typed in typed.chars() {
                press(&mut browser, &mut viewport, KeyCode::Char(typed));
            }
            press(&mut browser, &mut viewport, KeyCode::Enter);
            changes.push(
                browser
                    .edit()
                    .and_then(Edit::confirmation)
                    .map(Confirmation::change)
                    .cloned(),
            );
            press(&mut browser, &mut viewport, KeyCode::Char('n'));
        }

        assert_eq!(
            changes,
            [
                Some(Change::Field {
                    path: field_path(&["pages"]).mask().expect("a top-level field"),
                    value: Some(value(ValueType::IntegerValue(500))),
                }),
                Some(Change::Field {
                    path: field_path(&["rating"]).mask().expect("a top-level field"),
                    value: Some(value(ValueType::DoubleValue(4.0))),
                }),
            ]
        );
    }

    #[test]
    fn e_in_the_popup_of_a_value_opens_the_editor_on_it() {
        let (mut browser, mut viewport) = on_screen(vec![stored(dune(), READ_AT)]);
        press(&mut browser, &mut viewport, KeyCode::Tab);
        for _ in 0..6 {
            press(&mut browser, &mut viewport, KeyCode::Down);
        }
        press(&mut browser, &mut viewport, KeyCode::Enter);
        assert_eq!(browser.mode(), Mode::Popup);

        press(&mut browser, &mut viewport, KeyCode::Char('e'));

        assert_eq!(browser.mode(), Mode::ValueEditor);
        assert!(browser.popup().is_none());
        assert_eq!(
            browser
                .edit()
                .and_then(Edit::value_editor)
                .map(|editor| editor.line().text()),
            Some("412")
        );
    }

    #[test]
    fn d_in_the_popup_of_a_value_asks_to_delete_its_field() {
        let (mut browser, mut viewport) = on_screen(vec![stored(dune(), READ_AT)]);
        press(&mut browser, &mut viewport, KeyCode::Tab);
        for _ in 0..6 {
            press(&mut browser, &mut viewport, KeyCode::Down);
        }
        press(&mut browser, &mut viewport, KeyCode::Enter);

        press(&mut browser, &mut viewport, KeyCode::Char('d'));

        assert_eq!(browser.mode(), Mode::Confirmation);
        assert!(browser.popup().is_none());
        assert_eq!(
            browser
                .edit()
                .and_then(Edit::confirmation)
                .map(Confirmation::change),
            Some(&Change::Field {
                path: field_path(&["pages"]).mask().expect("a top-level field"),
                value: None,
            })
        );
    }

    fn opens_the_editor(effect: Option<Effect>) -> bool {
        matches!(effect, Some(Effect::OpenEditor(_)))
    }

    #[test]
    fn shift_e_opens_the_external_editor_from_the_tree_and_the_popup_and_e_and_n_answer_its_error()
    {
        let (mut browser, mut viewport) = on_screen(vec![stored(dune(), READ_AT)]);
        press(&mut browser, &mut viewport, KeyCode::Tab);

        assert!(opens_the_editor(press(
            &mut browser,
            &mut viewport,
            KeyCode::Char('E')
        )));
        save(&mut browser, "{");
        assert_eq!(browser.mode(), Mode::ExternalEditor);
        assert!(opens_the_editor(press(
            &mut browser,
            &mut viewport,
            KeyCode::Char('e')
        )));
        save(&mut browser, "{");
        press(&mut browser, &mut viewport, KeyCode::Char('n'));
        assert_eq!(browser.mode(), Mode::Panes);
        press(&mut browser, &mut viewport, KeyCode::Enter);
        press(&mut browser, &mut viewport, KeyCode::Enter);
        assert_eq!(browser.mode(), Mode::Popup);

        let from_popup = press(&mut browser, &mut viewport, KeyCode::Char('E'));

        assert!(opens_the_editor(from_popup));
        assert!(browser.popup().is_none());
    }

    #[test]
    fn esc_at_each_step_of_a_new_field_writes_nothing() {
        let name = [KeyCode::Char('a')];
        let field_type = [KeyCode::Char('a'), KeyCode::Char('n'), KeyCode::Enter];
        let integer = [&field_type[..], &[KeyCode::Down, KeyCode::Enter]].concat();
        let confirmation = [&integer[..], &[KeyCode::Char('7'), KeyCode::Enter]].concat();
        let steps = [
            (&name[..], Mode::FieldName),
            (&field_type[..], Mode::FieldType),
            (&integer[..], Mode::ValueEditor),
            (&confirmation[..], Mode::Confirmation),
        ];

        for (keys, step) in steps {
            let (mut browser, mut viewport) = on_screen(vec![stored(dune(), READ_AT)]);
            press(&mut browser, &mut viewport, KeyCode::Tab);
            let effects: Vec<_> = keys
                .iter()
                .map(|key| press(&mut browser, &mut viewport, *key))
                .collect();
            let reached = browser.mode();

            let escaped = press(&mut browser, &mut viewport, KeyCode::Esc);

            assert_eq!(reached, step);
            assert!(effects.iter().all(Option::is_none), "{step:?}: {effects:?}");
            assert_eq!(escaped, None, "{step:?}");
            assert_eq!(browser.mode(), Mode::Panes, "{step:?}");
            assert!(browser.edit().is_none() && browser.new_field().is_none());
        }
    }

    #[test]
    fn shift_r_at_the_delete_of_a_document_deletes_it_recursively_only_with_subcollections() {
        for (collection_ids, recursive) in [(Vec::new(), false), (vec!["orders"], true)] {
            let (mut browser, mut viewport) = on_screen(vec![stored(dune(), READ_AT)]);
            let Some(Effect::ListSubcollections { request, .. }) =
                press(&mut browser, &mut viewport, KeyCode::Char('d'))
            else {
                panic!("no listing")
            };
            browser.update(Message::CollectionsListed {
                request,
                outcome: Ok(collection_ids
                    .iter()
                    .map(|id| id.parse().expect("a collection ID"))
                    .collect()),
            });

            let effect = press_with(
                &mut browser,
                &mut viewport,
                KeyCode::Char('R'),
                KeyModifiers::SHIFT,
            );

            assert_eq!(
                matches!(effect, Some(Effect::DeleteRecursively(_))),
                recursive,
                "{collection_ids:?}: {effect:?}"
            );
            assert_eq!(browser.mode(), Mode::Confirmation);
        }
    }

    #[cfg(feature = "ci-live")]
    #[tokio::test]
    async fn a_write_over_a_document_changed_since_it_was_read_is_stale_and_writes_nothing() {
        use crate::browse::fixtures::field_path;
        use crate::browse::write::{Change, Edit};
        use crate::render::fixtures::string;

        let (db, collection) = live_collection("stale").await;
        let name = format!("{}/{collection}/dune", db.get_documents_path());
        let dune = |title: &str| FirestoreDocument {
            name: name.clone(),
            fields: [
                ("title".to_string(), string(title)),
                ("pages".to_string(), string("412")),
            ]
            .into(),
            create_time: None,
            update_time: None,
        };
        db.fluent()
            .update()
            .in_col(&collection)
            .document(dune("Dune"))
            .execute()
            .await
            .expect("the document is written");
        let browsed = DocumentsQuery {
            request: RequestId::default(),
            collection: collection.parse().expect("a collection path"),
            filter: FilterTail::default(),
        };
        let read = browsed.documents(&db).await.expect("the browser's read");
        db.fluent()
            .update()
            .fields(["title"])
            .in_col(&collection)
            .document(dune("Dune Messiah"))
            .execute()
            .await
            .expect("the document changes after the read");
        let delete_pages = Change::Field {
            path: field_path(&["pages"]).mask().expect("a top-level field"),
            value: None,
        };

        let mut edit = Edit::confirming(&read[0], delete_pages);
        let stale = edit.write(RequestId::default()).expect("a write");
        let stale = stale.send(&db).await;
        let unchanged = read_document(&db, &name).await;
        db.fluent()
            .delete()
            .from(&collection)
            .document_id("dune")
            .execute()
            .await
            .expect("the document is deleted");

        assert!(matches!(stale, Ok(WriteOutcome::Stale)), "{stale:?}");
        let unchanged = unchanged.expect("a read").expect("the document");
        assert!(unchanged.fields.contains_key("pages"));
        assert_eq!(unchanged.fields.get("title"), Some(&string("Dune Messiah")));
    }

    #[cfg(feature = "ci-live")]
    #[tokio::test]
    async fn a_new_document_with_the_id_of_one_that_exists_writes_nothing() {
        use crate::render::fixtures::string;

        let (db, collection) = live_collection("exists").await;
        let (mut browser, Effect::Query(query)) = Browser::open(
            collection.parse().expect("a collection path"),
            FilterTail::default(),
            db.get_documents_path(),
            FilterHistory::default(),
        ) else {
            panic!("no query")
        };
        let name = format!("{}/{collection}/dune", db.get_documents_path());
        let stored = FirestoreDocument {
            name: name.clone(),
            fields: [("title".to_string(), string("Dune"))].into(),
            create_time: None,
            update_time: None,
        };
        db.fluent()
            .update()
            .in_col(&collection)
            .document(stored)
            .execute()
            .await
            .expect("the document is written");
        let read = query.documents(&db).await;
        browser.update(Message::DocumentsLoaded {
            request: query.request,
            outcome: read,
        });
        browser.update(Message::NewDocument);
        let text = format!(r#"{{"__name__": "{collection}/dune", "title": "Dune Messiah"}}"#);
        browser.update(Message::EditorClosed(Ok(EditorOutcome::Saved(text))));
        let write = match browser.update(Message::Confirm) {
            Some(Effect::Write(write)) => Some(write),
            _ => None,
        };

        let outcome = match write {
            Some(write) => Some(write.send(&db).await),
            None => None,
        };
        let unchanged = read_document(&db, &name).await;
        db.fluent()
            .delete()
            .from(&collection)
            .document_id("dune")
            .execute()
            .await
            .expect("the document is deleted");

        assert!(
            matches!(outcome, Some(Ok(WriteOutcome::Stale))),
            "{outcome:?}"
        );
        let unchanged = unchanged.expect("a read").expect("the document");
        assert_eq!(unchanged.fields.get("title"), Some(&string("Dune")));
    }

    #[cfg(feature = "ci-live")]
    #[tokio::test]
    async fn a_write_over_a_document_deleted_since_it_was_read_is_stale_and_writes_nothing() {
        use crate::render::fixtures::string;

        let (db, collection) = live_collection("deleted").await;
        let name = format!("{}/{collection}/dune", db.get_documents_path());
        let read = db
            .fluent()
            .update()
            .in_col(&collection)
            .document(FirestoreDocument {
                name: name.clone(),
                fields: [("title".to_string(), string("Dune"))].into(),
                create_time: None,
                update_time: None,
            })
            .execute()
            .await
            .expect("the document is written");
        db.fluent()
            .delete()
            .from(&collection)
            .document_id("dune")
            .execute()
            .await
            .expect("the document is deleted");
        let retitle = Change::Field {
            path: field_path(&["title"]).mask().expect("a top-level field"),
            value: Some(string("Dune Messiah")),
        };

        let mut changes =
            [retitle, Change::Document(None)].map(|change| Edit::confirming(&read, change));
        let mut outcomes = Vec::new();
        for edit in &mut changes {
            let write = edit.write(RequestId::default()).expect("a write");
            outcomes.push(write.send(&db).await);
        }
        let after = read_document(&db, &name).await;
        db.fluent()
            .delete()
            .from(&collection)
            .document_id("dune")
            .execute()
            .await
            .expect("the document is deleted");

        assert!(
            outcomes
                .iter()
                .all(|outcome| matches!(outcome, Ok(WriteOutcome::Stale))),
            "{outcomes:?}"
        );
        assert!(matches!(after, Ok(None)), "{after:?}");
    }

    #[cfg(feature = "ci-live")]
    #[tokio::test]
    async fn a_stale_field_delete_read_again_and_confirmed_deletes_that_field_alone() {
        use crate::render::fixtures::string;

        let (db, collection) = live_collection("stale-then-written").await;
        let name = format!("{}/{collection}/dune", db.get_documents_path());
        let dune = |title: &str| FirestoreDocument {
            name: name.clone(),
            fields: [
                ("title".to_string(), string(title)),
                ("pages".to_string(), string("412")),
            ]
            .into(),
            create_time: None,
            update_time: None,
        };
        db.fluent()
            .update()
            .in_col(&collection)
            .document(dune("Dune"))
            .execute()
            .await
            .expect("the document is written");
        let (mut browser, Effect::Query(query)) = Browser::open(
            collection.parse().expect("a collection path"),
            FilterTail::default(),
            db.get_documents_path(),
            FilterHistory::default(),
        ) else {
            panic!("no query")
        };
        let read = query.documents(&db).await;
        browser.update(Message::DocumentsLoaded {
            request: query.request,
            outcome: read,
        });
        db.fluent()
            .update()
            .fields(["title"])
            .in_col(&collection)
            .document(dune("Dune Messiah"))
            .execute()
            .await
            .expect("the document changes after the read");
        browser.update(Message::Expand);
        point_at(&mut browser, &field_path(&["pages"]));

        browser.update(Message::Delete);
        let Some(Effect::Write(stale)) = browser.update(Message::Confirm) else {
            panic!("no write")
        };
        let request = stale.request;
        let outcome = stale.send(&db).await;
        let Some(Effect::ReadDocument { request, document }) =
            browser.update(Message::Written { request, outcome })
        else {
            panic!("no read")
        };
        let outcome = read_document(&db, &document).await;
        browser.update(Message::DocumentRead { request, outcome });
        let Some(Effect::Write(write)) = browser.update(Message::Confirm) else {
            panic!("no write over the document read again")
        };
        let request = write.request;
        let outcome = write.send(&db).await;
        browser.update(Message::Written { request, outcome });
        let stored = read_document(&db, &name).await;
        db.fluent()
            .delete()
            .from(&collection)
            .document_id("dune")
            .execute()
            .await
            .expect("the document is deleted");

        let stored = stored.expect("a read").expect("the document");
        assert_eq!(
            stored.fields,
            [("title".to_string(), string("Dune Messiah"))].into()
        );
        assert_eq!(browser.level().selected_document(), Some(&stored));
    }

    /// Sends the write `y` asks for at the confirmation on show, and gives the browser its answer.
    #[cfg(feature = "ci-live")]
    async fn confirm_live(browser: &mut Browser, db: &FirestoreDb) {
        let Some(Effect::Write(write)) = browser.update(Message::Confirm) else {
            panic!("no write")
        };
        let request = write.request;
        let outcome = write.send(db).await;
        browser.update(Message::Written { request, outcome });
    }

    #[cfg(feature = "ci-live")]
    #[tokio::test]
    async fn a_create_a_replace_and_a_delete_write_what_their_confirmations_show() {
        use crate::render::fixtures::string;

        let (db, collection) = live_collection("written").await;
        let name = format!("{}/{collection}/dune", db.get_documents_path());
        let (mut browser, Effect::Query(query)) = Browser::open(
            collection.parse().expect("a collection path"),
            FilterTail::default(),
            db.get_documents_path(),
            FilterHistory::default(),
        ) else {
            panic!("no query")
        };
        let read = query.documents(&db).await;
        browser.update(Message::DocumentsLoaded {
            request: query.request,
            outcome: read,
        });

        browser.update(Message::NewDocument);
        let text =
            format!(r#"{{"__name__": "{collection}/dune", "title": "Dune", "author": "Herbert"}}"#);
        save(&mut browser, &text);
        confirm_live(&mut browser, &db).await;
        let created = read_document(&db, &name).await;
        let created_on_show = browser.level().selected_document().cloned();
        browser.update(Message::EditValue);
        save(
            &mut browser,
            &format!(r#"{{"__name__": "{collection}/dune", "title": "Dune Messiah"}}"#),
        );
        confirm_live(&mut browser, &db).await;
        let replaced = read_document(&db, &name).await;
        let replaced_on_show = browser.level().selected_document().cloned();
        let Some(Effect::ListSubcollections { request, document }) =
            browser.update(Message::Delete)
        else {
            panic!("no listing")
        };
        let outcome = Walk::new(&db).collection_ids(Some(&document)).await;
        browser.update(Message::CollectionsListed { request, outcome });
        confirm_live(&mut browser, &db).await;
        let deleted = read_document(&db, &name).await;
        db.fluent()
            .delete()
            .from(&collection)
            .document_id("dune")
            .execute()
            .await
            .expect("nothing is left");

        let created = created.expect("a read").expect("the document created");
        assert_eq!(
            created.fields,
            [
                ("title".to_string(), string("Dune")),
                ("author".to_string(), string("Herbert"))
            ]
            .into()
        );
        assert_eq!(created_on_show, Some(created));
        let replaced = replaced.expect("a read").expect("the document replaced");
        assert_eq!(
            replaced.fields,
            [("title".to_string(), string("Dune Messiah"))].into()
        );
        assert_eq!(replaced_on_show, Some(replaced));
        assert!(matches!(deleted, Ok(None)), "{deleted:?}");
        assert_eq!(browser.level().documents().map(<[_]>::len), Some(0));
        assert!(browser.edit().is_none());
    }
}
