//! The external editor, `$VISUAL` or `$EDITOR`, on a temporary file that holds a value the
//! one-line editor does not take, any value as tagged JSON, or a whole document.

use super::hex::{hex_lines, HexDump, HEX_BYTES_PER_LINE};
use super::state::EditorChoice;
use super::tree::MaskPath;
use super::write::Change;
use crate::errors::{
    EditorFailed, FileAccess, FsqError, FsqResult, InvalidEditedText, UnclosedQuote,
};
use crate::render::View;
use firestore::gcloud_sdk::google::firestore::v1::value::ValueType;
use firestore::gcloud_sdk::google::firestore::v1::Value;
use firestore::{FirestoreDb, FirestoreDocument};
use std::collections::HashMap;
use std::io::Write;
use std::process::Command;
use tempfile::TempPath;
use uuid::Uuid;

/// The key of the tagged JSON document that holds its name.
const DOCUMENT_NAME_KEY: &str = "__name__";

/// A field or a whole document in the external editor: the text the editor opened with first,
/// and the text it saved last, which it opens with again.
#[derive(Debug)]
pub struct ExternalDraft {
    subject: Subject,
    /// The documents path of the database, which references and `__name__` are relative to.
    documents_path: String,
    opened: String,
    text: String,
    /// Why the text was not written, until the editor saves again.
    error: Option<FsqError>,
}

#[derive(Debug)]
enum Subject {
    Field {
        path: MaskPath,
        value: FieldValue,
    },
    /// The document named `name`, with the fields it had when the editor first opened.
    Document {
        name: String,
        fields: HashMap<String, Value>,
    },
    /// A document to create in `collection`, the full resource name of a collection, under the
    /// ID its `__name__` gives, else under `id`.
    NewDocument {
        collection: String,
        id: String,
        template: Template,
    },
}

/// What the editor of a new document first opens with.
#[derive(Debug, Clone, Copy)]
enum Template {
    /// No fields, so that a save as it opened writes nothing.
    Empty,
    /// The fields of another document, which a save as it opened writes under the new ID.
    Copy,
}

/// The value of a field as the editor first opened with it, in the form the editor shows it in.
#[derive(Debug)]
enum FieldValue {
    /// Any value, as tagged JSON, which names its type.
    TaggedJson(Value),
    /// A string, as its text.
    Text(String),
    /// Bytes, as the hex dump the value popup shows.
    HexDump(Vec<u8>),
}

impl ExternalDraft {
    /// A draft of `value`, the value of the field at `path`: as tagged JSON for
    /// [`EditorChoice::External`], and else a string as its text, bytes as a hex dump and any other
    /// value as tagged JSON.
    pub fn field(path: MaskPath, value: &Value, choice: EditorChoice, view: &View<'_>) -> Self {
        let value = match (choice, &value.value_type) {
            (EditorChoice::Fitting, Some(ValueType::StringValue(text))) => {
                FieldValue::Text(text.clone())
            }
            (EditorChoice::Fitting, Some(ValueType::BytesValue(bytes))) => {
                FieldValue::HexDump(bytes.clone())
            }
            _ => FieldValue::TaggedJson(value.clone()),
        };
        let text = value.text(view);
        Self::new(Subject::Field { path, value }, text, view)
    }

    /// A draft of the whole of `document`, as the tagged JSON document `fsq export` writes.
    pub fn document(document: &FirestoreDocument, view: &View<'_>) -> Self {
        let json = view.tagged_document(document);
        let subject = Subject::Document {
            name: document.name.clone(),
            fields: document.fields.clone(),
        };
        Self::new(subject, format!("{json:#}\n"), view)
    }

    /// A draft of a new document in `collection`, the full resource name of a collection, as
    /// the tagged JSON document `fsq export` writes: with the fields of `copied`, else none, and
    /// a `__name__` of the path of the collection and a `/`, for the ID to follow. Left so, or
    /// left out, the document gets a new UUID v7.
    pub fn new_document(
        collection: String,
        copied: Option<&FirestoreDocument>,
        view: &View<'_>,
    ) -> Self {
        let template = FirestoreDocument {
            name: format!("{collection}/"),
            fields: copied
                .map(|copied| copied.fields.clone())
                .unwrap_or_default(),
            create_time: None,
            update_time: None,
        };
        let json = view.tagged_document(&template);
        let subject = Subject::NewDocument {
            collection,
            id: Uuid::now_v7().to_string(),
            template: copied.map_or(Template::Empty, |_| Template::Copy),
        };
        Self::new(subject, format!("{json:#}\n"), view)
    }

    fn new(subject: Subject, text: String, view: &View<'_>) -> Self {
        Self {
            subject,
            documents_path: view.documents_path.to_string(),
            opened: text.clone(),
            text,
            error: None,
        }
    }

    /// What the editor opens: the text it saved last, else the value.
    pub fn file(&self) -> EditorFile {
        let extension = match &self.subject {
            Subject::Field {
                value: FieldValue::TaggedJson(_),
                ..
            }
            | Subject::Document { .. }
            | Subject::NewDocument { .. } => "json",
            Subject::Field {
                value: FieldValue::Text(_) | FieldValue::HexDump(_),
                ..
            } => "txt",
        };
        EditorFile {
            text: self.text.clone(),
            extension,
        }
    }

    /// The field the draft changes, `None` for the whole document.
    pub fn path(&self) -> Option<&MaskPath> {
        match &self.subject {
            Subject::Field { path, .. } => Some(path),
            Subject::Document { .. } | Subject::NewDocument { .. } => None,
        }
    }

    /// Why the text the editor saved last was not written: it did not read as a value, or the
    /// editor did not run.
    pub fn error(&self) -> Option<&FsqError> {
        self.error.as_ref()
    }

    /// Keeps `text`, as the editor saved it, to be read and to open the editor with again.
    pub fn keep(&mut self, text: String) {
        self.text = text;
    }

    /// Whether the text reads back to the value as the editor first opened with it, so that
    /// there is nothing to write. A copy of a document as it opened is a change all the same.
    pub fn changes_nothing(&self) -> bool {
        let Some(opened) = self.subject.opened() else {
            return false;
        };
        self.text == self.opened || self.read().is_ok_and(|change| change == opened)
    }

    /// The change the text stands for. `None` for a text that does not read as one, and
    /// [`Self::error`] says why until the editor saves again.
    pub fn submit(&mut self) -> Option<Change> {
        match self.read() {
            Ok(change) => {
                self.error = None;
                Some(change)
            }
            Err(error) => {
                self.error = Some(FsqError::InvalidEditedText(error));
                None
            }
        }
    }

    /// Keeps `error`, of an editor that did not run or of a file that was not read back.
    pub fn fail(&mut self, error: FsqError) {
        self.error = Some(error);
    }

    fn read(&self) -> Result<Change, InvalidEditedText> {
        match &self.subject {
            Subject::Field { path, value } => Ok(Change::Field {
                path: path.clone(),
                value: Some(value.read(&self.text, &self.documents_path)?),
            }),
            Subject::Document { name, .. } => {
                let json = serde_json::from_str(&self.text).map_err(InvalidEditedText::NotJson)?;
                let document = FirestoreDb::deserialize_doc_from_json(&self.documents_path, json)
                    .map_err(InvalidEditedText::NotTagged)?;
                if document.name != *name {
                    let relative = |name| {
                        FirestoreDb::relative_document_name(&self.documents_path, name).to_string()
                    };
                    return Err(InvalidEditedText::Renamed {
                        read: relative(name),
                        edited: relative(&document.name),
                    });
                }
                Ok(Change::Document(Some(document.fields)))
            }
            Subject::NewDocument { collection, id, .. } => self.read_new_document(collection, id),
        }
    }

    /// The new document the text stands for, in `collection`, under the ID its `__name__` gives,
    /// else under `id`. A `__name__` that is not a string is left for the tagged encoding to
    /// refuse.
    fn read_new_document(&self, collection: &str, id: &str) -> Result<Change, InvalidEditedText> {
        let mut json = serde_json::from_str(&self.text).map_err(InvalidEditedText::NotJson)?;
        if let serde_json::Value::Object(object) = &mut json {
            let named = match object.get(DOCUMENT_NAME_KEY) {
                None => Some(id),
                Some(serde_json::Value::String(name)) => {
                    Some(self.new_document_id(collection, name)?.unwrap_or(id))
                }
                Some(_) => None,
            };
            if let Some(named) = named.map(|named| format!("{collection}/{named}")) {
                object.insert(DOCUMENT_NAME_KEY.to_string(), named.into());
            }
        }
        let document = FirestoreDb::deserialize_doc_from_json(&self.documents_path, json)
            .map_err(InvalidEditedText::NotTagged)?;
        Ok(Change::NewDocument {
            name: document.name,
            fields: document.fields,
        })
    }

    /// The ID that `name`, the `__name__` of a new document in `collection`, gives it, `None`
    /// for the path of the collection and a `/` alone. A document of another collection, or one
    /// deeper down, is refused.
    fn new_document_id<'n>(
        &self,
        collection: &str,
        name: &'n str,
    ) -> Result<Option<&'n str>, InvalidEditedText> {
        let collection = FirestoreDb::relative_document_name(&self.documents_path, collection);
        let id = FirestoreDb::relative_document_name(&self.documents_path, name)
            .strip_prefix(collection)
            .and_then(|rest| rest.strip_prefix('/'))
            .filter(|id| !id.contains('/'))
            .ok_or_else(|| InvalidEditedText::OutsideCollection {
                collection: collection.to_string(),
                edited: name.to_string(),
            })?;
        Ok(Some(id).filter(|id| !id.is_empty()))
    }
}

impl Subject {
    /// The change that writes nothing new, the value as the editor first opened with it. `None`
    /// for a copy of a document, which is new as it opened.
    fn opened(&self) -> Option<Change> {
        Some(match self {
            Self::Field { path, value } => Change::Field {
                path: path.clone(),
                value: Some(value.value()),
            },
            Self::Document { fields, .. } => Change::Document(Some(fields.clone())),
            Self::NewDocument {
                collection,
                id,
                template: Template::Empty,
            } => Change::NewDocument {
                name: format!("{collection}/{id}"),
                fields: HashMap::new(),
            },
            Self::NewDocument {
                template: Template::Copy,
                ..
            } => return None,
        })
    }
}

impl FieldValue {
    /// The text of the file the editor opens. Its last line ends in a line break, as editors end
    /// a file, which reading it back drops from a string.
    fn text(&self, view: &View<'_>) -> String {
        match self {
            Self::TaggedJson(value) => format!("{:#}\n", view.tagged_json(value)),
            Self::Text(text) => format!("{text}\n"),
            Self::HexDump(bytes) => hex_lines(bytes, HEX_BYTES_PER_LINE)
                .iter()
                .map(|line| format!("{line}\n"))
                .collect(),
        }
    }

    fn value(&self) -> Value {
        let value_type = match self {
            Self::TaggedJson(value) => value.value_type.clone(),
            Self::Text(text) => Some(ValueType::StringValue(text.clone())),
            Self::HexDump(bytes) => Some(ValueType::BytesValue(bytes.clone())),
        };
        Value { value_type }
    }

    /// The value `text` reads as, in the form of this value. Tagged JSON may name another type.
    fn read(&self, text: &str, documents_path: &str) -> Result<Value, InvalidEditedText> {
        let value_type = match self {
            Self::TaggedJson(_) => {
                let json = serde_json::from_str(text).map_err(InvalidEditedText::NotJson)?;
                FirestoreDb::deserialize_value_from_json(documents_path, json)
                    .map_err(InvalidEditedText::NotTagged)?
                    .value
                    .value_type
            }
            Self::Text(_) => Some(ValueType::StringValue(
                text.strip_suffix('\n').unwrap_or(text).to_string(),
            )),
            Self::HexDump(_) => Some(ValueType::BytesValue(text.parse::<HexDump>()?.into_value())),
        };
        Ok(Value { value_type })
    }
}

/// A text for the external editor, with the extension of the file it is in, which tells the
/// editor its format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorFile {
    pub text: String,
    pub extension: &'static str,
}

/// How the external editor ended.
#[derive(Debug, PartialEq, Eq)]
pub enum EditorOutcome {
    /// It exited with success, and the file then held this text.
    Saved(String),
    /// It exited with a failure, as Vim's `:cq` makes it, which asks for nothing to be written.
    Failed,
}

/// The variables that name the external editor, in the order they are read.
const EDITOR_VARIABLES: [&str; 2] = ["VISUAL", "EDITOR"];

/// The editor when no variable names one.
const DEFAULT_EDITOR: &str = "vi";

/// The program of the external editor, and the arguments that go before the file it edits.
#[derive(Debug, PartialEq, Eq)]
pub struct EditorCommand {
    program: String,
    arguments: Vec<String>,
}

impl EditorCommand {
    /// The editor `$VISUAL` names, else `$EDITOR`, else `vi`, read through `variable` and split
    /// into words as a shell splits them. A variable that is not set or holds no word is passed
    /// over.
    pub fn from_environment(variable: impl Fn(&str) -> Option<String>) -> FsqResult<Self> {
        for name in EDITOR_VARIABLES {
            let Some(value) = variable(name) else {
                continue;
            };
            let Some(words) = shlex::split(&value) else {
                return Err(FsqError::UnclosedQuote(UnclosedQuote {
                    command: name,
                    arguments: value,
                }));
            };
            let mut words = words.into_iter();
            if let Some(program) = words.next() {
                return Ok(Self {
                    program,
                    arguments: words.collect(),
                });
            }
        }
        Ok(Self {
            program: DEFAULT_EDITOR.to_string(),
            arguments: Vec::new(),
        })
    }

    /// Runs the editor on a new temporary file that holds `file`, and once it exits with success,
    /// reads the file back. The file is removed whatever the outcome.
    pub fn edit(&self, file: &EditorFile) -> FsqResult<EditorOutcome> {
        let path = file.create()?;
        let status = Command::new(&self.program)
            .args(&self.arguments)
            .arg(&path)
            .status()
            .map_err(|source| {
                FsqError::EditorFailed(EditorFailed {
                    program: self.program.clone(),
                    source,
                })
            })?;
        if !status.success() {
            return Ok(EditorOutcome::Failed);
        }
        std::fs::read_to_string(&path)
            .map(EditorOutcome::Saved)
            .map_err(|error| FsqError::file_access(&path, FileAccess::Read, error))
    }
}

impl EditorFile {
    /// A new file in the temporary directory that holds the text, removed when the path is
    /// dropped. No handle to it stays open, so that an editor can replace it.
    fn create(&self) -> FsqResult<TempPath> {
        let mut file = tempfile::Builder::new()
            .prefix("fsq-")
            .suffix(&format!(".{}", self.extension))
            .tempfile()
            .map_err(|error| {
                FsqError::file_access(&std::env::temp_dir(), FileAccess::Write, error)
            })?;
        file.write_all(self.text.as_bytes())
            .map_err(|error| FsqError::file_access(file.path(), FileAccess::Write, error))?;
        Ok(file.into_temp_path())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browse::fixtures::{browser_of, field_path};
    use crate::render::fixtures::{dune, string, value, vector};
    use firestore::gcloud_sdk::google::firestore::v1::{ArrayValue, MapValue};

    /// The draft of `value` in a field `value` of a document of `books`.
    fn draft_of(value: &Value, choice: EditorChoice) -> ExternalDraft {
        let browser = browser_of("books", "", Vec::new());
        let path = field_path(&["value"]).mask().expect("a top-level field");
        ExternalDraft::field(path, value, choice, &browser.value_view())
    }

    #[test]
    fn every_form_reads_back_to_the_value_it_opened_with() {
        let every_type = value(ValueType::MapValue(MapValue {
            fields: dune().fields,
        }));
        let empty_array = value(ValueType::ArrayValue(ArrayValue { values: Vec::new() }));
        let fitting = [
            string("A desert planet,\nand a duke's son\n"),
            value(ValueType::BytesValue(Vec::new())),
            value(ValueType::BytesValue((0..=40).collect())),
            every_type.clone(),
        ];
        let tagged = [every_type, empty_array, vector(&[0.4, 0.2]), string("Dune")];
        let drafts = fitting
            .iter()
            .map(|value| (value, draft_of(value, EditorChoice::Fitting)))
            .chain(
                tagged
                    .iter()
                    .map(|value| (value, draft_of(value, EditorChoice::External))),
            );

        for (opened, mut draft) in drafts {
            let read = match draft.submit() {
                Some(Change::Field { value, .. }) => value,
                other => panic!("{opened:?} read back as {other:?}: {:?}", draft.error()),
            };
            assert_eq!(read.as_ref(), Some(opened), "{}", draft.file().text);
        }
        let browser = browser_of("books", "", Vec::new());
        let mut document = ExternalDraft::document(&dune(), &browser.value_view());
        assert_eq!(
            document.submit(),
            Some(Change::Document(Some(dune().fields)))
        );
    }

    /// A lookup of the environment that holds `variables` alone.
    fn environment<'a>(
        variables: &'a [(&'a str, &'a str)],
    ) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            variables
                .iter()
                .find(|(variable, _)| *variable == name)
                .map(|(_, value)| value.to_string())
        }
    }

    fn command(program: &str, arguments: &[&str]) -> EditorCommand {
        EditorCommand {
            program: program.to_string(),
            arguments: arguments.iter().map(ToString::to_string).collect(),
        }
    }

    #[test]
    fn the_editor_is_visual_else_editor_else_vi_split_into_words_as_a_shell_splits_them() {
        let both = [("VISUAL", "code --wait"), ("EDITOR", "nano")];
        let blank_visual = [("VISUAL", " "), ("EDITOR", "'my editor' -w")];
        let unclosed = [("VISUAL", "vim 'notes")];

        assert_eq!(
            EditorCommand::from_environment(environment(&both)).ok(),
            Some(command("code", &["--wait"]))
        );
        assert_eq!(
            EditorCommand::from_environment(environment(&blank_visual)).ok(),
            Some(command("my editor", &["-w"]))
        );
        assert_eq!(
            EditorCommand::from_environment(environment(&[])).ok(),
            Some(command("vi", &[]))
        );
        assert!(matches!(
            EditorCommand::from_environment(environment(&unclosed)),
            Err(FsqError::UnclosedQuote(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn the_editor_edits_a_temporary_file_that_is_removed_once_it_exits() {
        let directory = tempfile::tempdir().expect("a test directory");
        let edited_path = directory.path().join("edited-path");
        let script = directory.path().join("editor.sh");
        std::fs::write(
            &script,
            format!(
                "printf '%s' \"$1\" > '{}'\nprintf 'Dune Messiah\\n' > \"$1\"\n",
                edited_path.display()
            ),
        )
        .expect("the editor script");
        let visual = format!("sh '{}'", script.display());
        let editor = EditorCommand::from_environment(environment(&[("VISUAL", &visual)]))
            .expect("an editor");
        let file = EditorFile {
            text: "Dune\n".to_string(),
            extension: "txt",
        };

        let outcome = editor.edit(&file);
        let edited = std::fs::read_to_string(&edited_path).expect("the path the editor got");

        assert_eq!(
            outcome.ok(),
            Some(EditorOutcome::Saved("Dune Messiah\n".to_string()))
        );
        assert!(edited.ends_with(".txt"), "{edited}");
        assert!(!std::path::Path::new(&edited).exists());
    }

    #[cfg(unix)]
    #[test]
    fn an_editor_that_exits_with_a_failure_saves_nothing() {
        let editor = EditorCommand::from_environment(environment(&[("EDITOR", "sh -c 'exit 1'")]))
            .expect("an editor");
        let file = EditorFile {
            text: "Dune\n".to_string(),
            extension: "txt",
        };

        assert_eq!(editor.edit(&file).ok(), Some(EditorOutcome::Failed));
    }
}
