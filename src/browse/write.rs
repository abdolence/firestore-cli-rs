//! The browser's writes: a change to one document, the confirmation that shows it before it is
//! written, and the write itself, whose precondition makes it fail rather than overwrite a change
//! made since the document was read.

use super::editor::ValueEditor;
use super::external::ExternalDraft;
use super::state::RequestId;
use super::tree::{MaskPath, NodePath};
use crate::errors::{FsqError, NoUpdateTime};
use firestore::gcloud_sdk::google::firestore::v1::value::ValueType;
use firestore::gcloud_sdk::google::firestore::v1::{MapValue, Value};
use firestore::gcloud_sdk::prost_types::Timestamp;
use firestore::FirestoreDocument;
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
    /// The full resource name of the document, and of the collection of a new document, which
    /// its change names.
    document: String,
    /// The document as last read, `None` once a read found that it no longer exists.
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
    /// Ctrl-C stopped waiting for a write or a read, which may have reached Firestore all the
    /// same.
    Stopped,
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

    /// The creation of a new document in `collection`, the full resource name of a collection,
    /// from `draft`, whose text names the document.
    pub fn creating(collection: String, draft: ExternalDraft) -> Self {
        Self {
            document: collection,
            read: None,
            step: Step::Editing(Draft::External(draft)),
        }
    }

    fn new(document: &FirestoreDocument, step: Step) -> Self {
        Self {
            document: document.name.clone(),
            read: Some(document.clone()),
            step,
        }
    }

    /// The full resource name of the document. A new document has the name its text gives once
    /// that reads as a change, and until then this is the name of its collection.
    pub fn document(&self) -> &str {
        match self.confirmation().map(Confirmation::change) {
            Some(Change::NewDocument { name, .. }) => name,
            _ => &self.document,
        }
    }

    /// Whether the change creates a new document.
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

    pub fn read(&self) -> Option<&FirestoreDocument> {
        self.read.as_ref()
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

    /// Whether the change waits for its write, or for the document to be read again.
    pub fn is_waiting(&self) -> bool {
        matches!(
            self.confirmation().map(Confirmation::stage),
            Some(Stage::Writing(_) | Stage::Reading(_))
        )
    }

    /// Whether `request` is the write or the read this edit waits for.
    pub fn waits_for(&self, request: RequestId) -> bool {
        matches!(
            self.confirmation().map(Confirmation::stage),
            Some(Stage::Writing(waited) | Stage::Reading(waited)) if *waited == request
        )
    }

    /// The field the change gives a value, while the document as last read does not have it.
    pub fn added_field(&self) -> Option<&MaskPath> {
        let Change::Field {
            path,
            value: Some(_),
        } = &self.confirmation()?.change
        else {
            return None;
        };
        let read = self.read.as_ref()?;
        NodePath::from(path)
            .value_in(read)
            .is_none()
            .then_some(path)
    }

    /// Whether the document no longer exists, so that the change has nothing to be written to.
    pub fn is_gone(&self) -> bool {
        self.read.is_none()
            && self
                .confirmation()
                .is_some_and(|confirmation| confirmation.change.needs_document())
    }

    /// This edit with the change its editor gives, waiting for its confirmation. A text that does
    /// not read as a value of the type of its field stays in the editor, with its error.
    pub fn submitted(self) -> Self {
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
        Self { step, ..self }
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
    /// `None` when no change waits for `y`, the document no longer exists, or a document of the
    /// new document's name does; a document read without its update time fails the change
    /// instead, since its write would have no precondition.
    pub fn write(&mut self, request: RequestId) -> Option<DocumentWrite> {
        let blocked = self.is_gone() || self.exists_already();
        let document = self.document().to_string();
        let Step::Confirming(confirmation) = &mut self.step else {
            return None;
        };
        if blocked || !matches!(confirmation.stage, Stage::Asking(_) | Stage::Failed(_)) {
            return None;
        }
        let precondition = match &self.read {
            Some(read) => match read.update_time {
                Some(update_time) => Precondition::UpdateTime(update_time),
                None => {
                    confirmation.stage =
                        Stage::Failed(FsqError::NoUpdateTime(NoUpdateTime { document }));
                    return None;
                }
            },
            None => Precondition::Missing,
        };
        confirmation.stage = Stage::Writing(request);
        Some(DocumentWrite {
            request,
            document,
            operation: confirmation.change.operation(),
            precondition,
        })
    }

    /// Waits for the document to be read again, with `request` to name the read.
    pub fn reread(&mut self, request: RequestId) {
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

    /// Stops waiting for the write or the read. `false` when the edit waited for neither.
    pub fn stop_waiting(&mut self) -> bool {
        if !self.is_waiting() {
            return false;
        }
        self.set_stage(Stage::Asking(Some(Note::Stopped)));
        true
    }

    fn set_stage(&mut self, stage: Stage) {
        if let Step::Confirming(confirmation) = &mut self.step {
            confirmation.stage = stage;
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
    pub precondition: Precondition,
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

/// What must hold of the stored document for a write to go ahead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Precondition {
    /// The document still has the update time it was read with.
    UpdateTime(Timestamp),
    /// The document does not exist.
    Missing,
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
