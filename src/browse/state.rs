use super::editor::{FilterEditor, FilterHistory, LineEdit, LineEditor, Recall, ValueEditor};
use super::external::{EditorFile, EditorOutcome, ExternalDraft};
use super::new_field::{NewField, NewFieldStep};
use super::tree::{Expansion, FieldParent, Fold, Listing, MaskPath, NodePath, Row, Tree};
use super::write::{
    Change, DocumentWrite, Draft, Edit, Halt, PartialDelete, RecursiveDelete, RecursiveOutcome,
    Stage, Step, WriteOutcome,
};
use crate::connection::DatabaseId;
use crate::databases::DatabaseListing;
use crate::describe::CollectionPath;
use crate::errors::{FsqError, FsqResult};
use crate::field_path::FieldPath;
use firestore::gcloud_sdk::google::firestore::v1::value::ValueType;
use firestore::gcloud_sdk::google::firestore::v1::Value;
use firestore::{FirestoreCollectionId, FirestoreDb, FirestoreDocument, FirestoreVector};
use sqlparser::ast::{self, Expr, LimitClause, OrderByKind, Query, Statement, ValueWithSpan};
use sqlparser::dialect::BigQueryDialect;
use sqlparser::parser::Parser;
use std::cmp::Ordering;
use std::collections::HashSet;
use std::fmt::{Display, Formatter};
use std::time::Instant;

/// How many documents a level shows when its filter has no `LIMIT` of its own.
pub const BROWSE_DOCUMENT_LIMIT: usize = 100;

/// The end of a `SELECT` after its `FROM`, such as `WHERE …`, `ORDER BY …` and `LIMIT …`, as
/// typed, without the `;` that ends a statement, and what the browser reads from it. An empty one
/// reads the collection as it is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FilterTail {
    text: String,
    /// The `LIMIT` of the query this filter ends, `None` when it has none.
    limit: Option<Limit>,
    /// The field the documents are ordered by first, when the first key of the `ORDER BY` of the
    /// query is a field path, such as `rating` or `address.city`.
    order_key: Option<NodePath>,
}

/// The `LIMIT` of the query a filter ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Limit {
    Count(usize),
    /// A limit that is not a number, such as `LIMIT 2 + 3`.
    Uncounted,
}

impl Limit {
    /// The `LIMIT` of `query`. A field named `limit`, the `LIMIT` of a subquery and an `OFFSET`
    /// alone bound nothing.
    fn of(query: &Query) -> Option<Self> {
        let limit = match query.limit_clause.as_ref()? {
            LimitClause::LimitOffset { limit, .. } => limit.as_ref()?,
            LimitClause::OffsetCommaLimit { limit, .. } => limit,
        };
        Some(match limit {
            Expr::Value(ValueWithSpan {
                value: ast::Value::Number(count, _),
                ..
            }) => count.parse().map_or(Self::Uncounted, Self::Count),
            _ => Self::Uncounted,
        })
    }
}

impl FilterTail {
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Whether the query this filter ends has a `LIMIT` of its own.
    pub fn has_limit(&self) -> bool {
        self.limit.is_some()
    }

    /// The most documents the query of this filter reads: its own `LIMIT` when that is a number,
    /// else [`BROWSE_DOCUMENT_LIMIT`] when it has none. `None` for a `LIMIT` that is not a number.
    pub fn effective_limit(&self) -> Option<usize> {
        match self.limit {
            None => Some(BROWSE_DOCUMENT_LIMIT),
            Some(Limit::Count(count)) => Some(count),
            Some(Limit::Uncounted) => None,
        }
    }

    pub fn order_key(&self) -> Option<&NodePath> {
        self.order_key.as_ref()
    }
}

/// The field path of the first key of the `ORDER BY` of `query`.
fn first_order_key(query: &Query) -> Option<NodePath> {
    let OrderByKind::Expressions(keys) = &query.order_by.as_ref()?.kind else {
        return None;
    };
    let names = match &keys.first()?.expr {
        Expr::Identifier(name) => std::slice::from_ref(name),
        Expr::CompoundIdentifier(names) => names.as_slice(),
        _ => return None,
    };
    Some(
        names
            .iter()
            .fold(NodePath::default(), |path, name| path.field(&name.value)),
    )
}

impl From<&str> for FilterTail {
    /// The filter `text`, read as the parser the firestore crate translates with reads it. A
    /// filter that does not parse has no limit and no order key.
    fn from(text: &str) -> Self {
        let text = text.trim();
        let text = text.strip_suffix(';').unwrap_or(text).trim_end();
        let statement = format!("SELECT * FROM t\n{text}");
        let parsed = Parser::parse_sql(&BigQueryDialect {}, &statement);
        let query = match parsed.as_deref() {
            Ok([Statement::Query(query)]) => Some(query.as_ref()),
            _ => None,
        };
        Self {
            text: text.to_string(),
            limit: query.and_then(Limit::of),
            order_key: query.and_then(first_order_key),
        }
    }
}

impl Display for FilterTail {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

/// The query of the documents of one level.
#[derive(Debug, PartialEq, Eq)]
pub struct DocumentsQuery {
    pub collection: CollectionPath,
    pub filter: FilterTail,
}

impl DocumentsQuery {
    /// ``SELECT * FROM `<collection>` <filter>``, limited to [`BROWSE_DOCUMENT_LIMIT`] documents
    /// when the filter sets no limit.
    pub fn sql(&self) -> String {
        let collection = self.collection.to_string().replace('`', "``");
        let mut sql = format!("SELECT * FROM `{collection}`");
        // The filter and the limit each start a line: an error in the filter then names the
        // column of the filter as typed, and a comment that ends the filter cannot swallow the
        // limit.
        if !self.filter.is_empty() {
            sql.push('\n');
            sql.push_str(&self.filter.text);
        }
        if !self.filter.has_limit() {
            sql.push_str(&format!("\nLIMIT {BROWSE_DOCUMENT_LIMIT}"));
        }
        sql
    }
}

#[derive(Debug)]
pub enum Load {
    Done,
    Pending {
        since: Instant,
        filter: FilterTail,
    },
    /// Ctrl-C stopped the query of `filter`, and the documents before it stay.
    Stopped {
        filter: FilterTail,
    },
    /// The query of `filter` failed, and the documents before it stay.
    Failed {
        error: FsqError,
        filter: FilterTail,
    },
}

/// One collection on the way down from the collection the browser opened.
#[derive(Debug)]
pub struct Level {
    path: CollectionPath,
    /// The filter the documents were read with. A filter that is still running or failed is in
    /// [`Load`] instead, so that this one never names documents it did not read.
    filter: FilterTail,
    /// `None` until the first query of the level answers.
    documents: Option<Vec<FirestoreDocument>>,
    /// The position of the selected document, 0 when there are none.
    selected: usize,
    tree: Tree,
    load: Load,
    /// The names of the documents created since the documents were read, which may not match
    /// their filter.
    created: HashSet<String>,
}

impl Level {
    /// A level that has read nothing yet, so that it names the filter it is reading with.
    fn loading(path: CollectionPath, filter: FilterTail) -> Self {
        let pending = Load::Pending {
            since: Instant::now(),
            filter: filter.clone(),
        };
        Self {
            path,
            filter,
            documents: None,
            selected: 0,
            tree: Tree::default(),
            load: pending,
            created: HashSet::new(),
        }
    }

    /// Stops waiting for the pending query, if there is one, and the documents before it stay.
    /// `false` when no query was pending.
    fn stop_waiting(&mut self) -> bool {
        let Load::Pending { filter, .. } = &mut self.load else {
            return false;
        };
        let filter = std::mem::take(filter);
        self.load = Load::Stopped { filter };
        true
    }

    /// Puts `document`, as written or read again, in place of the document of the same name, and
    /// keeps the cursor and the open maps of its tree. A document the level does not show stays
    /// out of it.
    fn patch(&mut self, document: FirestoreDocument) {
        let Some(documents) = &mut self.documents else {
            return;
        };
        let Some(position) = documents
            .iter()
            .position(|shown| shown.name == document.name)
        else {
            return;
        };
        let before = std::mem::replace(&mut documents[position], document);
        if position == self.selected {
            self.tree.patch(&before, &documents[position]);
        }
    }

    /// Puts `document`, written where no document of its name was, in the level, marked new until
    /// the documents are read again: in place of a row of the same name the level still shows,
    /// else under the selected document, which it then is. The tree moves to it as the cursor
    /// would.
    fn insert(&mut self, document: FirestoreDocument) {
        self.created.insert(document.name.clone());
        if self.shows(&document.name) {
            self.patch(document);
            return;
        }
        let documents = self.documents.get_or_insert_with(Vec::new);
        if documents.is_empty() {
            documents.push(document);
            self.tree = Tree::default();
            return;
        }
        let position = self.selected + 1;
        documents.insert(position, document);
        self.tree
            .switch_document(&documents[self.selected], &documents[position]);
        self.selected = position;
    }

    fn shows(&self, name: &str) -> bool {
        self.documents
            .iter()
            .flatten()
            .any(|shown| shown.name == name)
    }

    /// Takes the document `name` out of the level, as deleted. The selection stays on its row,
    /// which the next document takes, and the tree moves to that document as the cursor would.
    fn remove(&mut self, name: &str) {
        let Some(documents) = &mut self.documents else {
            return;
        };
        let Some(position) = documents.iter().position(|shown| shown.name == name) else {
            return;
        };
        let removed = documents.remove(position);
        match position.cmp(&self.selected) {
            Ordering::Less => self.selected -= 1,
            Ordering::Equal => {
                self.selected = self.selected.min(documents.len().saturating_sub(1));
                match documents.get(self.selected) {
                    Some(next) => self.tree.switch_document(&removed, next),
                    None => self.tree = Tree::default(),
                }
            }
            Ordering::Greater => {}
        }
    }

    fn query(&self, filter: FilterTail) -> DocumentsQuery {
        DocumentsQuery {
            collection: self.path.clone(),
            filter,
        }
    }

    /// The filter the next edit starts from: the one that last ran, whether or not it answered.
    fn filter_to_edit(&self) -> &FilterTail {
        match &self.load {
            Load::Pending { filter, .. }
            | Load::Stopped { filter }
            | Load::Failed { filter, .. } => filter,
            Load::Done => &self.filter,
        }
    }

    pub fn path(&self) -> &CollectionPath {
        &self.path
    }

    pub fn filter(&self) -> &FilterTail {
        &self.filter
    }

    /// The documents of the last query that answered, `None` before the first one has.
    pub fn documents(&self) -> Option<&[FirestoreDocument]> {
        self.documents.as_deref()
    }

    pub fn selected(&self) -> usize {
        self.selected
    }

    pub fn selected_document(&self) -> Option<&FirestoreDocument> {
        self.documents.as_ref()?.get(self.selected)
    }

    pub fn tree(&self) -> &Tree {
        &self.tree
    }

    pub fn load(&self) -> &Load {
        &self.load
    }

    /// Whether `document` was created since the documents were read, so that it may not match
    /// their filter.
    pub fn is_new(&self, document: &FirestoreDocument) -> bool {
        self.created.contains(&document.name)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    Documents,
    Tree,
}

/// A move of the cursor in the focused pane, or of the text of a popup, by rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Movement {
    Up(usize),
    Down(usize),
    First,
    Last,
}

impl Movement {
    /// The position this leads to from `position` in a list of `len` rows. The result
    /// stays between the first row and the last.
    pub fn applied_to(self, position: usize, len: usize) -> usize {
        let last = len.saturating_sub(1);
        match self {
            Self::Up(rows) => position.saturating_sub(rows),
            Self::Down(rows) => position.saturating_add(rows).min(last),
            Self::First => 0,
            Self::Last => last,
        }
    }
}

/// What the keys go to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Panes,
    FilterEditor,
    /// The one-line editor of the text a list narrows to, over the list.
    Narrowing,
    /// The one-line editor of a value, over the filter editor when that is open too.
    ValueEditor,
    /// A change shown before it is written, waiting for `y`, `e` or `n`.
    Confirmation,
    /// The external editor, open on a value, or with a text it saved that did not read as one,
    /// waiting for `e` to open it again or `n`.
    ExternalEditor,
    /// The prompt for the name of a field being added.
    FieldName,
    /// The list of types of a field being added.
    FieldType,
    /// A popup, over the panes and over an editor when one is open too.
    Popup,
}

/// A box over the panes that takes every key until Esc or Ctrl-C closes it.
#[derive(Debug)]
pub enum Popup {
    /// The value under the tree cursor, whole.
    Value,
    /// The whole error of a failed query or listing.
    Error(Failure),
    /// Every key of the browser.
    Help,
}

/// What failed on the current level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    Query,
    Listing,
}

/// Which editor `e` and `E` open on a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorChoice {
    /// `e`: the one-line editor where it takes the value, else the external editor.
    Fitting,
    /// `E`: the external editor, on the value as tagged JSON.
    External,
}

/// What `e` or `E` edits.
enum EditTarget<'a> {
    Line(ValueEditor),
    /// The field at `path`, in the external editor.
    Field {
        path: MaskPath,
        value: &'a Value,
    },
    Document(&'a FirestoreDocument),
}

/// What `y` and `Y` put on the clipboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Copied {
    Value,
    /// The path of the value, as the bottom border of the tree shows it.
    Path,
}

#[derive(Debug)]
pub enum Message {
    Move(Movement),
    /// Expands the row under the cursor, opens a subcollection, or in the documents pane moves
    /// to the tree.
    Expand,
    /// Shows the value under the cursor whole, a leaf or an expanded map or array, and else
    /// does what [`Message::Expand`] does.
    Open,
    /// Expands the row under the cursor, or collapses it when it is expanded.
    Toggle,
    /// Collapses the row under the cursor or moves to the row it is in, and from a top-level row
    /// back to the documents. In the documents pane it goes back up as [`Message::Back`] does.
    Collapse,
    SwitchPane,
    /// Goes back up to the collection the current one was opened from. In a list of names it
    /// drops the narrowing.
    Back,
    /// Reads the documents of the current level again, with the filter they were read with.
    Reload,
    /// Shows the whole error of what failed, as [`Browser::failure`] names it.
    ShowError,
    ShowHelp,
    ClosePopup,
    /// Opens the filter editor. In a list of names it opens the editor of the text the list
    /// narrows to, with the text it holds.
    EditFilter,
    Edit(LineEdit),
    /// Text pasted at once, which goes into the line being typed as one line. With no line being
    /// typed it is dropped.
    Paste(String),
    /// Runs the filter being edited. In a list of names it closes the editor and keeps the
    /// narrowing, unless its text is empty.
    RunFilter,
    /// Closes the filter editor. In a list of names it drops the narrowing.
    CancelFilter,
    /// Copies the value under the tree cursor, or in the value popup, or its path.
    Copy(Copied),
    /// Opens the filter editor with the filter of the documents whose field at the tree cursor
    /// holds the same value, when the value has a literal in SQL.
    FilterOnValue,
    /// Shows an earlier filter that ran, or a later one, in the filter editor.
    Recall(Recall),
    /// Opens an editor on the value under the tree cursor, from the tree or from the popup that
    /// shows the value whole. A value inside an array opens the external editor on the whole
    /// array. Elsewhere, a string on one line, a number, a boolean, a timestamp, a reference or a
    /// geopoint opens the one-line editor, and any other value but a null opens the external
    /// editor. In the documents pane it opens the external editor on the selected document.
    EditValue,
    /// Opens the external editor on the value under the tree cursor as tagged JSON, which can
    /// change its type, also from its popup, or in the documents pane on the selected document.
    EditExternally,
    /// How the external editor ended, or why it did not run.
    EditorClosed(FsqResult<EditorOutcome>),
    /// Shows the change the value editor gives, to be confirmed. A text that does not read as a
    /// value of the type of its field stays in the editor, with its error, and one that reads as
    /// the value the field holds closes the editor.
    SubmitValue,
    /// Closes the value editor and changes nothing.
    CancelValue,
    /// Asks to delete the field under the tree cursor, also from the popup that shows its value,
    /// or in the documents pane the document. An element of an array is not deleted alone, since
    /// arrays are written whole.
    Delete,
    /// Opens the prompt for the name of a field to add where [`Browser::new_field_parent`] says.
    AddField,
    /// Goes on from the name of the field being added to the list of types, unless the name is
    /// refused.
    SubmitFieldName,
    /// Goes on from the type of the field being added to its value.
    PickFieldType,
    /// Drops the field being added before its value, and writes nothing.
    CancelNewField,
    /// Opens the external editor on a new document of the current collection, from the
    /// documents pane.
    NewDocument,
    /// Opens the external editor on a copy of the selected document under a new ID, from the
    /// documents pane.
    DuplicateDocument,
    /// Writes the change being confirmed.
    Confirm,
    /// Deletes the document being confirmed and every document under it, while
    /// [`Browser::offers_recursive_delete`].
    ConfirmRecursive,
    /// Goes back from the confirmation to the editor the change came from, with its text, and
    /// opens the external editor again on a text it saved that did not read.
    EditAgain,
    /// Drops the change being confirmed, unless it is being written.
    Discard,
    /// Ctrl-C, which ends the innermost thing going on: stops waiting for Firestore, else closes
    /// the popup, else the edit, else the filter editor, else quits.
    Interrupt,
    Quit,
    DocumentsLoaded {
        outcome: FsqResult<Vec<FirestoreDocument>>,
    },
    /// The collections under a document, or under the root of the database.
    CollectionsListed {
        outcome: FsqResult<Vec<FirestoreCollectionId>>,
    },
    /// The databases of the project, listed.
    DatabasesListed {
        outcome: FsqResult<DatabaseListing>,
    },
    /// Why the client for the database asked for could not be made.
    DatabaseNotOpened {
        error: FsqError,
    },
    Written {
        outcome: FsqResult<WriteOutcome>,
    },
    /// The count of documents the recursive delete has deleted so far.
    RecursiveProgress {
        deleted: usize,
    },
    /// How the recursive delete ended. A failure is of the call, which ended without an answer.
    RecursivelyDeleted {
        outcome: FsqResult<RecursiveOutcome>,
    },
    /// The document read again, `None` when it no longer exists.
    DocumentRead {
        outcome: FsqResult<Option<FirestoreDocument>>,
    },
}

/// What the browser asks its caller to do.
#[derive(Debug, PartialEq)]
pub enum Effect {
    Query(DocumentsQuery),
    Write(DocumentWrite),
    DeleteRecursively(RecursiveDelete),
    /// Hands the terminal to the external editor on `file`, until it exits.
    OpenEditor(EditorFile),
    /// Reads `document`, a full resource name, again.
    ReadDocument {
        document: String,
    },
    /// Lists the collections under `document`, a full resource name.
    ListSubcollections {
        document: String,
    },
    /// Lists the collections under the root of the database.
    ListRootCollections,
    /// Opens the collection chosen from the list of the root collections.
    OpenCollection(CollectionPath),
    /// Lists the databases of the project, which the answer [`Message::DatabasesListed`] carries.
    ListDatabases,
    /// Opens the database chosen from the list of the databases, which answers with the list of
    /// its collections, or with [`Message::DatabaseNotOpened`].
    OpenDatabase {
        database: DatabaseId,
    },
    /// Leaves the list of the root collections for the list of the databases, which stops every
    /// call still pending.
    BackToDatabases,
    /// Leaves the browser of a root collection for the list of the root collections, which stops
    /// every call still pending.
    BackToCollections,
    /// Puts `text`, the value or the path `copied` names, on the terminal's clipboard.
    Copy {
        copied: Copied,
        text: String,
    },
    /// Stops every call still pending. A recursive delete stops once its request in flight
    /// answers, and still answers how it ended.
    Cancel,
    /// Drops the recursive delete at once, with its request in flight, and its answer with it.
    AbandonRecursiveDelete,
    Quit,
}

/// The state of a browser, changed only by [`Browser::update`] so that it can be tested without a
/// terminal or a database.
#[derive(Debug)]
pub struct Browser {
    current: Level,
    /// The levels the current one was opened from, the first one the browser opened first.
    parents: Vec<Level>,
    focus: Pane,
    filter_editor: Option<FilterEditor>,
    /// The change to a document that is being edited or confirmed.
    edit: Option<Edit>,
    /// The field being added, until its type is picked and the edit of its value starts.
    new_field: Option<NewField>,
    popup: Option<Popup>,
    history: FilterHistory,
    documents_path: String,
}

impl Browser {
    /// A browser of `collection` read with `filter`, which recalls the filters of `history`, and
    /// the query that reads its first documents.
    pub fn open(
        collection: CollectionPath,
        filter: FilterTail,
        documents_path: &str,
        history: FilterHistory,
    ) -> (Self, Effect) {
        let current = Level::loading(collection, filter);
        let query = current.query(current.filter.clone());
        let browser = Self {
            current,
            parents: Vec::new(),
            focus: Pane::Documents,
            filter_editor: None,
            edit: None,
            new_field: None,
            popup: None,
            history,
            documents_path: documents_path.to_string(),
        };
        (browser, Effect::Query(query))
    }

    pub fn update(&mut self, message: Message) -> Option<Effect> {
        match message {
            Message::Move(movement) => self.move_cursor(movement),
            Message::Expand => return self.expand(),
            Message::Open => return self.open_at_cursor(),
            Message::Toggle => return self.toggle(),
            Message::Collapse => return self.collapse(),
            Message::SwitchPane => {
                self.focus = match self.focus {
                    Pane::Documents => Pane::Tree,
                    Pane::Tree => Pane::Documents,
                }
            }
            Message::Back => return self.back(),
            Message::Reload => {
                let filter = self.current.filter.clone();
                return Some(self.read(filter));
            }
            Message::ShowError => {
                if let Some(failure) = self.failure() {
                    self.popup = Some(Popup::Error(failure));
                }
            }
            Message::ShowHelp => self.popup = Some(Popup::Help),
            Message::ClosePopup => self.popup = None,
            Message::EditFilter => {
                self.filter_editor = Some(FilterEditor::from(self.current.filter_to_edit()))
            }
            Message::Edit(edit) => {
                if let Some(line) = self.line_mut() {
                    line.apply(edit);
                }
            }
            Message::Paste(pasted) => {
                let typing = matches!(
                    self.mode(),
                    Mode::FilterEditor | Mode::ValueEditor | Mode::FieldName
                );
                if let (true, Some(line)) = (typing, self.line_mut()) {
                    line.paste(&pasted);
                }
            }
            Message::RunFilter => return self.run_filter(),
            Message::CancelFilter => self.filter_editor = None,
            Message::Copy(copied) => {
                return self
                    .copy_text(copied)
                    .map(|text| Effect::Copy { copied, text })
            }
            Message::FilterOnValue => {
                if let Some(filter) = self.filter_on_cursor() {
                    self.filter_editor = Some(FilterEditor::from(&filter));
                }
            }
            Message::Recall(recall) => {
                if let Some(editor) = &mut self.filter_editor {
                    editor.recall(recall, &self.history);
                }
            }
            Message::EditValue => return self.edit_value(EditorChoice::Fitting),
            Message::EditExternally => return self.edit_value(EditorChoice::External),
            Message::EditorClosed(outcome) => self.editor_closed(outcome),
            Message::SubmitValue => self.edit = self.edit.take().and_then(Edit::submitted),
            Message::CancelValue => self.edit = None,
            Message::Delete => return self.delete(),
            Message::AddField => self.add_field(),
            Message::SubmitFieldName => {
                if let Some(new_field) = &mut self.new_field {
                    new_field.submit_name();
                }
            }
            Message::PickFieldType => return self.pick_field_type(),
            Message::CancelNewField => self.new_field = None,
            Message::NewDocument => return self.create_document(None),
            Message::DuplicateDocument => {
                let copied = self.current.selected_document().cloned()?;
                return self.create_document(Some(&copied));
            }
            Message::Confirm => return self.confirm(),
            Message::ConfirmRecursive => return self.confirm_recursive(),
            Message::EditAgain => {
                self.edit = self.edit.take().map(Edit::reopened);
                return self.external_editor();
            }
            Message::Discard => {
                if !self.edit.as_ref().is_some_and(Edit::is_waiting) {
                    self.edit = None;
                }
            }
            Message::Written { outcome } => return self.written(outcome),
            Message::RecursiveProgress { deleted } => {
                if let Some(edit) = &mut self.edit {
                    edit.count_deleted(deleted);
                }
            }
            Message::RecursivelyDeleted { outcome } => return self.recursively_deleted(outcome),
            Message::DocumentRead { outcome } => self.document_read(outcome),
            Message::Interrupt => return self.interrupt(),
            Message::Quit => return Some(Effect::Quit),
            Message::DocumentsLoaded { outcome } => self.loaded(outcome),
            Message::CollectionsListed { outcome } => self.current.tree.listed(outcome),
            // Only the list of the databases asks for these.
            Message::DatabasesListed { .. } | Message::DatabaseNotOpened { .. } => {}
        }
        None
    }

    fn move_cursor(&mut self, movement: Movement) {
        if let Some(new_field) = &mut self.new_field {
            new_field.move_type(movement);
            return;
        }
        let level = &mut self.current;
        match self.focus {
            Pane::Documents => {
                let Some(documents) = level.documents.as_deref() else {
                    return;
                };
                let selected = movement.applied_to(level.selected, documents.len());
                if selected != level.selected {
                    level
                        .tree
                        .switch_document(&documents[level.selected], &documents[selected]);
                    level.selected = selected;
                }
            }
            Pane::Tree => {
                if let Some(document) = level.selected_document() {
                    let rows = level.tree.rows(document).len();
                    let row = movement.applied_to(level.tree.cursor(), rows);
                    level.tree.select(row);
                }
            }
        }
    }

    fn expand(&mut self) -> Option<Effect> {
        let level = &mut self.current;
        let document = level.documents.as_ref()?.get(level.selected)?;
        if self.focus == Pane::Documents {
            self.focus = Pane::Tree;
            return None;
        }
        let expansion = level.tree.expand(document)?;
        let document = document.name.clone();
        Some(self.expanded(expansion, document))
    }

    fn open_at_cursor(&mut self) -> Option<Effect> {
        let level = &self.current;
        let document = level.selected_document()?;
        if self.focus == Pane::Tree {
            if let Some(Row::Field {
                fold: Fold::Leaf | Fold::Expanded,
                ..
            }) = level.tree.cursor_row(document)
            {
                self.popup = Some(Popup::Value);
                return None;
            }
        }
        self.expand()
    }

    fn toggle(&mut self) -> Option<Effect> {
        let level = &mut self.current;
        let document = level.documents.as_ref()?.get(level.selected)?;
        if self.focus == Pane::Documents {
            return None;
        }
        let expansion = level.tree.toggle(document)?;
        let document = document.name.clone();
        Some(self.expanded(expansion, document))
    }

    /// What `expansion` of the tree of `document`, a full resource name, asks of Firestore.
    fn expanded(&mut self, expansion: Expansion, document: String) -> Effect {
        match expansion {
            Expansion::ListSubcollections => {
                self.current.tree.listing_started();
                Effect::ListSubcollections { document }
            }
            Expansion::OpenSubcollection(collection_id) => {
                let parent = FirestoreDb::relative_document_name(&self.documents_path, &document);
                let path = CollectionPath::in_document(parent, collection_id);
                self.go_down(path)
            }
        }
    }

    /// Goes down into the collection at `path`. The query of the level it leaves, if one is
    /// pending, gives way to the query of the new level.
    fn go_down(&mut self, path: CollectionPath) -> Effect {
        let level = Level::loading(path, FilterTail::default());
        let query = level.query(FilterTail::default());
        self.current.stop_waiting();
        self.parents
            .push(std::mem::replace(&mut self.current, level));
        self.focus = Pane::Documents;
        Effect::Query(query)
    }

    fn collapse(&mut self) -> Option<Effect> {
        if self.focus == Pane::Documents {
            return self.back();
        }
        let level = &mut self.current;
        let document = level.documents.as_ref()?.get(level.selected)?;
        if !level.tree.collapse(document) {
            self.focus = Pane::Documents;
        }
        None
    }

    /// Returns to the level the current one was opened from, as it was left. From a root
    /// collection it asks the caller for the list of the root collections instead. Whatever the
    /// current level still waits for is of no use any more.
    fn back(&mut self) -> Option<Effect> {
        let Some(parent) = self.parents.pop() else {
            return self
                .current
                .path
                .parent()
                .is_none()
                .then_some(Effect::BackToCollections);
        };
        self.current = parent;
        self.focus = Pane::Tree;
        Some(Effect::Cancel)
    }

    fn run_filter(&mut self) -> Option<Effect> {
        let editor = self.filter_editor.take()?;
        Some(self.read(FilterTail::from(editor.line().text())))
    }

    /// The line the keys edit: of the value editor, else of the name of a field being added, else
    /// of the filter editor.
    fn line_mut(&mut self) -> Option<&mut LineEditor> {
        if let Some(editor) = self.edit.as_mut().and_then(Edit::value_editor_mut) {
            return Some(editor.line_mut());
        }
        if let Some(name) = self.new_field.as_mut().and_then(NewField::name_line_mut) {
            return Some(name);
        }
        self.filter_editor.as_mut().map(FilterEditor::line_mut)
    }

    /// Reads the documents of the current level with `filter`.
    fn read(&mut self, filter: FilterTail) -> Effect {
        let level = &mut self.current;
        let query = level.query(filter.clone());
        level.load = Load::Pending {
            since: Instant::now(),
            filter,
        };
        Effect::Query(query)
    }

    /// A recursive delete stops between two requests, and a second Ctrl-C abandons it with its
    /// request in flight, which a dead connection can hold for minutes.
    fn interrupt(&mut self) -> Option<Effect> {
        if self.edit.as_mut().is_some_and(Edit::abandon) {
            self.current.tree.forget_listing();
            return Some(Effect::AbandonRecursiveDelete);
        }
        let level = &mut self.current;
        let query_stopped = level.stop_waiting();
        let listing_stopped = level.tree.cancel_listing();
        let edit_stopped = self.edit.as_mut().is_some_and(Edit::stop_waiting);
        if query_stopped || listing_stopped || edit_stopped {
            return Some(Effect::Cancel);
        }
        if self.popup.take().is_some()
            || self.edit.take().is_some()
            || self.new_field.take().is_some()
            || self.filter_editor.take().is_some()
        {
            return None;
        }
        Some(Effect::Quit)
    }

    /// Opens the editor `choice` asks for at the cursor: the one-line editor, or the external
    /// editor, which the effect runs.
    fn edit_value(&mut self, choice: EditorChoice) -> Option<Effect> {
        let view = self.value_view();
        let draft = match self.edit_target(choice)? {
            EditTarget::Line(editor) => Draft::Value(editor),
            EditTarget::Field { path, value } => {
                Draft::External(ExternalDraft::field(path, value, choice, &view))
            }
            EditTarget::Document(document) => {
                Draft::External(ExternalDraft::document(document, &view))
            }
        };
        let document = self.current.selected_document()?;
        self.edit = Some(Edit::editing(document, draft));
        self.popup = None;
        self.external_editor()
    }

    /// The effect that opens the external editor, while the edit is in it.
    fn external_editor(&self) -> Option<Effect> {
        let draft = self.edit.as_ref()?.external_draft()?;
        Some(Effect::OpenEditor(draft.file()))
    }

    /// Takes how the external editor ended. A text that changes the value goes to its
    /// confirmation, and one that does not read stays with its error. A text that reads as the
    /// value the document holds, the template of a new document saved as it opened, and an
    /// editor that failed end the edit with nothing written.
    fn editor_closed(&mut self, outcome: FsqResult<EditorOutcome>) {
        let Some(draft) = self.edit.as_mut().and_then(Edit::external_draft_mut) else {
            return;
        };
        match outcome {
            Ok(EditorOutcome::Saved(text)) => {
                draft.keep(text);
                self.edit = if draft.is_untouched_template() {
                    None
                } else {
                    self.edit.take().and_then(Edit::submitted)
                };
            }
            Ok(EditorOutcome::Failed) => self.edit = None,
            Err(error) => draft.fail(error),
        }
    }

    /// Asks to confirm the delete `d` stands for. The delete of a document lists its
    /// subcollections first, unless its tree has them, so that the confirmation can name what
    /// stays.
    fn delete(&mut self) -> Option<Effect> {
        let change = self.deletion_at_cursor()?;
        let level = &self.current;
        let document = level.selected_document()?;
        let deletes_document = matches!(change, Change::Document(None));
        let listed = !matches!(
            level.tree.listing(),
            Listing::NotListed | Listing::Failed(_)
        );
        let name = document.name.clone();
        self.edit = Some(Edit::confirming(document, change));
        self.popup = None;
        if !deletes_document || listed {
            return None;
        }
        self.current.tree.listing_started();
        Some(Effect::ListSubcollections { document: name })
    }

    /// Opens the external editor on a new document of the current collection, with no fields or
    /// with those of `copied`, from the documents pane.
    fn create_document(&mut self, copied: Option<&FirestoreDocument>) -> Option<Effect> {
        if self.focus != Pane::Documents {
            return None;
        }
        let draft = ExternalDraft::new_document(&self.current.path, copied, &self.value_view());
        self.edit = Some(Edit::creating(draft));
        self.external_editor()
    }

    /// Opens the prompt for the name of a field to add, where `a` adds one.
    fn add_field(&mut self) {
        let Some(parent) = self.new_field_parent() else {
            return;
        };
        if let Some(document) = self.current.selected_document() {
            self.new_field = Some(NewField::new(document, parent));
            self.popup = None;
        }
    }

    /// Starts the edit of the value of the field being added, once its type is picked: in the
    /// value editor, in the external editor, which the effect opens, or at the confirmation.
    fn pick_field_type(&mut self) -> Option<Effect> {
        let edit = self.new_field.as_ref()?.edit(&self.value_view())?;
        self.new_field = None;
        self.edit = Some(edit);
        self.external_editor()
    }

    fn confirm(&mut self) -> Option<Effect> {
        if self.waits_for_listing() {
            return None;
        }
        self.edit.as_mut()?.write().map(Effect::Write)
    }

    fn confirm_recursive(&mut self) -> Option<Effect> {
        if !self.offers_recursive_delete() {
            return None;
        }
        self.edit
            .as_mut()?
            .delete_recursively()
            .map(Effect::DeleteRecursively)
    }

    /// Whether `R` deletes the document being confirmed with every document under it: the change
    /// is the delete of the document, `y` would write it now, and its listing found
    /// subcollections.
    pub fn offers_recursive_delete(&self) -> bool {
        let has_subcollections = matches!(
            self.current.tree.listing(),
            Listing::Listed(collection_ids) if !collection_ids.is_empty()
        );
        has_subcollections
            && self
                .edit
                .as_ref()
                .is_some_and(|edit| edit.deletes_document() && edit.can_write())
    }

    /// Takes how the recursive delete ended, unless the edit stopped waiting for it. A
    /// document that went leaves the level as a deleted one does. One found changed before
    /// anything was deleted is read again, as after a stale write. One that stays otherwise keeps
    /// the confirmation open on how far the delete got, and its subcollections are listed again
    /// when next asked for, since the delete changed them.
    fn recursively_deleted(&mut self, outcome: FsqResult<RecursiveOutcome>) -> Option<Effect> {
        let stage = self.edit.as_ref().and_then(Edit::stage);
        if !matches!(stage, Some(Stage::DeletingRecursively(_))) {
            return None;
        }
        let partial = match outcome {
            Ok(RecursiveOutcome::Deleted) => {
                let edit = self.edit.take()?;
                self.current.remove(edit.document()?);
                return None;
            }
            Ok(RecursiveOutcome::Partial(PartialDelete {
                deleted: 0,
                halt: Halt::Stale,
            })) => return self.read_edited_again(),
            Ok(RecursiveOutcome::Partial(partial)) => Ok(partial),
            Err(error) => Err(error),
        };
        self.edit.as_mut()?.end_partly(partial);
        self.current.tree.forget_listing();
        None
    }

    /// Reads the document of the edit again, after a write found it other than it was read.
    fn read_edited_again(&mut self) -> Option<Effect> {
        let edit = self.edit.as_mut()?;
        let document = edit.document()?.to_string();
        edit.wait_for_read();
        Some(Effect::ReadDocument { document })
    }

    /// Whether the delete of a document being confirmed waits for the listing of its
    /// subcollections, which its confirmation names before `y` can write it.
    pub fn waits_for_listing(&self) -> bool {
        self.edit.as_ref().is_some_and(Edit::deletes_document) && self.current.tree.is_listing()
    }

    /// Takes the answer to the write, unless the edit stopped waiting for it. A
    /// document written or deleted ends the edit, and the level shows it as Firestore returned
    /// it, without reading the documents again: in place, or as a new document under the cursor
    /// when it was written where none was. A stale write reads the document again.
    fn written(&mut self, outcome: FsqResult<WriteOutcome>) -> Option<Effect> {
        let stage = self.edit.as_ref().and_then(Edit::stage);
        if !matches!(stage, Some(Stage::Writing)) {
            return None;
        }
        match outcome {
            Ok(WriteOutcome::Written(document)) => match self.edit.take()?.last_read() {
                Some(_) => self.current.patch(document),
                None => self.current.insert(document),
            },
            Ok(WriteOutcome::Deleted) => {
                let edit = self.edit.take()?;
                self.current.remove(edit.document()?);
            }
            Ok(WriteOutcome::Stale) => return self.read_edited_again(),
            Err(error) => {
                if let Some(edit) = &mut self.edit {
                    edit.fail(error);
                }
            }
        }
        None
    }

    /// Takes the document as read again, unless the edit stopped waiting for it: the level shows
    /// it, as a new document when the level no longer did, or leaves it out when it no longer
    /// exists, and the edit shows its change over it. For a new document found under its name,
    /// one that holds the fields of the create is the create written, and any other waits for
    /// `e` to give the new one another name.
    fn document_read(&mut self, outcome: FsqResult<Option<FirestoreDocument>>) {
        let reading = |edit: &&mut Edit| matches!(edit.stage(), Some(Stage::Reading));
        let Some(edit) = self.edit.as_mut().filter(reading) else {
            return;
        };
        match outcome {
            Ok(Some(stored)) if edit.created(&stored) => {
                self.edit = None;
                self.current.insert(stored);
            }
            Ok(Some(_)) if edit.creates() => edit.refuse_existing(),
            Ok(read) => {
                match (&read, edit.document()) {
                    (Some(document), _) if self.current.shows(&document.name) => {
                        self.current.patch(document.clone())
                    }
                    (Some(document), _) => self.current.insert(document.clone()),
                    (None, Some(name)) => self.current.remove(name),
                    (None, None) => {}
                }
                edit.read_again(read);
            }
            Err(error) => edit.fail(error),
        }
    }

    /// Keeps the answer to the query, unless the browser stopped waiting for it. A
    /// filter that fails opens in the editor to be fixed, unless the editor is open already with
    /// what the user is typing. The first read without a filter, and a read again with the
    /// filter of the documents on show, such as a reload, fail for a reason the filter cannot
    /// fix, so the keys stay with the panes. Documents read again with the filter they were read
    /// with keep the selected document and its tree, while it is among them. The popup of a value
    /// closes, since its keys act on the row under the cursor, which the documents read may have
    /// moved or changed.
    fn loaded(&mut self, outcome: FsqResult<Vec<FirestoreDocument>>) {
        let level = &mut self.current;
        let filter = match &mut level.load {
            Load::Pending { filter, .. } => std::mem::take(filter),
            Load::Done | Load::Stopped { .. } | Load::Failed { .. } => return,
        };
        level.load = Load::Done;
        match outcome {
            Ok(documents) => {
                let kept = level
                    .selected_document()
                    .filter(|_| level.filter == filter)
                    .and_then(|selected| {
                        documents
                            .iter()
                            .position(|document| document.name == selected.name)
                    });
                if let Some(Popup::Value) = self.popup {
                    self.popup = None;
                }
                self.history.add(&filter);
                level.documents = Some(documents);
                level.created.clear();
                level.filter = filter;
                match kept {
                    Some(position) => level.selected = position,
                    None => {
                        level.selected = 0;
                        level.tree = Tree::default();
                    }
                }
                let selected = level
                    .documents
                    .as_ref()
                    .and_then(|documents| documents.get(level.selected));
                if let Some(document) = selected {
                    level.tree.keep_cursor_in(document);
                }
            }
            Err(error) => {
                let fixable =
                    filter != level.filter || (level.documents.is_none() && !filter.is_empty());
                if fixable {
                    self.filter_editor
                        .get_or_insert_with(|| FilterEditor::from(&filter));
                }
                level.load = Load::Failed { error, filter };
            }
        }
    }

    /// What Ctrl-G shows the whole error of: while the filter is in the editor, its failed query;
    /// else a failed listing, else a failed query.
    pub fn failure(&self) -> Option<Failure> {
        let level = &self.current;
        let query_failed = matches!(level.load, Load::Failed { .. });
        let listing_failed = matches!(level.tree.listing(), Listing::Failed(_));
        match (self.filter_editor.is_some(), query_failed, listing_failed) {
            (true, true, _) | (false, true, false) => Some(Failure::Query),
            (false, _, true) => Some(Failure::Listing),
            (true, false, _) | (false, false, false) => None,
        }
    }

    /// The error of `failure`, while the current level still has it.
    pub fn error(&self, failure: Failure) -> Option<&FsqError> {
        let level = &self.current;
        match (failure, &level.load, level.tree.listing()) {
            (Failure::Query, Load::Failed { error, .. }, _)
            | (Failure::Listing, _, Listing::Failed(error)) => Some(error),
            _ => None,
        }
    }

    pub fn mode(&self) -> Mode {
        match (
            &self.popup,
            self.edit.as_ref().map(Edit::step),
            self.new_field.as_ref().map(NewField::step),
            &self.filter_editor,
        ) {
            (Some(_), _, _, _) => Mode::Popup,
            (None, Some(Step::Editing(Draft::Value(_))), _, _) => Mode::ValueEditor,
            (None, Some(Step::Editing(Draft::External(_))), _, _) => Mode::ExternalEditor,
            (None, Some(Step::Confirming(_)), _, _) => Mode::Confirmation,
            (None, None, Some(NewFieldStep::Naming { .. }), _) => Mode::FieldName,
            (None, None, Some(NewFieldStep::Typing { .. }), _) => Mode::FieldType,
            (None, None, None, Some(_)) => Mode::FilterEditor,
            (None, None, None, None) => Mode::Panes,
        }
    }

    /// The change to a document being edited or confirmed.
    pub fn edit(&self) -> Option<&Edit> {
        self.edit.as_ref()
    }

    pub fn new_field(&self) -> Option<&NewField> {
        self.new_field.as_ref()
    }

    pub fn popup(&self) -> Option<&Popup> {
        self.popup.as_ref()
    }

    pub fn level(&self) -> &Level {
        &self.current
    }

    /// Whether the current level waits for its documents or its subcollections, or a change
    /// waits for its write.
    pub fn is_waiting(&self) -> bool {
        matches!(self.current.load, Load::Pending { .. })
            || self.current.tree.is_listing()
            || self.edit.as_ref().is_some_and(Edit::is_waiting)
    }

    pub fn focus(&self) -> Pane {
        self.focus
    }

    pub fn filter_editor(&self) -> Option<&FilterEditor> {
        self.filter_editor.as_ref()
    }

    /// Whether going back leads anywhere: to the collection the current one was opened from, or
    /// from a root collection to the list of the root collections.
    pub fn can_go_back(&self) -> bool {
        !self.parents.is_empty() || self.current.path.parent().is_none()
    }

    pub fn documents_path(&self) -> &str {
        &self.documents_path
    }

    /// Takes the filters this browser and the ones before it ran, for the next browser, and leaves
    /// this one none to recall.
    pub fn take_history(&mut self) -> FilterHistory {
        std::mem::take(&mut self.history)
    }

    /// The row under the tree cursor and its document, while the tree has the focus.
    pub fn tree_cursor(&self) -> Option<(&FirestoreDocument, Row<'_>)> {
        let level = &self.current;
        let document = level
            .selected_document()
            .filter(|_| self.focus == Pane::Tree)?;
        Some((document, level.tree.cursor_row(document)?))
    }

    /// Whether `e`, or `E` for [`EditorChoice::External`], edits something at the cursor.
    pub fn edits_at_cursor(&self, choice: EditorChoice) -> bool {
        self.edit_target(choice).is_some()
    }

    /// What `e`, or `E` for [`EditorChoice::External`], edits at the cursor, also from the popup
    /// that shows the value whole: the field under the tree cursor, or the array it is inside,
    /// since arrays are written whole, and in the documents pane the selected document. `None`
    /// where the key does nothing, as `e` does on a null.
    fn edit_target(&self, choice: EditorChoice) -> Option<EditTarget<'_>> {
        if let Some(Popup::Error(_) | Popup::Help) = &self.popup {
            return None;
        }
        if self.focus == Pane::Documents {
            return self.current.selected_document().map(EditTarget::Document);
        }
        let (document, Row::Field { path, value, .. }) = self.tree_cursor()? else {
            return None;
        };
        let field = path.written_field()?;
        let written = NodePath::from(&field);
        if written != path {
            let array = written.value_in(document)?;
            return Some(EditTarget::Field {
                path: field,
                value: array,
            });
        }
        match choice {
            EditorChoice::External => Some(EditTarget::Field { path: field, value }),
            EditorChoice::Fitting => match ValueEditor::new(&path, value, &self.value_view()) {
                Some(editor) => Some(EditTarget::Line(editor)),
                None if matches!(value.value_type, None | Some(ValueType::NullValue(_))) => None,
                None => Some(EditTarget::Field { path: field, value }),
            },
        }
    }

    /// The change `d` asks to confirm: the delete of the field under the tree cursor, also from
    /// the popup that shows its value, or in the documents pane of the selected document. `None`
    /// on an element of an array, which is not deleted alone.
    pub fn deletion_at_cursor(&self) -> Option<Change> {
        if let Some(Popup::Error(_) | Popup::Help) = &self.popup {
            return None;
        }
        match self.focus {
            Pane::Documents => self
                .current
                .selected_document()
                .map(|_| Change::Document(None)),
            Pane::Tree => match self.tree_cursor()? {
                (_, Row::Field { path, .. }) => Some(Change::Field {
                    path: path.mask()?,
                    value: None,
                }),
                _ => None,
            },
        }
    }

    /// Where `a` adds a field: in the map the value popup shows, or in the open map under the
    /// tree cursor. Otherwise the field goes next to the row under the cursor, also while the
    /// popup shows its value, and on the group of subcollections it goes among the document's own
    /// fields. `None` on an open array and inside one, since an array is written whole, and on a
    /// subcollection.
    pub fn new_field_parent(&self) -> Option<FieldParent> {
        let in_popup = match &self.popup {
            Some(Popup::Error(_) | Popup::Help) => return None,
            Some(Popup::Value) => true,
            None => false,
        };
        match self.tree_cursor()?.1 {
            Row::Field { path, value, fold }
                if is_map(value) && (in_popup || fold == Fold::Expanded) =>
            {
                path.mask().map(FieldParent::Map)
            }
            Row::Field {
                fold: Fold::Expanded,
                ..
            } => None,
            Row::Field { path, .. } => Some(path.mask()?.parent()),
            Row::Subcollections(_) => Some(FieldParent::Document),
            Row::Subcollection(_) => None,
        }
    }

    /// The filter `f` opens the editor with: the documents whose field at the tree cursor holds
    /// the same leaf value.
    pub fn filter_on_cursor(&self) -> Option<FilterTail> {
        match self.tree_cursor()? {
            (
                _,
                Row::Field {
                    path,
                    value,
                    fold: Fold::Leaf,
                },
            ) => FilterTail::matching(&path, value),
            _ => None,
        }
    }

    /// What `y` or `Y` puts on the clipboard: the value under the tree cursor or in the value
    /// popup, or its path as the bottom border of the tree shows it.
    fn copy_text(&self, copied: Copied) -> Option<String> {
        if let Some(Popup::Error(_) | Popup::Help) = &self.popup {
            return None;
        }
        match (copied, self.tree_cursor()?) {
            (Copied::Value, (_, Row::Field { value, .. })) => Some(self.clipboard_value(value)),
            (Copied::Value, _) => None,
            (Copied::Path, (document, row)) => Some(self.row_path(&row, document)),
        }
    }

    /// `value` as it pastes: a string as its text, and any other value as compact JSON in the
    /// tagged encoding `fsq export` writes, which reads back to the same Firestore type.
    fn clipboard_value(&self, value: &Value) -> String {
        if let Some(ValueType::StringValue(text)) = &value.value_type {
            return text.clone();
        }
        self.value_view().tagged_json(value).to_string()
    }

    /// Where `row` of the tree of `document` points: a field path as SQL reads it, a collection
    /// path, and for the group of subcollections, the path of the document they are under.
    pub fn row_path(&self, row: &Row<'_>, document: &FirestoreDocument) -> String {
        let document_path =
            FirestoreDb::relative_document_name(self.documents_path(), &document.name);
        match row {
            Row::Field { path, .. } => FieldPath::from(path).to_string(),
            Row::Subcollections(_) => document_path.to_string(),
            Row::Subcollection(collection_id) => {
                CollectionPath::in_document(document_path, collection_id.clone()).to_string()
            }
        }
    }
}

/// Whether `value` is a map, which a vector, stored as a map with a type marker, is not.
fn is_map(value: &Value) -> bool {
    matches!(value.value_type, Some(ValueType::MapValue(_))) && !FirestoreVector::is_vector(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browse::fixtures::{
        browser_of, field_path, opened, point_at, save, stored, unchanged_since, READ_AT,
        WRITTEN_AT,
    };
    use crate::browse::new_field::FieldType;
    use crate::browse::write::{Confirmation, Note, Stage, ValueChange, WriteOperation};
    use crate::errors::{
        GeoPointProblem, InvalidEditedText, InvalidFieldName, InvalidValueText, ValueTextProblem,
    };
    use crate::render::fixtures::{document, draft, dune, string, value, DOCUMENTS_PATH};
    use firestore::gcloud_sdk::google::firestore::v1::value::ValueType;
    use firestore::gcloud_sdk::google::firestore::v1::{ArrayValue, MapValue};
    use firestore::gcloud_sdk::prost_types::Timestamp;
    use firestore::FirestoreWritePrecondition;
    use std::collections::HashMap;

    fn books(filter: &str) -> DocumentsQuery {
        DocumentsQuery {
            collection: "books".parse().expect("a collection path"),
            filter: FilterTail::from(filter),
        }
    }

    fn orders() -> FirestoreCollectionId {
        "orders".parse().expect("a collection ID")
    }

    fn query_of(effect: Option<Effect>) -> DocumentsQuery {
        match effect {
            Some(Effect::Query(query)) => query,
            other => panic!("no query: {other:?}"),
        }
    }

    /// A browser of `books` that has read `draft` and `dune`, in that order.
    fn browser() -> Browser {
        browser_of("books", "", vec![draft(), dune()])
    }

    /// Opens the filter editor, types `text` into it and runs it.
    fn run_filter(browser: &mut Browser, text: &str) -> DocumentsQuery {
        browser.update(Message::EditFilter);
        for typed in text.chars() {
            browser.update(Message::Edit(LineEdit::Insert(typed)));
        }
        query_of(browser.update(Message::RunFilter))
    }

    fn edited_text(browser: &Browser) -> Option<&str> {
        browser.filter_editor().map(|editor| editor.line().text())
    }

    fn selected_id(browser: &Browser) -> Option<&str> {
        browser
            .level()
            .selected_document()
            .and_then(|document| document.name.rsplit('/').next())
    }

    /// Selects `dune`, lists its subcollections as `orders`, and puts the cursor on `orders`.
    fn list_orders(browser: &mut Browser) {
        browser.update(Message::Move(Movement::Down(1)));
        browser.update(Message::Expand);
        browser.update(Message::Move(Movement::Last));
        let Some(Effect::ListSubcollections { .. }) = browser.update(Message::Expand) else {
            panic!("no listing")
        };
        browser.update(Message::CollectionsListed {
            outcome: Ok(vec![orders()]),
        });
        browser.update(Message::Move(Movement::Last));
    }

    /// Selects `dune`, lists its subcollections as `orders`, and opens `orders`.
    fn open_orders(browser: &mut Browser) -> Option<Effect> {
        list_orders(browser);
        browser.update(Message::Expand)
    }

    #[test]
    fn a_filter_without_a_limit_reads_the_first_hundred_documents() {
        assert_eq!(books("").sql(), "SELECT * FROM `books`\nLIMIT 100");
        assert_eq!(
            books("WHERE note = 'no limit' -- or offset").sql(),
            "SELECT * FROM `books`\nWHERE note = 'no limit' -- or offset\nLIMIT 100"
        );
        assert_eq!(
            books("WHERE genre = 'sf' ORDER BY title limit 5").sql(),
            "SELECT * FROM `books`\nWHERE genre = 'sf' ORDER BY title limit 5"
        );
        assert_eq!(
            books("ORDER BY title OFFSET 10").sql(),
            "SELECT * FROM `books`\nORDER BY title OFFSET 10\nLIMIT 100"
        );
    }

    #[test]
    fn a_field_named_limit_is_not_a_limit_of_the_query() {
        for filter in ["WHERE quota.limit > 5", "WHERE limit > 5", "ORDER BY limit"] {
            assert_eq!(
                books(filter).sql(),
                format!("SELECT * FROM `books`\n{filter}\nLIMIT 100")
            );
        }
    }

    #[test]
    fn a_filter_ends_without_the_semicolon_that_ends_the_statement() {
        assert_eq!(
            books("WHERE genre = 'sf';").sql(),
            "SELECT * FROM `books`\nWHERE genre = 'sf'\nLIMIT 100"
        );
        assert_eq!(
            books("WHERE genre = 'sf' LIMIT 5 ;").sql(),
            "SELECT * FROM `books`\nWHERE genre = 'sf' LIMIT 5"
        );
    }

    #[test]
    fn a_limit_inside_parentheses_is_not_the_limit_of_the_query() {
        let filter = "WHERE EXISTS(SELECT * FROM subcollection('orders') LIMIT 1)";

        assert_eq!(
            books(filter).sql(),
            format!("SELECT * FROM `books`\n{filter}\nLIMIT 100")
        );
    }

    #[test]
    fn a_subcollection_is_read_by_its_full_quoted_path() {
        let mut browser = browser();

        let query = query_of(open_orders(&mut browser));

        assert_eq!(query.sql(), "SELECT * FROM `books/dune/orders`\nLIMIT 100");
        assert_eq!(browser.level().path(), &query.collection);
        assert_eq!(browser.focus(), Pane::Documents);
    }

    #[test]
    fn going_back_from_a_subcollection_returns_to_the_document_it_was_opened_from() {
        let mut browser = browser();
        open_orders(&mut browser);

        let back = browser.update(Message::Back);

        assert_eq!(back, Some(Effect::Cancel));
        assert_eq!(browser.level().path().to_string(), "books");
        assert_eq!(selected_id(&browser), Some("dune"));
    }

    #[test]
    fn going_down_stops_the_query_of_the_level_it_leaves_and_it_stays_stopped() {
        let mut browser = browser();
        list_orders(&mut browser);
        query_of(browser.update(Message::Reload));
        query_of(browser.update(Message::Expand));

        let back = browser.update(Message::Back);
        browser.update(Message::DocumentsLoaded {
            outcome: Ok(Vec::new()),
        });

        assert_eq!(back, Some(Effect::Cancel));
        assert_eq!(browser.level().path().to_string(), "books");
        assert!(matches!(browser.level().load(), Load::Stopped { .. }));
        assert_eq!(browser.level().documents().map(<[_]>::len), Some(2));
    }

    #[test]
    fn nothing_under_a_document_opens_while_its_subcollections_are_listed() {
        let mut browser = browser();
        browser.update(Message::Expand);
        browser.update(Message::Move(Movement::Last));
        let listing = browser.update(Message::Expand);
        browser.update(Message::Move(Movement::Last));
        let again = browser.update(Message::Expand);

        assert!(matches!(listing, Some(Effect::ListSubcollections { .. })));
        assert_eq!(again, None);
        assert_eq!(browser.level().path().to_string(), "books");
        assert!(browser.is_waiting());
    }

    #[test]
    fn a_listing_is_dropped_once_the_cursor_moves_to_another_document() {
        let mut browser = browser();
        browser.update(Message::Expand);
        browser.update(Message::Move(Movement::Last));
        let Some(Effect::ListSubcollections { .. }) = browser.update(Message::Expand) else {
            panic!("no listing")
        };
        browser.update(Message::SwitchPane);
        browser.update(Message::Move(Movement::Down(1)));
        browser.update(Message::CollectionsListed {
            outcome: Ok(vec![orders()]),
        });

        assert!(!browser.is_waiting());
        assert!(matches!(
            browser.level().tree().listing(),
            Listing::NotListed
        ));
        browser.update(Message::SwitchPane);
        browser.update(Message::Move(Movement::Last));
        let Some(Effect::ListSubcollections { document, .. }) = browser.update(Message::Expand)
        else {
            panic!("no listing")
        };
        assert_eq!(document, dune().name);
    }

    #[test]
    fn going_back_from_a_root_collection_asks_for_the_list_of_collections() {
        let mut browser = browser();

        assert!(browser.can_go_back());
        assert_eq!(
            browser.update(Message::Back),
            Some(Effect::BackToCollections)
        );
    }

    #[test]
    fn going_back_from_a_collection_in_a_document_has_nowhere_to_go() {
        let (mut browser, _) = Browser::open(
            "users/alice/orders".parse().expect("a collection path"),
            FilterTail::default(),
            DOCUMENTS_PATH,
            FilterHistory::default(),
        );

        assert!(!browser.can_go_back());
        assert_eq!(browser.update(Message::Back), None);
    }

    #[test]
    fn the_effective_limit_is_the_count_of_the_filter_else_the_default() {
        assert_eq!(FilterTail::default().effective_limit(), Some(100));
        assert_eq!(
            FilterTail::from("WHERE quota.limit > 5").effective_limit(),
            Some(100)
        );
        assert_eq!(
            FilterTail::from("ORDER BY title LIMIT 5").effective_limit(),
            Some(5)
        );
        assert_eq!(
            FilterTail::from("ORDER BY title LIMIT 2 + 3").effective_limit(),
            None
        );
    }

    #[test]
    fn a_failed_filter_keeps_the_documents_and_reopens_in_the_editor_until_it_answers() {
        let mut browser = browser();

        run_filter(&mut browser, "WHERE pagez > 100");
        browser.update(Message::DocumentsLoaded {
            outcome: Err(FsqError::NoProject),
        });

        assert!(matches!(
            browser.level().load(),
            Load::Failed {
                error: FsqError::NoProject,
                ..
            }
        ));
        assert_eq!(browser.level().documents().map(<[_]>::len), Some(2));
        assert_eq!(browser.level().filter(), &FilterTail::default());
        assert_eq!(edited_text(&browser), Some("WHERE pagez > 100"));
        browser.update(Message::CancelFilter);
        browser.update(Message::EditFilter);
        assert_eq!(edited_text(&browser), Some("WHERE pagez > 100"));
        query_of(browser.update(Message::RunFilter));
        browser.update(Message::DocumentsLoaded {
            outcome: Ok(vec![dune()]),
        });
        assert_eq!(
            browser.level().filter(),
            &FilterTail::from("WHERE pagez > 100")
        );
    }

    #[test]
    fn a_first_read_with_a_filter_that_fails_opens_it_in_the_editor_and_one_without_does_not() {
        let (mut filtered, _) = opened("books", "WHERE pagez > 100");
        filtered.update(Message::DocumentsLoaded {
            outcome: Err(FsqError::NoProject),
        });
        assert_eq!(edited_text(&filtered), Some("WHERE pagez > 100"));
        query_of(filtered.update(Message::RunFilter));
        filtered.update(Message::DocumentsLoaded {
            outcome: Err(FsqError::NoProject),
        });
        assert_eq!(edited_text(&filtered), Some("WHERE pagez > 100"));

        let (mut unfiltered, _) = opened("books", "");
        unfiltered.update(Message::DocumentsLoaded {
            outcome: Err(FsqError::NoProject),
        });
        assert_eq!(unfiltered.mode(), Mode::Panes);
    }

    #[test]
    fn a_failure_leaves_a_filter_being_typed_as_it_is() {
        let mut browser = browser();
        run_filter(&mut browser, "WHERE pagez > 100");
        browser.update(Message::EditFilter);
        browser.update(Message::Edit(LineEdit::DeleteWordBefore));

        browser.update(Message::DocumentsLoaded {
            outcome: Err(FsqError::NoProject),
        });

        assert_eq!(edited_text(&browser), Some("WHERE pagez > "));
    }

    #[test]
    fn a_stopped_query_drops_its_late_answer_and_reopens_with_slash() {
        let mut browser = browser();
        run_filter(&mut browser, "WHERE pages > 100");

        assert_eq!(browser.update(Message::Interrupt), Some(Effect::Cancel));
        browser.update(Message::DocumentsLoaded {
            outcome: Ok(Vec::new()),
        });

        assert!(matches!(browser.level().load(), Load::Stopped { .. }));
        assert_eq!(browser.level().documents().map(<[_]>::len), Some(2));
        assert!(browser.filter_editor().is_none());
        browser.update(Message::EditFilter);
        assert_eq!(edited_text(&browser), Some("WHERE pages > 100"));
    }

    #[test]
    fn ctrl_c_stops_a_load_then_closes_the_popup_then_the_filter_editor_then_quits() {
        let mut browser = browser();
        run_filter(&mut browser, "WHERE pages > 100");
        browser.update(Message::EditFilter);
        browser.update(Message::ShowHelp);

        assert_eq!(browser.update(Message::Interrupt), Some(Effect::Cancel));
        assert_eq!(browser.mode(), Mode::Popup);
        assert_eq!(browser.update(Message::Interrupt), None);
        assert_eq!(browser.mode(), Mode::FilterEditor);
        assert_eq!(browser.update(Message::Interrupt), None);
        assert_eq!(browser.mode(), Mode::Panes);
        assert_eq!(browser.update(Message::Interrupt), Some(Effect::Quit));
    }

    #[test]
    fn ctrl_c_that_closes_the_popup_keeps_the_error_of_a_failed_query() {
        let mut browser = browser();
        answered(&mut browser, "WHERE pagez > 100", Err(FsqError::NoProject));
        browser.update(Message::CancelFilter);
        browser.update(Message::ShowHelp);

        assert_eq!(browser.update(Message::Interrupt), None);

        assert_eq!(browser.mode(), Mode::Panes);
        assert_eq!(browser.failure(), Some(Failure::Query));
    }

    #[test]
    fn a_failed_first_read_keeps_its_error_when_ctrl_c_closes_the_filter_editor() {
        let (mut browser, _) = opened("books", "WHERE pagez > 100");
        browser.update(Message::DocumentsLoaded {
            outcome: Err(FsqError::NoProject),
        });

        assert_eq!(browser.update(Message::Interrupt), None);

        assert_eq!(browser.mode(), Mode::Panes);
        assert_eq!(browser.failure(), Some(Failure::Query));
    }

    #[test]
    fn a_paste_goes_only_into_a_filter_editor_without_a_popup_over_it() {
        let mut browser = browser();
        browser.update(Message::Paste("q".to_string()));
        assert!(browser.filter_editor().is_none());

        browser.update(Message::EditFilter);
        browser.update(Message::ShowHelp);
        browser.update(Message::Paste(" AND".to_string()));
        browser.update(Message::ClosePopup);
        browser.update(Message::Paste("WHERE".to_string()));

        assert_eq!(edited_text(&browser), Some("WHERE"));
    }

    #[test]
    fn the_cursor_stops_at_the_first_and_the_last_document() {
        let mut browser = browser();

        browser.update(Message::Move(Movement::Up(1)));
        assert_eq!(selected_id(&browser), Some("draft"));
        browser.update(Message::Move(Movement::Down(10)));
        assert_eq!(selected_id(&browser), Some("dune"));
        browser.update(Message::Move(Movement::Down(1)));
        assert_eq!(selected_id(&browser), Some("dune"));
        browser.update(Message::Move(Movement::First));
        assert_eq!(selected_id(&browser), Some("draft"));
    }

    /// The path of the field under the tree cursor of the selected document.
    fn cursor_path(browser: &Browser) -> Option<NodePath> {
        let level = browser.level();
        match level.tree().cursor_row(level.selected_document()?)? {
            Row::Field { path, .. } => Some(path),
            _ => None,
        }
    }

    fn has_open_map(browser: &Browser) -> bool {
        let level = browser.level();
        let document = level.selected_document().expect("a document");
        level
            .tree()
            .rows(document)
            .iter()
            .any(|row| row.depth() > 0 && matches!(row, Row::Field { .. }))
    }

    /// `dune` under another ID.
    fn dune_messiah() -> FirestoreDocument {
        let mut sequel = dune();
        sequel.name = sequel.name.replace("dune", "dune-messiah");
        sequel
    }

    /// Opens `address` in the tree of the first document, puts the cursor on its city, and gives
    /// the focus back to the documents.
    fn on_city(browser: &mut Browser) {
        browser.update(Message::Expand);
        browser.update(Message::Expand);
        browser.update(Message::Move(Movement::Down(1)));
        browser.update(Message::SwitchPane);
    }

    #[test]
    fn another_document_keeps_the_open_maps_and_the_cursor_on_the_same_path() {
        let mut browser = browser_of("books", "", vec![dune(), dune_messiah()]);
        on_city(&mut browser);
        assert_eq!(
            cursor_path(&browser),
            Some(field_path(&["address", "city"]))
        );

        browser.update(Message::Move(Movement::Down(1)));

        assert_eq!(selected_id(&browser), Some("dune-messiah"));
        assert!(has_open_map(&browser));
        assert_eq!(
            cursor_path(&browser),
            Some(field_path(&["address", "city"]))
        );
    }

    #[test]
    fn the_cursor_falls_back_to_the_nearest_path_the_next_document_has() {
        let mut one_tag = dune();
        one_tag.name = one_tag.name.replace("dune", "one-tag");
        let tags = Value {
            value_type: Some(ValueType::ArrayValue(ArrayValue {
                values: vec![string("sf")],
            })),
        };
        one_tag.fields.insert("tags".to_string(), tags);
        let mut browser = browser_of("books", "", vec![dune(), one_tag]);
        browser.update(Message::Expand);
        browser.update(Message::Move(Movement::Down(10)));
        browser.update(Message::Expand);
        browser.update(Message::Move(Movement::Down(2)));
        assert_eq!(cursor_path(&browser).map(|at| at.depth()), Some(1));
        browser.update(Message::SwitchPane);

        browser.update(Message::Move(Movement::Down(1)));

        assert_eq!(cursor_path(&browser), Some(field_path(&["tags"])));
        assert_eq!(browser.level().tree().cursor(), 10);
    }

    #[test]
    fn a_new_query_starts_with_the_tree_collapsed() {
        let mut browser = browser_of("books", "", vec![dune(), dune_messiah()]);
        on_city(&mut browser);

        run_filter(&mut browser, "WHERE pages > 100");
        browser.update(Message::DocumentsLoaded {
            outcome: Ok(vec![dune(), dune_messiah()]),
        });

        assert!(!has_open_map(&browser));
        assert_eq!(browser.level().tree().cursor(), 0);
    }

    /// Runs `filter` in place of the one in the editor, and answers it with `outcome`.
    fn answered(browser: &mut Browser, filter: &str, outcome: FsqResult<Vec<FirestoreDocument>>) {
        browser.update(Message::EditFilter);
        browser.update(Message::Edit(LineEdit::DeleteToStart));
        browser.update(Message::Paste(filter.to_string()));
        query_of(browser.update(Message::RunFilter));
        browser.update(Message::DocumentsLoaded { outcome });
    }

    /// The text of the editor after each of `recalls`.
    fn recalled(browser: &mut Browser, recalls: &[Recall]) -> Vec<String> {
        recalls
            .iter()
            .map(|recall| {
                browser.update(Message::Recall(*recall));
                edited_text(browser).unwrap_or_default().to_string()
            })
            .collect()
    }

    #[test]
    fn up_and_down_recall_the_filters_that_ran_most_recent_first_and_keep_the_draft() {
        let mut browser = browser();
        for filter in [
            "WHERE pages > 100",
            "WHERE genre = 'sf'",
            "WHERE pages > 100",
        ] {
            answered(&mut browser, filter, Ok(vec![dune()]));
        }
        browser.update(Message::EditFilter);
        browser.update(Message::Edit(LineEdit::DeleteToStart));
        browser.update(Message::Paste("ORDER BY".to_string()));

        let texts = recalled(
            &mut browser,
            &[
                Recall::Older,
                Recall::Older,
                Recall::Older,
                Recall::Newer,
                Recall::Newer,
                Recall::Newer,
            ],
        );

        assert_eq!(
            texts,
            [
                "WHERE pages > 100",
                "WHERE genre = 'sf'",
                "WHERE genre = 'sf'",
                "WHERE pages > 100",
                "ORDER BY",
                "ORDER BY",
            ]
        );
    }

    #[test]
    fn a_filter_that_failed_is_not_recalled() {
        let mut browser = browser();
        answered(&mut browser, "WHERE pages > 100", Ok(vec![dune()]));
        answered(&mut browser, "WHERE pagez > 100", Err(FsqError::NoProject));

        let texts = recalled(&mut browser, &[Recall::Older, Recall::Older, Recall::Newer]);

        assert_eq!(
            texts,
            [
                "WHERE pages > 100",
                "WHERE pages > 100",
                "WHERE pagez > 100"
            ]
        );
    }

    #[test]
    fn the_order_key_is_the_first_field_path_the_documents_are_ordered_by() {
        let order_key = |filter: &str| FilterTail::from(filter).order_key().cloned();

        assert_eq!(
            order_key("WHERE pages > 100 ORDER BY rating DESC, title LIMIT 5"),
            Some(field_path(&["rating"]))
        );
        assert_eq!(
            order_key("ORDER BY address.city"),
            Some(field_path(&["address", "city"]))
        );
        assert_eq!(
            order_key("ORDER BY `unit-price`"),
            Some(field_path(&["unit-price"]))
        );
        for unordered in [
            "",
            "WHERE note = 'ORDER BY rating'",
            "ORDER BY LENGTH(title)",
            "ORDER BY",
        ] {
            assert_eq!(order_key(unordered), None, "{unordered}");
        }
    }

    #[test]
    fn a_query_answer_closes_the_popup_of_a_value() {
        let mut browser = on_field(&["pages"]);
        run_filter(&mut browser, "WHERE pages > 100");
        browser.update(Message::Open);
        let opened = browser.mode();

        browser.update(Message::DocumentsLoaded {
            outcome: Ok(vec![stored(draft(), READ_AT), stored(dune(), READ_AT)]),
        });

        assert_eq!(opened, Mode::Popup);
        assert_eq!(browser.mode(), Mode::Panes);
    }

    /// A browser of `books` that has read `dune` and then `draft`, both as stored at [`READ_AT`],
    /// with the cursor in the tree of `dune` on the field `path` leads to.
    fn on_field(path: &[&str]) -> Browser {
        let mut browser = browser_of(
            "books",
            "",
            vec![stored(dune(), READ_AT), stored(draft(), READ_AT)],
        );
        browser.update(Message::Expand);
        point_at(&mut browser, &field_path(path));
        browser
    }

    fn edit_value(browser: &mut Browser, text: &str) {
        browser.update(Message::EditValue);
        browser.update(Message::Edit(LineEdit::DeleteToStart));
        browser.update(Message::Paste(text.to_string()));
        browser.update(Message::SubmitValue);
    }

    fn write_of(effect: Option<Effect>) -> DocumentWrite {
        match effect {
            Some(Effect::Write(write)) => write,
            other => panic!("no write: {other:?}"),
        }
    }

    fn value_editor_text(browser: &Browser) -> Option<&str> {
        let editor = browser.edit()?.value_editor()?;
        Some(editor.line().text())
    }

    fn rejection(browser: &Browser) -> Option<&ValueTextProblem> {
        match browser.edit()?.value_editor()?.error()? {
            FsqError::InvalidValueText(InvalidValueText { problem, .. }) => Some(problem),
            _ => None,
        }
    }

    fn confirmed_change(browser: &Browser) -> Option<&Change> {
        browser.edit()?.confirmation().map(Confirmation::change)
    }

    fn map(fields: Vec<(&str, Value)>) -> Value {
        let fields = fields
            .into_iter()
            .map(|(name, value)| (name.to_string(), value))
            .collect();
        value(ValueType::MapValue(MapValue { fields }))
    }

    #[test]
    fn y_writes_the_confirmed_value_with_the_update_time_the_document_was_read_with() {
        let mut browser = on_field(&["title"]);

        edit_value(&mut browser, "Dune Messiah");
        assert_eq!(browser.mode(), Mode::Confirmation);
        let write = write_of(browser.update(Message::Confirm));

        assert_eq!(write.document, dune().name);
        assert_eq!(write.precondition, unchanged_since(READ_AT));
        assert_eq!(
            write.operation,
            WriteOperation::Update {
                fields: HashMap::from([("title".to_string(), string("Dune Messiah"))]),
                mask: field_path(&["title"]).mask(),
            }
        );
        assert!(browser.is_waiting());
    }

    #[test]
    fn discarding_the_confirmation_writes_nothing() {
        let mut browser = on_field(&["title"]);
        edit_value(&mut browser, "Dune Messiah");
        assert_eq!(browser.mode(), Mode::Confirmation);

        assert_eq!(browser.update(Message::Discard), None);

        assert!(browser.edit().is_none());
        assert_eq!(browser.mode(), Mode::Panes);
        assert_eq!(browser.update(Message::Confirm), None);
        assert_eq!(
            browser.level().selected_document(),
            Some(&stored(dune(), READ_AT))
        );
    }

    #[test]
    fn e_at_the_confirmation_returns_to_the_editor_with_the_text_it_was_left_with() {
        let mut browser = on_field(&["title"]);
        edit_value(&mut browser, "Dune Messiah");

        browser.update(Message::EditAgain);
        assert_eq!(browser.mode(), Mode::ValueEditor);
        assert_eq!(value_editor_text(&browser), Some("Dune Messiah"));
        browser.update(Message::Edit(LineEdit::Insert('!')));
        browser.update(Message::SubmitValue);
        let write = write_of(browser.update(Message::Confirm));

        assert_eq!(
            write.operation,
            WriteOperation::Update {
                fields: HashMap::from([("title".to_string(), string("Dune Messiah!"))]),
                mask: field_path(&["title"]).mask(),
            }
        );
    }

    #[test]
    fn a_write_or_a_read_again_that_ctrl_c_stops_drops_its_late_answer() {
        let mut browser = on_field(&["title"]);
        edit_value(&mut browser, "Dune Messiah");
        let stage = |browser: &Browser| match browser
            .edit()
            .and_then(Edit::confirmation)
            .map(Confirmation::stage)
        {
            Some(Stage::Asking(note)) => *note,
            other => panic!("not asking: {other:?}"),
        };

        write_of(browser.update(Message::Confirm));
        browser.update(Message::Interrupt);
        browser.update(Message::Written {
            outcome: Ok(WriteOutcome::Deleted),
        });
        assert_eq!(stage(&browser), Some(Note::WriteStopped));

        write_of(browser.update(Message::Confirm));
        let reread = browser.update(Message::Written {
            outcome: Ok(WriteOutcome::Stale),
        });
        let Some(Effect::ReadDocument { .. }) = reread else {
            panic!("no read: {reread:?}")
        };
        browser.update(Message::Interrupt);
        browser.update(Message::DocumentRead { outcome: Ok(None) });

        assert_eq!(stage(&browser), Some(Note::ReadStopped));
        assert_eq!(
            browser.level().selected_document(),
            Some(&stored(dune(), READ_AT))
        );
    }

    #[test]
    fn a_stale_write_reads_the_document_again_and_shows_the_kept_text_against_it() {
        let mut browser = on_field(&["title"]);
        edit_value(&mut browser, "Dune Messiah");
        let stale = write_of(browser.update(Message::Confirm));
        let mut retitled = stored(dune(), WRITTEN_AT);
        retitled
            .fields
            .insert("title".to_string(), string("Dune: Book One"));

        let reread = browser.update(Message::Written {
            outcome: Ok(WriteOutcome::Stale),
        });
        let Some(Effect::ReadDocument { document }) = reread else {
            panic!("no read: {reread:?}")
        };
        browser.update(Message::DocumentRead {
            outcome: Ok(Some(retitled.clone())),
        });

        assert_eq!(document, dune().name);
        let edit = browser.edit().expect("the edit");
        assert_eq!(
            edit.value_change(),
            Some(ValueChange {
                before: Some(string("Dune: Book One")),
                after: Some(string("Dune Messiah")),
            })
        );
        assert!(matches!(
            edit.confirmation().map(Confirmation::stage),
            Some(Stage::Asking(Some(Note::Changed)))
        ));
        assert_eq!(browser.level().selected_document(), Some(&retitled));
        let again = write_of(browser.update(Message::Confirm));
        assert_eq!(again.precondition, unchanged_since(WRITTEN_AT));
        assert_eq!(again.operation, stale.operation);
    }

    #[test]
    fn a_written_value_patches_the_document_in_place_and_keeps_the_cursor_and_the_open_maps() {
        let mut browser = on_field(&["address"]);
        browser.update(Message::Expand);
        browser.update(Message::Move(Movement::Down(1)));
        edit_value(&mut browser, "Paris");
        let write = write_of(browser.update(Message::Confirm));
        let mut written = stored(dune(), WRITTEN_AT);
        let address = map(vec![("city", string("Paris")), ("zip", string("N1 9GU"))]);
        written.fields.insert("address".to_string(), address);

        let effect = browser.update(Message::Written {
            outcome: Ok(WriteOutcome::Written(written.clone())),
        });

        assert_eq!(
            write.operation,
            WriteOperation::Update {
                fields: HashMap::from([(
                    "address".to_string(),
                    map(vec![("city", string("Paris"))])
                )]),
                mask: field_path(&["address", "city"]).mask(),
            }
        );
        assert_eq!(effect, None);
        assert_eq!(browser.mode(), Mode::Panes);
        assert_eq!(browser.level().selected_document(), Some(&written));
        assert_eq!(
            cursor_path(&browser),
            Some(field_path(&["address", "city"]))
        );
        assert!(has_open_map(&browser));
    }

    #[test]
    fn d_on_a_field_deletes_that_field_alone_and_the_next_row_takes_the_cursor() {
        let mut browser = on_field(&["pages"]);
        let row = browser.level().tree().cursor();

        browser.update(Message::Delete);
        assert_eq!(browser.mode(), Mode::Confirmation);
        let write = write_of(browser.update(Message::Confirm));
        let mut written = stored(dune(), WRITTEN_AT);
        written.fields.remove("pages");
        browser.update(Message::Written {
            outcome: Ok(WriteOutcome::Written(written.clone())),
        });

        assert_eq!(
            write.operation,
            WriteOperation::Update {
                fields: HashMap::new(),
                mask: field_path(&["pages"]).mask(),
            }
        );
        assert_eq!(write.precondition, unchanged_since(READ_AT));
        assert_eq!(browser.level().selected_document(), Some(&written));
        assert_eq!(browser.level().tree().cursor(), row);
        assert_eq!(cursor_path(&browser), Some(field_path(&["published"])));
    }

    #[test]
    fn an_element_of_an_array_is_not_deleted_alone() {
        let mut browser = on_field(&["tags"]);
        browser.update(Message::Delete);
        assert_eq!(browser.mode(), Mode::Confirmation);
        browser.update(Message::Discard);
        browser.update(Message::Expand);
        browser.update(Message::Move(Movement::Down(1)));

        assert_eq!(browser.update(Message::Delete), None);

        assert!(browser.edit().is_none());
        assert_eq!(browser.mode(), Mode::Panes);
    }

    #[test]
    fn a_text_that_does_not_read_as_the_type_of_its_field_stays_in_the_editor_with_its_error() {
        let rejected = [
            ("pages", "412.5"),
            ("published", "14 November 2023"),
            ("location", "51.5"),
        ]
        .map(|(name, text)| {
            let mut browser = on_field(&[name]);
            edit_value(&mut browser, text);
            assert_eq!(browser.mode(), Mode::ValueEditor, "{name}");
            assert_eq!(value_editor_text(&browser), Some(text), "{name}");
            browser
        });

        let problems = rejected.each_ref().map(rejection);

        assert!(
            matches!(
                problems,
                [
                    Some(ValueTextProblem::Integer(_)),
                    Some(ValueTextProblem::Timestamp(_)),
                    Some(ValueTextProblem::GeoPoint(GeoPointProblem::NotAPair)),
                ]
            ),
            "{problems:?}"
        );
    }

    #[test]
    fn a_timestamp_with_an_offset_is_written_as_the_same_instant_in_utc() {
        let mut browser = on_field(&["published"]);

        edit_value(&mut browser, "2023-11-15T02:13:20+02:00");

        assert_eq!(
            confirmed_change(&browser),
            Some(&Change::Field {
                path: field_path(&["published"])
                    .mask()
                    .expect("a top-level field"),
                value: Some(value(ValueType::TimestampValue(Timestamp {
                    seconds: 1_700_007_200,
                    nanos: 0,
                }))),
            })
        );
    }

    #[test]
    fn a_text_that_reads_as_the_value_the_field_holds_closes_the_editor_and_writes_nothing() {
        let mut browser = on_field(&["published"]);

        edit_value(&mut browser, "2023-11-15T00:13:20+02:00");

        assert!(browser.edit().is_none(), "{:?}", browser.edit());
        assert_eq!(browser.mode(), Mode::Panes);
    }

    /// A browser of `dune` and `draft` that deletes `dune` with everything under it, once its
    /// listing found `orders`, and the delete.
    fn deleting_dune_recursively() -> (Browser, RecursiveDelete) {
        let mut browser = browser_of(
            "books",
            "",
            vec![stored(dune(), READ_AT), stored(draft(), READ_AT)],
        );
        let Some(Effect::ListSubcollections { .. }) = browser.update(Message::Delete) else {
            panic!("no listing")
        };
        browser.update(Message::CollectionsListed {
            outcome: Ok(vec![orders()]),
        });
        match browser.update(Message::ConfirmRecursive) {
            Some(Effect::DeleteRecursively(delete)) => (browser, delete),
            other => panic!("no recursive delete: {other:?}"),
        }
    }

    #[test]
    fn a_recursive_delete_that_ends_removes_the_row_as_a_delete_does() {
        let (mut browser, delete) = deleting_dune_recursively();

        let ended = browser.update(Message::RecursivelyDeleted {
            outcome: Ok(RecursiveOutcome::Deleted),
        });

        assert_eq!(ended, None);
        assert_eq!(delete.update_time, READ_AT);
        assert_eq!(browser.level().documents().map(<[_]>::len), Some(1));
        assert_eq!(selected_id(&browser), Some("draft"));
        assert_eq!(browser.mode(), Mode::Panes);
    }

    #[test]
    fn a_recursive_delete_that_ctrl_c_stops_keeps_its_count_and_the_documents_on_show() {
        let (mut browser, _) = deleting_dune_recursively();
        browser.update(Message::RecursiveProgress { deleted: 500 });

        let interrupted = browser.update(Message::Interrupt);
        let stopping = browser.is_waiting();
        let ended = browser.update(Message::RecursivelyDeleted {
            outcome: Ok(RecursiveOutcome::Partial(PartialDelete {
                deleted: 500,
                halt: Halt::Stopped,
            })),
        });

        assert_eq!(interrupted, Some(Effect::Cancel));
        assert!(stopping);
        assert_eq!(ended, None);
        assert!(matches!(
            browser
                .edit()
                .and_then(Edit::confirmation)
                .map(Confirmation::stage),
            Some(Stage::DeletedPartly(PartialDelete {
                deleted: 500,
                halt: Halt::Stopped
            }))
        ));
        assert_eq!(browser.level().documents().map(<[_]>::len), Some(2));
        assert_eq!(browser.update(Message::Confirm), None);
        browser.update(Message::Discard);
        assert_eq!(browser.mode(), Mode::Panes);
    }

    #[test]
    fn a_second_ctrl_c_stops_waiting_for_a_recursive_delete_with_its_request_in_flight() {
        let (mut browser, _) = deleting_dune_recursively();
        browser.update(Message::RecursiveProgress { deleted: 500 });
        browser.update(Message::Interrupt);

        let abandoned = browser.update(Message::Interrupt);

        assert_eq!(abandoned, Some(Effect::AbandonRecursiveDelete));
        assert!(!browser.is_waiting());
        assert!(matches!(
            browser
                .edit()
                .and_then(Edit::confirmation)
                .map(Confirmation::stage),
            Some(Stage::DeletedPartly(PartialDelete {
                deleted: 500,
                halt: Halt::Abandoned
            }))
        ));
        assert_eq!(browser.level().documents().map(<[_]>::len), Some(2));
        browser.update(Message::Discard);
        assert_eq!(browser.mode(), Mode::Panes);
    }

    #[test]
    fn no_other_write_starts_while_a_recursive_delete_stops() {
        let (mut browser, _) = deleting_dune_recursively();
        browser.update(Message::Interrupt);

        for message in [
            Message::Confirm,
            Message::ConfirmRecursive,
            Message::EditAgain,
            Message::Discard,
        ] {
            assert_eq!(browser.update(message), None);
        }

        assert!(matches!(
            browser
                .edit()
                .and_then(Edit::confirmation)
                .map(Confirmation::stage),
            Some(Stage::DeletingRecursively(progress)) if progress.stopping
        ));
        assert_eq!(browser.mode(), Mode::Confirmation);
    }

    #[test]
    fn an_abandoned_recursive_delete_answers_nothing_to_the_write_after_it() {
        let (mut browser, _) = deleting_dune_recursively();
        browser.update(Message::Interrupt);
        browser.update(Message::Interrupt);
        browser.update(Message::Discard);
        let Some(Effect::ListSubcollections { .. }) = browser.update(Message::Delete) else {
            panic!("no listing")
        };
        browser.update(Message::CollectionsListed {
            outcome: Ok(Vec::new()),
        });
        write_of(browser.update(Message::Confirm));

        browser.update(Message::RecursiveProgress { deleted: 900 });
        browser.update(Message::RecursivelyDeleted {
            outcome: Ok(RecursiveOutcome::Deleted),
        });

        assert!(matches!(
            browser
                .edit()
                .and_then(Edit::confirmation)
                .map(Confirmation::stage),
            Some(Stage::Writing)
        ));
        assert_eq!(browser.level().documents().map(<[_]>::len), Some(2));
    }

    #[test]
    fn a_recursive_delete_of_a_document_changed_since_it_was_read_reads_it_again_and_offers_r() {
        let (mut browser, _) = deleting_dune_recursively();

        let reread = browser.update(Message::RecursivelyDeleted {
            outcome: Ok(RecursiveOutcome::Partial(PartialDelete {
                deleted: 0,
                halt: Halt::Stale,
            })),
        });
        let Some(Effect::ReadDocument { document }) = reread else {
            panic!("no read: {reread:?}")
        };
        browser.update(Message::DocumentRead {
            outcome: Ok(Some(stored(dune(), WRITTEN_AT))),
        });
        let noted = matches!(
            browser
                .edit()
                .and_then(Edit::confirmation)
                .map(Confirmation::stage),
            Some(Stage::Asking(Some(Note::Changed)))
        );
        let offered = browser.offers_recursive_delete();
        let again = browser.update(Message::ConfirmRecursive);

        assert_eq!(document, dune().name);
        assert!(noted);
        assert!(offered);
        assert!(
            matches!(
                &again,
                Some(Effect::DeleteRecursively(delete)) if delete.update_time == WRITTEN_AT
            ),
            "{again:?}"
        );
    }

    #[test]
    fn d_in_the_documents_deletes_the_document_once_its_subcollections_are_listed() {
        let mut browser = browser_of(
            "books",
            "",
            vec![stored(dune(), READ_AT), stored(draft(), READ_AT)],
        );

        let listing = browser.update(Message::Delete);
        let Some(Effect::ListSubcollections { document }) = listing else {
            panic!("no listing: {listing:?}")
        };
        assert_eq!(browser.update(Message::Confirm), None);
        browser.update(Message::CollectionsListed {
            outcome: Ok(vec![orders()]),
        });
        let write = write_of(browser.update(Message::Confirm));
        browser.update(Message::Written {
            outcome: Ok(WriteOutcome::Deleted),
        });

        assert_eq!(document, dune().name);
        assert_eq!(write.operation, WriteOperation::Delete);
        assert_eq!(write.precondition, unchanged_since(READ_AT));
        assert_eq!(browser.level().documents().map(<[_]>::len), Some(1));
        assert_eq!(selected_id(&browser), Some("draft"));
        assert_eq!(browser.focus(), Pane::Documents);
        assert_eq!(browser.mode(), Mode::Panes);
    }

    fn editor_file(effect: Option<Effect>) -> EditorFile {
        match effect {
            Some(Effect::OpenEditor(file)) => file,
            other => panic!("no editor: {other:?}"),
        }
    }

    fn rejected_text(browser: &Browser) -> Option<&FsqError> {
        browser.edit()?.external_draft()?.error()
    }

    fn array(values: Vec<Value>) -> Value {
        value(ValueType::ArrayValue(ArrayValue { values }))
    }

    #[test]
    fn e_on_an_element_of_an_array_edits_the_whole_array_in_the_external_editor() {
        let mut browser = on_field(&["tags"]);
        browser.update(Message::Expand);
        browser.update(Message::Move(Movement::Down(1)));

        let file = editor_file(browser.update(Message::EditValue));
        save(&mut browser, r#"["sf", "classic", "space opera"]"#);

        assert_eq!(file.text, "[\n  \"sf\",\n  \"classic\"\n]\n");
        assert_eq!(
            confirmed_change(&browser),
            Some(&Change::Field {
                path: field_path(&["tags"]).mask().expect("a top-level field"),
                value: Some(array(vec![
                    string("sf"),
                    string("classic"),
                    string("space opera")
                ])),
            })
        );
    }

    #[test]
    fn shift_e_on_a_null_writes_the_type_its_tagged_json_names() {
        let mut browser = on_field(&["subtitle"]);
        assert_eq!(browser.update(Message::EditValue), None);

        let file = editor_file(browser.update(Message::EditExternally));
        save(&mut browser, r#""The desert planet""#);

        assert_eq!(file.text, "null\n");
        assert_eq!(
            confirmed_change(&browser),
            Some(&Change::Field {
                path: field_path(&["subtitle"]).mask().expect("a top-level field"),
                value: Some(string("The desert planet")),
            })
        );
    }

    #[test]
    fn e_opens_a_string_as_its_text_and_bytes_as_a_hex_dump_and_shift_e_both_as_tagged_json() {
        let opened = [
            ("blurb", Message::EditValue),
            ("blurb", Message::EditExternally),
            ("cover", Message::EditValue),
            ("cover", Message::EditExternally),
        ]
        .map(|(name, key)| editor_file(on_field(&[name]).update(key)));

        assert_eq!(
            opened,
            [
                (
                    "A desert planet, a spice that extends life,\nand a duke's son\n",
                    "txt"
                ),
                (
                    "\"A desert planet, a spice that extends life,\\nand a duke's son\"\n",
                    "json"
                ),
                ("00000000  01 02 03 ff\n", "txt"),
                ("{\n  \"$bytes\": \"AQID/w==\"\n}\n", "json"),
            ]
            .map(|(text, extension)| EditorFile {
                text: text.to_string(),
                extension,
            })
        );
    }

    #[test]
    fn e_in_the_documents_replaces_the_whole_document_under_the_update_time_it_was_read_with() {
        let mut browser = browser_of("books", "", vec![stored(dune(), READ_AT)]);

        let file = editor_file(browser.update(Message::EditValue));
        let without_tags = file
            .text
            .replace("\"tags\": [\n    \"sf\",\n    \"classic\"\n  ],\n  ", "");
        save(
            &mut browser,
            &without_tags.replace("\"Dune\"", "\"Dune Messiah\""),
        );
        let change = confirmed_change(&browser).cloned();
        let write = write_of(browser.update(Message::Confirm));

        assert!(file
            .text
            .starts_with("{\n  \"__name__\": \"books/dune\",\n"));
        let mut fields = dune().fields;
        fields.remove("tags");
        fields.insert("title".to_string(), string("Dune Messiah"));
        assert_eq!(change, Some(Change::Document(Some(fields.clone()))));
        assert_eq!(
            write.operation,
            WriteOperation::Update { fields, mask: None }
        );
        assert_eq!(write.precondition, unchanged_since(READ_AT));
    }

    #[test]
    fn a_save_that_reads_as_the_value_it_opened_with_or_a_failed_editor_writes_nothing() {
        let replies: [fn(EditorFile) -> EditorOutcome; 3] = [
            |opened| EditorOutcome::Saved(opened.text),
            |_| EditorOutcome::Saved(r#"{"zip": "N1 9GU", "city": "London"}"#.to_string()),
            |_| EditorOutcome::Failed,
        ];
        for reply in replies {
            let mut browser = on_field(&["address"]);
            let file = editor_file(browser.update(Message::EditValue));

            let closed = browser.update(Message::EditorClosed(Ok(reply(file))));

            assert_eq!(closed, None);
            assert!(browser.edit().is_none());
            assert_eq!(browser.mode(), Mode::Panes);
        }
    }

    #[test]
    fn after_a_stale_write_a_text_saved_as_it_first_opened_shows_over_the_document_read_again() {
        let mut browser = on_field(&["address"]);
        let opened = editor_file(browser.update(Message::EditValue));
        save(&mut browser, &opened.text.replace("London", "Paris"));
        write_of(browser.update(Message::Confirm));
        let reread = browser.update(Message::Written {
            outcome: Ok(WriteOutcome::Stale),
        });
        let Some(Effect::ReadDocument { .. }) = reread else {
            panic!("no read: {reread:?}")
        };
        let mut moved = stored(dune(), WRITTEN_AT);
        let address = map(vec![("city", string("London")), ("zip", string("E1 6AN"))]);
        moved.fields.insert("address".to_string(), address.clone());
        browser.update(Message::DocumentRead {
            outcome: Ok(Some(moved)),
        });

        browser.update(Message::EditAgain);
        save(&mut browser, &opened.text);

        assert_eq!(
            browser.edit().and_then(Edit::value_change),
            Some(ValueChange {
                before: Some(address),
                after: Some(map(vec![
                    ("city", string("London")),
                    ("zip", string("N1 9GU"))
                ])),
            })
        );
    }

    /// A browser of `dune` and `draft` that has written a whole-document edit of `dune` and
    /// found `dune` gone when it read it again, and the write that would recreate it.
    fn editing_dune_deleted_meanwhile() -> (Browser, DocumentWrite) {
        let mut browser = browser_of(
            "books",
            "",
            vec![stored(dune(), READ_AT), stored(draft(), READ_AT)],
        );
        let file = editor_file(browser.update(Message::EditValue));
        save(
            &mut browser,
            &file.text.replace("\"Dune\"", "\"Dune Messiah\""),
        );
        write_of(browser.update(Message::Confirm));
        let reread = browser.update(Message::Written {
            outcome: Ok(WriteOutcome::Stale),
        });
        let Some(Effect::ReadDocument { .. }) = reread else {
            panic!("no read: {reread:?}")
        };
        browser.update(Message::DocumentRead { outcome: Ok(None) });
        assert_eq!(selected_id(&browser), Some("draft"));
        let recreate = write_of(browser.update(Message::Confirm));
        (browser, recreate)
    }

    #[test]
    fn a_whole_document_edit_of_a_document_deleted_meanwhile_creates_it_again_and_shows_it() {
        let (mut browser, recreate) = editing_dune_deleted_meanwhile();
        let mut recreated = stored(dune(), WRITTEN_AT);
        recreated
            .fields
            .insert("title".to_string(), string("Dune Messiah"));

        browser.update(Message::Written {
            outcome: Ok(WriteOutcome::Written(recreated.clone())),
        });

        assert_eq!(
            recreate.precondition,
            FirestoreWritePrecondition::Exists(false)
        );
        assert_eq!(browser.level().selected_document(), Some(&recreated));
        assert!(browser.level().is_new(&recreated));
    }

    #[test]
    fn a_whole_document_edit_of_a_document_created_again_meanwhile_reads_it_and_writes_over_it() {
        let (mut browser, _) = editing_dune_deleted_meanwhile();
        let reread = browser.update(Message::Written {
            outcome: Ok(WriteOutcome::Stale),
        });
        let Some(Effect::ReadDocument { .. }) = reread else {
            panic!("no read: {reread:?}")
        };
        let created_again = stored(dune(), WRITTEN_AT);

        browser.update(Message::DocumentRead {
            outcome: Ok(Some(created_again.clone())),
        });
        let over = write_of(browser.update(Message::Confirm));

        assert_eq!(over.precondition, unchanged_since(WRITTEN_AT));
        assert_eq!(browser.level().selected_document(), Some(&created_again));
    }

    #[test]
    fn a_text_that_does_not_read_shows_its_error_and_e_opens_the_editor_on_it_again() {
        let mut browser = on_field(&["address"]);
        editor_file(browser.update(Message::EditValue));
        let broken = "{\n  \"city\": \"Paris\",\n}\n";

        save(&mut browser, broken);
        let reopened = editor_file(browser.update(Message::EditAgain));

        assert_eq!(browser.mode(), Mode::ExternalEditor);
        assert!(
            matches!(
                rejected_text(&browser),
                Some(FsqError::InvalidEditedText(InvalidEditedText::NotJson(error))) if error.line() == 3
            ),
            "{:?}",
            rejected_text(&browser)
        );
        assert_eq!(reopened.text, broken);
    }

    #[test]
    fn a_document_edit_that_changes_its_name_is_refused() {
        let mut browser = browser_of("books", "", vec![stored(draft(), READ_AT)]);
        let file = editor_file(browser.update(Message::EditValue));

        save(
            &mut browser,
            &file.text.replace("books/draft", "books/draft-2"),
        );

        assert_eq!(browser.mode(), Mode::ExternalEditor);
        assert!(
            matches!(
                rejected_text(&browser),
                Some(FsqError::InvalidEditedText(
                    InvalidEditedText::Renamed { .. }
                ))
            ),
            "{:?}",
            rejected_text(&browser)
        );
        assert_eq!(browser.update(Message::Confirm), None);
    }

    fn mask(names: &[&str]) -> MaskPath {
        field_path(names)
            .mask()
            .expect("a field outside every array")
    }

    fn null() -> Value {
        value(ValueType::NullValue(0))
    }

    fn add_field(browser: &mut Browser, name: &str, field_type: FieldType) -> Option<Effect> {
        browser.update(Message::AddField);
        browser.update(Message::Paste(name.to_string()));
        browser.update(Message::SubmitFieldName);
        let position = FieldType::ALL
            .iter()
            .position(|listed| *listed == field_type)
            .expect("a listed type");
        browser.update(Message::Move(Movement::Down(position)));
        browser.update(Message::PickFieldType)
    }

    fn refused_name(browser: &Browser) -> Option<&InvalidFieldName> {
        match browser.new_field()?.error()? {
            FsqError::InvalidFieldName(problem) => Some(problem),
            _ => None,
        }
    }

    #[test]
    fn a_adds_a_field_beside_the_row_under_the_cursor_or_inside_an_open_map_or_a_map_popup() {
        let mut browser = on_field(&["address"]);
        let mut added = Vec::new();

        add_field(&mut browser, "country", FieldType::Null);
        added.push(confirmed_change(&browser).cloned());
        browser.update(Message::Discard);
        browser.update(Message::Expand);
        add_field(&mut browser, "country", FieldType::Null);
        added.push(confirmed_change(&browser).cloned());
        browser.update(Message::Discard);
        point_at(&mut browser, &field_path(&["address", "zip"]));
        add_field(&mut browser, "country", FieldType::Null);
        added.push(confirmed_change(&browser).cloned());
        browser.update(Message::Discard);
        point_at(&mut browser, &field_path(&["address"]));
        browser.update(Message::Open);
        add_field(&mut browser, "country", FieldType::Null);
        added.push(confirmed_change(&browser).cloned());
        browser.update(Message::Discard);
        browser.update(Message::Move(Movement::Last));
        add_field(&mut browser, "country", FieldType::Null);
        added.push(confirmed_change(&browser).cloned());
        browser.update(Message::Discard);
        point_at(&mut browser, &field_path(&["title"]));
        browser.update(Message::Open);
        add_field(&mut browser, "country", FieldType::Null);
        added.push(confirmed_change(&browser).cloned());

        let null_at = |names: &[&str]| {
            Some(Change::Field {
                path: mask(names),
                value: Some(null()),
            })
        };
        assert_eq!(
            added,
            [
                null_at(&["country"]),
                null_at(&["address", "country"]),
                null_at(&["address", "country"]),
                null_at(&["address", "country"]),
                null_at(&["country"]),
                null_at(&["country"]),
            ]
        );
    }

    #[test]
    fn a_new_bytes_field_saved_empty_or_as_eight_digits_reaches_its_confirmation() {
        let mut browser = on_field(&["title"]);

        let file = editor_file(add_field(&mut browser, "scan", FieldType::Bytes));
        save(&mut browser, "");
        let empty = confirmed_change(&browser).cloned();
        editor_file(browser.update(Message::EditAgain));
        save(&mut browser, "deadbeef\n");
        let packed = confirmed_change(&browser).cloned();

        let bytes_at = |bytes: Vec<u8>| {
            Some(Change::Field {
                path: mask(&["scan"]),
                value: Some(value(ValueType::BytesValue(bytes))),
            })
        };
        assert_eq!(file.text, "");
        assert_eq!(empty, bytes_at(Vec::new()));
        assert_eq!(packed, bytes_at(vec![0xde, 0xad, 0xbe, 0xef]));
    }

    #[test]
    fn a_new_field_without_a_name_or_with_the_name_of_a_field_beside_it_is_refused() {
        let mut browser = on_field(&["title"]);
        browser.update(Message::AddField);

        browser.update(Message::SubmitFieldName);
        let unnamed = browser.mode();
        let unnamed_problem =
            refused_name(&browser).map(|problem| matches!(problem, InvalidFieldName::Empty));
        browser.update(Message::Paste("pages".to_string()));
        browser.update(Message::SubmitFieldName);
        let taken = browser.mode();
        let taken_problem =
            refused_name(&browser).map(|problem| matches!(problem, InvalidFieldName::Taken { .. }));
        browser.update(Message::Edit(LineEdit::DeleteToStart));
        browser.update(Message::Paste("city".to_string()));
        browser.update(Message::SubmitFieldName);

        assert_eq!([unnamed, taken], [Mode::FieldName, Mode::FieldName]);
        assert_eq!([unnamed_problem, taken_problem], [Some(true), Some(true)]);
        assert_eq!(browser.mode(), Mode::FieldType);
    }

    #[test]
    fn a_new_integer_field_is_written_as_an_integer_under_the_update_time_it_was_read_with() {
        let mut browser = on_field(&["title"]);

        add_field(&mut browser, "copies", FieldType::Integer);
        let opened_with = value_editor_text(&browser).map(str::to_string);
        browser.update(Message::Paste("12000".to_string()));
        browser.update(Message::SubmitValue);
        let shown = browser.edit().and_then(Edit::value_change);
        let write = write_of(browser.update(Message::Confirm));

        let copies = value(ValueType::IntegerValue(12000));
        assert_eq!(opened_with.as_deref(), Some(""));
        assert_eq!(
            shown,
            Some(ValueChange {
                before: None,
                after: Some(copies.clone()),
            })
        );
        assert_eq!(
            write.operation,
            WriteOperation::Update {
                fields: HashMap::from([("copies".to_string(), copies)]),
                mask: Some(mask(&["copies"])),
            }
        );
        assert_eq!(write.precondition, unchanged_since(READ_AT));
    }

    #[test]
    fn a_new_map_goes_straight_to_its_confirmation_and_is_written_empty() {
        let mut browser = on_field(&["title"]);

        add_field(&mut browser, "shelf", FieldType::Map);
        let mode = browser.mode();
        let write = write_of(browser.update(Message::Confirm));

        assert_eq!(mode, Mode::Confirmation);
        assert_eq!(
            write.operation,
            WriteOperation::Update {
                fields: HashMap::from([("shelf".to_string(), map(Vec::new()))]),
                mask: Some(mask(&["shelf"])),
            }
        );
    }

    #[test]
    fn a_does_nothing_on_an_open_array_inside_one_or_in_its_popup() {
        let mut browser = on_field(&["tags"]);
        browser.update(Message::AddField);
        let beside_closed_array = browser.mode();
        browser.update(Message::CancelNewField);
        browser.update(Message::Expand);

        browser.update(Message::AddField);
        let on_open_array = browser.mode();
        browser.update(Message::Open);
        browser.update(Message::AddField);
        let in_popup = browser.mode();
        browser.update(Message::ClosePopup);
        browser.update(Message::Move(Movement::Down(1)));
        browser.update(Message::AddField);

        assert_eq!(beside_closed_array, Mode::FieldName);
        assert_eq!(
            [on_open_array, in_popup, browser.mode()],
            [Mode::Panes, Mode::Popup, Mode::Panes]
        );
        assert!(browser.new_field().is_none());
    }

    fn create(browser: &mut Browser, text: &str) {
        editor_file(browser.update(Message::NewDocument));
        save(browser, text);
    }

    #[test]
    fn n_opens_an_empty_document_of_the_collection_on_show_and_an_unchanged_save_writes_nothing() {
        let mut browser = browser_of("authors/herbert/books", "", Vec::new());
        browser.update(Message::SwitchPane);
        let in_tree = browser.update(Message::NewDocument);
        browser.update(Message::SwitchPane);

        let file = editor_file(browser.update(Message::NewDocument));
        let closed = save(&mut browser, &file.text);

        assert_eq!(in_tree, None);
        assert_eq!(
            file,
            EditorFile {
                text: "{\n  \"__name__\": \"authors/herbert/books/\"\n}\n".to_string(),
                extension: "json",
            }
        );
        assert_eq!(closed, None);
        assert!(browser.edit().is_none());
    }

    #[test]
    fn an_id_after_the_collection_path_is_kept_and_written_only_while_no_document_has_it() {
        let mut browser = browser_of("books", "", vec![stored(dune(), READ_AT)]);
        create(
            &mut browser,
            r#"{"__name__": "books/dune-2", "title": "Dune"}"#,
        );

        let write = write_of(browser.update(Message::Confirm));

        assert_eq!(write.document, format!("{DOCUMENTS_PATH}/books/dune-2"));
        assert_eq!(
            write.precondition,
            FirestoreWritePrecondition::Exists(false)
        );
        assert_eq!(
            write.operation,
            WriteOperation::Update {
                fields: HashMap::from([("title".to_string(), string("Dune"))]),
                mask: None,
            }
        );
    }

    #[test]
    fn a_new_document_named_outside_the_collection_or_deeper_down_is_refused() {
        for name in ["books", "booksellers/dune", "books/dune/editions/first"] {
            let mut browser = browser_of("books", "", Vec::new());

            create(&mut browser, &format!(r#"{{"__name__": "{name}"}}"#));

            assert_eq!(browser.mode(), Mode::ExternalEditor, "{name}");
            assert!(
                matches!(
                    rejected_text(&browser),
                    Some(FsqError::InvalidEditedText(
                        InvalidEditedText::OutsideCollection { .. }
                    ))
                ),
                "{name}: {:?}",
                rejected_text(&browser)
            );
        }
    }

    #[test]
    fn a_new_document_whose_id_exists_goes_back_to_the_editor_with_its_text_and_is_not_written() {
        let mut browser = browser_of("books", "", vec![stored(dune(), READ_AT)]);
        let text = r#"{"__name__": "books/dune", "title": "Dune Messiah"}"#;
        create(&mut browser, text);
        write_of(browser.update(Message::Confirm));

        let reread = browser.update(Message::Written {
            outcome: Ok(WriteOutcome::Stale),
        });
        let Some(Effect::ReadDocument { .. }) = reread else {
            panic!("no read: {reread:?}")
        };
        browser.update(Message::DocumentRead {
            outcome: Ok(Some(stored(dune(), READ_AT))),
        });
        let noted = matches!(
            browser
                .edit()
                .and_then(Edit::confirmation)
                .map(Confirmation::stage),
            Some(Stage::Exists)
        );
        let again = browser.update(Message::Confirm);
        let reopened = editor_file(browser.update(Message::EditAgain));

        assert!(noted);
        assert_eq!(again, None);
        assert_eq!(reopened.text, text);
        assert_eq!(
            browser.level().documents(),
            Some(&[stored(dune(), READ_AT)][..])
        );
    }

    #[test]
    fn a_new_document_found_existing_with_the_fields_it_writes_is_taken_as_written() {
        let mut browser = browser_of("books", "", vec![stored(dune(), READ_AT)]);
        create(
            &mut browser,
            r#"{"__name__": "books/dune-2", "title": "Dune"}"#,
        );
        write_of(browser.update(Message::Confirm));

        let reread = browser.update(Message::Written {
            outcome: Ok(WriteOutcome::Stale),
        });
        let Some(Effect::ReadDocument { document: read }) = reread else {
            panic!("no read: {reread:?}")
        };
        let created = stored(
            document("dune-2", vec![("title", string("Dune"))]),
            WRITTEN_AT,
        );
        browser.update(Message::DocumentRead {
            outcome: Ok(Some(created.clone())),
        });

        assert_eq!(read, created.name);
        assert!(browser.edit().is_none());
        assert_eq!(browser.level().selected_document(), Some(&created));
        assert!(browser.level().is_new(&created));
    }

    #[test]
    fn shift_d_copies_the_fields_of_the_selected_document_under_a_new_id() {
        let mut browser = browser_of(
            "books",
            "",
            vec![stored(draft(), READ_AT), stored(dune(), READ_AT)],
        );
        browser.update(Message::Move(Movement::Down(1)));

        let file = editor_file(browser.update(Message::DuplicateDocument));
        save(&mut browser, &file.text);

        assert!(
            file.text.starts_with("{\n  \"__name__\": \"books/\",\n"),
            "{}",
            file.text
        );
        let Some(Change::NewDocument { name, fields }) = confirmed_change(&browser) else {
            panic!("no new document: {:?}", confirmed_change(&browser))
        };
        let id = name
            .strip_prefix(&format!("{DOCUMENTS_PATH}/books/"))
            .expect("a document of books");
        assert!(!id.is_empty() && id != "dune", "{id}");
        assert_eq!(fields, &dune().fields);
    }

    #[test]
    fn a_new_document_once_written_goes_under_the_cursor_and_takes_the_selection() {
        let mut browser = browser_of(
            "books",
            "",
            vec![stored(draft(), READ_AT), stored(dune(), READ_AT)],
        );
        create(
            &mut browser,
            r#"{"__name__": "books/dune-2", "title": "Dune"}"#,
        );
        write_of(browser.update(Message::Confirm));
        let created = stored(
            document("dune-2", vec![("title", string("Dune"))]),
            WRITTEN_AT,
        );

        browser.update(Message::Written {
            outcome: Ok(WriteOutcome::Written(created.clone())),
        });
        let ids: Vec<String> = browser
            .level()
            .documents()
            .unwrap_or_default()
            .iter()
            .filter_map(|document| document.name.rsplit('/').next())
            .map(str::to_string)
            .collect();

        assert_eq!(ids, ["draft", "dune-2", "dune"]);
        assert_eq!(browser.level().selected_document(), Some(&created));
    }

    #[test]
    fn a_new_document_named_as_a_row_on_show_takes_the_place_of_that_row() {
        let mut browser = browser_of(
            "books",
            "",
            vec![stored(draft(), READ_AT), stored(dune(), READ_AT)],
        );
        create(
            &mut browser,
            r#"{"__name__": "books/dune", "title": "Dune Messiah"}"#,
        );
        write_of(browser.update(Message::Confirm));
        let created = stored(
            document("dune", vec![("title", string("Dune Messiah"))]),
            WRITTEN_AT,
        );

        browser.update(Message::Written {
            outcome: Ok(WriteOutcome::Written(created.clone())),
        });

        assert_eq!(
            browser.level().documents(),
            Some(&[stored(draft(), READ_AT), created.clone()][..])
        );
        assert!(browser.level().is_new(&created));
    }
}
