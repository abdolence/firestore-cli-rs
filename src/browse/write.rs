//! The browser's writes: a change to one document, the confirmation that shows it before it is
//! written, and the write itself, whose precondition makes it fail rather than overwrite a change
//! made since the document was read.

use super::editor::ValueEditor;
use super::external::ExternalDraft;
use super::state::RequestId;
use super::tree::{MaskPath, NodePath};
use crate::errors::{FsqError, FsqResult, NoUpdateTime};
use firestore::gcloud_sdk::google::firestore::v1::value::ValueType;
use firestore::gcloud_sdk::google::firestore::v1::{MapValue, Value};
use firestore::gcloud_sdk::prost_types::Timestamp;
use firestore::timestamp_utils::from_timestamp;
use firestore::{FirestoreDocument, FirestoreWritePrecondition};
use std::collections::HashMap;

/// What the user asked to change in one document. It holds nothing of the document as read, so
/// that the same change can be shown and written again over the document as read again.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    /// Sets the field at `path` to `value`, or deletes it for `None`. Every other field stays as
    /// stored.
    Field {
        path: MaskPath,
        value: Option<Value>,
    },
    /// Gives the document these fields, or deletes it for `None`. A delete leaves the
    /// subcollections under the document.
    Document(Option<HashMap<String, Value>>),
    /// Creates the document `name`, a full resource name, with these fields. The write fails
    /// rather than replace a document of that name.
    NewDocument {
        name: String,
        fields: HashMap<String, Value>,
    },
}

impl Change {
    /// Whether this change has nothing to be written to once the document no longer exists:
    /// every change but one that gives the document all of its fields.
    fn needs_document(&self) -> bool {
        !matches!(self, Self::Document(Some(_)) | Self::NewDocument { .. })
    }

    fn operation(&self) -> WriteOperation {
        match self {
            Self::Field { path, value } => WriteOperation::Update {
                fields: path.fields_with(value.clone()),
                mask: Some(path.clone()),
            },
            Self::Document(Some(fields)) | Self::NewDocument { fields, .. } => {
                WriteOperation::Update {
                    fields: fields.clone(),
                    mask: None,
                }
            }
            Self::Document(None) => WriteOperation::Delete,
        }
    }
}

/// One document being changed, from the moment an editor opens on it, `d` asks to delete or a
/// field `a` adds gets its type, until the change is written or discarded. The document as last
/// read stays here through the editor, the confirmation and every read again, so that the diff
/// shown and the precondition of the next write are both of the latest read.
#[derive(Debug)]
pub struct Edit {
    /// The full resource name of the document, `None` for a new one, which its change names.
    document: Option<String>,
    /// The document as last read, `None` for a new one and once a read found that it no longer
    /// exists.
    read: Option<FirestoreDocument>,
    step: Step,
}

// The browser holds one edit at a time, so the size of the larger step is paid once, and a box
// would only add an allocation per step.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum Step {
    /// An editor is open on the document.
    Editing(Draft),
    Confirming(Confirmation),
}

/// The editor a change comes from, with its text, which `e` at the confirmation opens again.
#[derive(Debug)]
pub enum Draft {
    Value(ValueEditor),
    External(ExternalDraft),
}

impl Draft {
    /// The change the draft gives, `None` when its text does not read as a value, and its editor
    /// then shows why.
    fn submit(&mut self) -> Option<Change> {
        match self {
            Self::Value(editor) => editor.submit(),
            Self::External(draft) => draft.submit(),
        }
    }
}

/// A change shown before it is written, waiting for `y` to write it, `e` to edit it again or `n`
/// to discard it.
#[derive(Debug)]
pub struct Confirmation {
    change: Change,
    /// What `e` opens again, `None` for a change that no editor made, such as a delete.
    draft: Option<Draft>,
    stage: Stage,
}

impl Confirmation {
    pub fn change(&self) -> &Change {
        &self.change
    }

    pub fn has_draft(&self) -> bool {
        self.draft.is_some()
    }

    pub fn stage(&self) -> &Stage {
        &self.stage
    }
}

#[derive(Debug)]
pub enum Stage {
    /// Waits for a key, with the note shown when there is one.
    Asking(Option<Note>),
    Writing(RequestId),
    /// Deletes the document and every document under it, which `R` asks for.
    DeletingRecursively(RecursiveProgress),
    /// A recursive delete ended before the document went, and only `n` is left, which closes the
    /// confirmation.
    DeletedPartly(PartialDelete),
    /// Reads the document again, after a write found that it changed since it was read.
    Reading(RequestId),
    /// The write or the read failed, and `y` writes again.
    Failed(FsqError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Note {
    /// A write found that the document changed since it was read, wrote nothing, and the document
    /// was read again.
    Changed,
    /// Ctrl-C stopped waiting for a write, which may have reached Firestore all the same.
    WriteStopped,
    /// Ctrl-C stopped waiting for the document to be read again, so the change shows over the
    /// document as read before.
    ReadStopped,
    /// A write found that a document of the name of the new one exists, and wrote nothing.
    Exists,
}

/// The value a change replaces and the value it writes: of the field it changes, or of the whole
/// document as a map. `None` for a side that has none, such as the document after a delete.
#[derive(Debug, PartialEq)]
pub struct ValueChange {
    pub before: Option<Value>,
    pub after: Option<Value>,
}

impl ValueChange {
    /// Whether the change writes the value it replaces. A NaN double is never the same as
    /// another, so a change to one always writes.
    pub fn changes_nothing(&self) -> bool {
        self.before == self.after
    }
}

impl Edit {
    /// An edit of `document` in `draft`.
    pub fn editing(document: &FirestoreDocument, draft: Draft) -> Self {
        Self::new(document, Step::Editing(draft))
    }

    /// `change` to `document`, made without an editor, waiting for its confirmation.
    pub fn confirming(document: &FirestoreDocument, change: Change) -> Self {
        let confirmation = Confirmation {
            change,
            draft: None,
            stage: Stage::Asking(None),
        };
        Self::new(document, Step::Confirming(confirmation))
    }

    /// The creation of a new document from `draft`, whose text names it.
    pub fn creating(draft: ExternalDraft) -> Self {
        Self {
            document: None,
            read: None,
            step: Step::Editing(Draft::External(draft)),
        }
    }

    fn new(document: &FirestoreDocument, step: Step) -> Self {
        Self {
            document: Some(document.name.clone()),
            read: Some(document.clone()),
            step,
        }
    }

    /// The full resource name of the document. A new document has the name its text gives once
    /// that reads as a change, and none before.
    pub fn document(&self) -> Option<&str> {
        match self.confirmation().map(Confirmation::change) {
            Some(Change::NewDocument { name, .. }) => Some(name),
            _ => self.document.as_deref(),
        }
    }

    pub fn creates(&self) -> bool {
        matches!(
            self.confirmation().map(Confirmation::change),
            Some(Change::NewDocument { .. })
        )
    }

    /// Whether a write found that a document of the new document's name exists already, so
    /// that `y` writes nothing until `e` gives it another name.
    pub fn exists_already(&self) -> bool {
        matches!(
            self.confirmation().map(Confirmation::stage),
            Some(Stage::Asking(Some(Note::Exists)))
        )
    }

    pub fn last_read(&self) -> Option<&FirestoreDocument> {
        self.read.as_ref()
    }

    /// Whether `stored`, the document found under the name of the new one, holds the fields its
    /// create writes, as it does once the create reached Firestore on an attempt whose answer
    /// did not arrive.
    pub fn created(&self, stored: &FirestoreDocument) -> bool {
        matches!(
            self.confirmation().map(Confirmation::change),
            Some(Change::NewDocument { fields, .. }) if *fields == stored.fields
        )
    }

    pub fn step(&self) -> &Step {
        &self.step
    }

    pub fn confirmation(&self) -> Option<&Confirmation> {
        match &self.step {
            Step::Confirming(confirmation) => Some(confirmation),
            Step::Editing(_) => None,
        }
    }

    pub fn value_editor(&self) -> Option<&ValueEditor> {
        match &self.step {
            Step::Editing(Draft::Value(editor)) => Some(editor),
            Step::Editing(Draft::External(_)) | Step::Confirming(_) => None,
        }
    }

    pub fn value_editor_mut(&mut self) -> Option<&mut ValueEditor> {
        match &mut self.step {
            Step::Editing(Draft::Value(editor)) => Some(editor),
            Step::Editing(Draft::External(_)) | Step::Confirming(_) => None,
        }
    }

    /// The draft of the external editor, while the editor is open on it or its text did not
    /// read as a change.
    pub fn external_draft(&self) -> Option<&ExternalDraft> {
        match &self.step {
            Step::Editing(Draft::External(draft)) => Some(draft),
            Step::Editing(Draft::Value(_)) | Step::Confirming(_) => None,
        }
    }

    pub fn external_draft_mut(&mut self) -> Option<&mut ExternalDraft> {
        match &mut self.step {
            Step::Editing(Draft::External(draft)) => Some(draft),
            Step::Editing(Draft::Value(_)) | Step::Confirming(_) => None,
        }
    }

    /// Whether the change waits for its write, for a recursive delete, or for the document to be
    /// read again.
    pub fn is_waiting(&self) -> bool {
        matches!(
            self.confirmation().map(Confirmation::stage),
            Some(Stage::Writing(_) | Stage::DeletingRecursively(_) | Stage::Reading(_))
        )
    }

    /// Whether `request` is the write, the recursive delete or the read this edit waits for.
    pub fn waits_for(&self, request: RequestId) -> bool {
        match self.confirmation().map(Confirmation::stage) {
            Some(Stage::Writing(waited) | Stage::Reading(waited)) => *waited == request,
            Some(Stage::DeletingRecursively(progress)) => progress.request == request,
            _ => false,
        }
    }

    pub fn deletes_document(&self) -> bool {
        matches!(
            self.confirmation().map(Confirmation::change),
            Some(Change::Document(None))
        )
    }

    /// Whether `y` writes the change now: it waits for a key, or its write failed, the document
    /// it changes still exists, and no document has the name of a new one.
    pub fn can_write(&self) -> bool {
        let answered = matches!(
            self.confirmation().map(Confirmation::stage),
            Some(Stage::Asking(_) | Stage::Failed(_))
        );
        answered && !self.is_gone() && !self.exists_already()
    }

    /// Whether the document no longer exists, so that the change has nothing to be written to.
    pub fn is_gone(&self) -> bool {
        self.read.is_none()
            && self
                .confirmation()
                .is_some_and(|confirmation| confirmation.change.needs_document())
    }

    /// This edit with the change its editor gives, waiting for its confirmation. A text that does
    /// not read as a value of the type of its field stays in the editor, with its error. `None`
    /// for a change to the value the document as last read holds, which leaves nothing to write.
    pub fn submitted(self) -> Option<Self> {
        let step = match self.step {
            Step::Editing(mut draft) => match draft.submit() {
                Some(change) => Step::Confirming(Confirmation {
                    change,
                    draft: Some(draft),
                    stage: Stage::Asking(None),
                }),
                None => Step::Editing(draft),
            },
            confirming @ Step::Confirming(_) => confirming,
        };
        let edit = Self { step, ..self };
        let changes_nothing = edit
            .value_change()
            .is_some_and(|values| values.changes_nothing());
        (!changes_nothing).then_some(edit)
    }

    /// This edit back in the editor its change came from, with the text it was left with. A
    /// change that no editor made, or one being written, stays as it is.
    pub fn reopened(self) -> Self {
        let step = match self.step {
            Step::Confirming(Confirmation {
                draft: Some(draft),
                stage: Stage::Asking(_) | Stage::Failed(_),
                ..
            }) => Step::Editing(draft),
            step => step,
        };
        Self { step, ..self }
    }

    /// The value the change replaces and the value it writes, while it waits for its
    /// confirmation.
    pub fn value_change(&self) -> Option<ValueChange> {
        let confirmation = self.confirmation()?;
        let read = self.read.as_ref();
        Some(match &confirmation.change {
            Change::Field { path, value } => ValueChange {
                before: read.and_then(|read| NodePath::from(path).value_in(read).cloned()),
                after: value.clone(),
            },
            Change::Document(fields) => ValueChange {
                before: read.map(|read| map_value(read.fields.clone())),
                after: fields.clone().map(map_value),
            },
            Change::NewDocument { fields, .. } => ValueChange {
                before: None,
                after: Some(map_value(fields.clone())),
            },
        })
    }

    /// Starts the write of the change over the document as last read, with `request` to name it.
    /// `None` unless [`Edit::can_write`]; a document read without its update time fails the
    /// change instead, since its write would have no precondition.
    pub fn write(&mut self, request: RequestId) -> Option<DocumentWrite> {
        let precondition = self.precondition()?;
        let document = self.document()?.to_string();
        let Step::Confirming(confirmation) = &mut self.step else {
            return None;
        };
        confirmation.stage = Stage::Writing(request);
        Some(DocumentWrite {
            request,
            document,
            operation: confirmation.change.operation(),
            precondition,
        })
    }

    /// Starts the delete of the document and of every document under it, with `request` to name
    /// it, while the change is the delete of the document and [`Edit::can_write`].
    pub fn delete_recursively(&mut self, request: RequestId) -> Option<RecursiveDelete> {
        if !self.deletes_document() || !self.can_write() {
            return None;
        }
        let update_time = self.update_time()?;
        let document = self.document.clone()?;
        self.set_stage(Stage::DeletingRecursively(RecursiveProgress {
            request,
            deleted: 0,
            stopping: false,
        }));
        Some(RecursiveDelete {
            request,
            document,
            update_time,
        })
    }

    /// The precondition of the write of the change, while [`Edit::can_write`]: that no document
    /// has the name of a new one or of one that does not exist, else the update time of the
    /// document as last read.
    fn precondition(&mut self) -> Option<FirestoreWritePrecondition> {
        if !self.can_write() {
            return None;
        }
        if self.read.is_none() || self.creates() {
            return Some(FirestoreWritePrecondition::Exists(false));
        }
        match from_timestamp(self.update_time()?) {
            Ok(update_time) => Some(FirestoreWritePrecondition::UpdateTime(update_time)),
            Err(error) => {
                self.fail(error.into());
                None
            }
        }
    }

    /// The update time of the document as last read. A document read without one fails the
    /// change instead, since its write could not check that the document is unchanged.
    fn update_time(&mut self) -> Option<Timestamp> {
        let read = self.read.as_ref()?;
        let Some(update_time) = read.update_time else {
            let document = read.name.clone();
            self.fail(FsqError::NoUpdateTime(NoUpdateTime { document }));
            return None;
        };
        Some(update_time)
    }

    /// Counts `deleted` documents deleted so far by the recursive delete under way.
    pub fn count_deleted(&mut self, deleted: usize) {
        if let Some(Stage::DeletingRecursively(progress)) = self.stage_mut() {
            progress.deleted = deleted;
        }
    }

    /// Ends the recursive delete under way with the document still stored: `partial`, or the
    /// error of a call that ended without an answer, after the documents counted so far.
    pub fn end_partly(&mut self, partial: FsqResult<PartialDelete>) {
        let Some(Stage::DeletingRecursively(progress)) = self.stage_mut() else {
            return;
        };
        let partial = partial.unwrap_or_else(|error| PartialDelete {
            deleted: progress.deleted,
            halt: Halt::Failed(error),
        });
        self.set_stage(Stage::DeletedPartly(partial));
    }

    /// Waits for the document to be read again, with `request` to name the read.
    pub fn wait_for_read(&mut self, request: RequestId) {
        self.set_stage(Stage::Reading(request));
    }

    /// Takes `read`, the document as read again, `None` when it no longer exists, and waits for
    /// a key again with the change shown over it.
    pub fn read_again(&mut self, read: Option<FirestoreDocument>) {
        self.read = read;
        self.set_stage(Stage::Asking(Some(Note::Changed)));
    }

    pub fn fail(&mut self, error: FsqError) {
        self.set_stage(Stage::Failed(error));
    }

    /// Takes the refusal to create the new document over one of its name, and waits for `e` to
    /// give it another name, or `n`.
    pub fn refuse_existing(&mut self) {
        self.set_stage(Stage::Asking(Some(Note::Exists)));
    }

    /// Stops waiting for the write or the read, and asks a recursive delete to stop, which it
    /// does once its request in flight answers. `false` when the edit waited for none of them.
    pub fn stop_waiting(&mut self) -> bool {
        if !self.is_waiting() {
            return false;
        }
        match self.stage_mut() {
            Some(Stage::DeletingRecursively(progress)) => progress.stopping = true,
            Some(Stage::Reading(_)) => self.set_stage(Stage::Asking(Some(Note::ReadStopped))),
            _ => self.set_stage(Stage::Asking(Some(Note::WriteStopped))),
        }
        true
    }

    /// Stops waiting for the recursive delete that Ctrl-C already asked to stop, with its
    /// request in flight, and ends it with the documents counted so far. `false` when no
    /// recursive delete was stopping.
    pub fn abandon(&mut self) -> bool {
        let Some(Stage::DeletingRecursively(progress)) = self.stage_mut() else {
            return false;
        };
        if !progress.stopping {
            return false;
        }
        let deleted = progress.deleted;
        self.set_stage(Stage::DeletedPartly(PartialDelete {
            deleted,
            halt: Halt::Abandoned,
        }));
        true
    }

    fn stage_mut(&mut self) -> Option<&mut Stage> {
        match &mut self.step {
            Step::Confirming(confirmation) => Some(&mut confirmation.stage),
            Step::Editing(_) => None,
        }
    }

    fn set_stage(&mut self, stage: Stage) {
        if let Some(current) = self.stage_mut() {
            *current = stage;
        }
    }
}

fn map_value(fields: HashMap<String, Value>) -> Value {
    Value {
        value_type: Some(ValueType::MapValue(MapValue { fields })),
    }
}

/// A write of one document, as its confirmation showed it.
#[derive(Debug, PartialEq)]
pub struct DocumentWrite {
    pub request: RequestId,
    /// The full resource name of the document.
    pub document: String,
    pub operation: WriteOperation,
    pub precondition: FirestoreWritePrecondition,
}

#[derive(Debug, PartialEq)]
pub enum WriteOperation {
    /// Writes `fields` as the fields of the document. With a `mask`, only the field the mask
    /// names is written, or deleted where `fields` lack it, and every other field stays as
    /// stored.
    Update {
        fields: HashMap<String, Value>,
        mask: Option<MaskPath>,
    },
    Delete,
}

/// What Firestore answered to a write.
#[derive(Debug)]
pub enum WriteOutcome {
    /// The document as stored, with its new update time and any value the server set.
    Written(FirestoreDocument),
    Deleted,
    /// The precondition did not hold, so nothing was written.
    Stale,
    /// The write needed the document missing, and it exists, so nothing was written.
    Exists,
}

/// The delete of the document `document`, a full resource name, after every document under it,
/// at any depth, while the document still has `update_time`, the update time it was read with.
#[derive(Debug, PartialEq)]
pub struct RecursiveDelete {
    pub request: RequestId,
    pub document: String,
    pub update_time: Timestamp,
}

/// How far a recursive delete has got.
#[derive(Debug)]
pub struct RecursiveProgress {
    pub request: RequestId,
    /// The documents deleted so far.
    pub deleted: usize,
    /// Whether Ctrl-C asked the delete to stop, which it does once its request in flight answers.
    pub stopping: bool,
}

/// How a recursive delete ended.
#[derive(Debug)]
pub enum RecursiveOutcome {
    /// The document went, after every document under it.
    Deleted,
    Partial(PartialDelete),
}

/// A recursive delete that ended before the document went, or that was abandoned before it
/// answered: the document stays, unless an abandoned request deletes it, and so does every
/// document under it that the delete did not reach.
#[derive(Debug)]
pub struct PartialDelete {
    /// The documents under the document that the delete deleted.
    pub deleted: usize,
    pub halt: Halt,
}

/// Why a recursive delete ended before the document went.
#[derive(Debug)]
pub enum Halt {
    /// Ctrl-C stopped it between two requests.
    Stopped,
    /// The document changed since it was read: before the first request, with nothing deleted,
    /// or by the time its own delete went.
    Stale,
    Failed(FsqError),
    /// A second Ctrl-C stopped waiting for the request in flight, whose deletes, the document's
    /// own among them, may still reach Firestore.
    Abandoned,
}

impl From<FsqError> for Halt {
    fn from(error: FsqError) -> Self {
        Self::Failed(error)
    }
}
