use super::Identifiers;
use crate::errors::{FsqError, FsqResult, UnshownConstruct};
use crate::render::NAME_COLUMN;
use firestore::gcloud_sdk::google::firestore::v1::value::ValueType;
use firestore::gcloud_sdk::google::firestore::v1::Value;
use firestore::{
    FirestoreDocument, FirestoreExpr, FirestoreFieldsStage, FirestorePipeline,
    FirestorePipelineStage, FirestoreSelection, FirestoreVector,
};
use std::collections::BTreeSet;
use std::fmt::{Display, Formatter};

// The Rust type that a field of the row struct reads a Firestore value into.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum FieldType {
    Integer,
    Double,
    String,
    Boolean,
    Timestamp,
    Vector,
    Reference,
    GeoPoint,
    Bytes,
    Json,
}

impl FieldType {
    // `None` for null, which is a value of every type.
    fn of(value: &Value) -> Option<Self> {
        Some(match value.value_type.as_ref()? {
            ValueType::NullValue(_) => return None,
            ValueType::IntegerValue(_) => Self::Integer,
            ValueType::DoubleValue(_) => Self::Double,
            ValueType::StringValue(_) => Self::String,
            ValueType::BooleanValue(_) => Self::Boolean,
            ValueType::TimestampValue(_) => Self::Timestamp,
            ValueType::MapValue(_) if FirestoreVector::is_vector(value) => Self::Vector,
            ValueType::ReferenceValue(_) => Self::Reference,
            ValueType::GeoPointValue(_) => Self::GeoPoint,
            ValueType::BytesValue(_) => Self::Bytes,
            ValueType::MapValue(_)
            | ValueType::ArrayValue(_)
            | ValueType::FieldReferenceValue(_)
            | ValueType::VariableReferenceValue(_)
            | ValueType::FunctionValue(_)
            | ValueType::PipelineValue(_) => Self::Json,
        })
    }

    fn rust_type(self) -> &'static str {
        match self {
            Self::Integer => "i64",
            Self::Double => "f64",
            Self::String => "String",
            Self::Boolean => "bool",
            Self::Timestamp => "FirestoreTimestamp",
            Self::Vector => "FirestoreVector",
            Self::Reference => "FirestoreReference",
            Self::GeoPoint => "FirestoreLatLng",
            Self::Bytes => "Vec<u8>",
            Self::Json => "serde_json::Value",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Integer => "integer",
            Self::Double => "double",
            Self::String => "string",
            Self::Boolean => "boolean",
            Self::Timestamp => "timestamp",
            Self::Vector => "vector",
            Self::Reference => "reference",
            Self::GeoPoint => "geo point",
            Self::Bytes => "bytes",
            Self::Json => "JSON",
        }
    }
}

// The struct the snippet reads its rows into.
pub(super) struct RowStruct {
    name: String,
    // Whether the rows carry a document name, which the field `id` reads from `_firestore_id`.
    named: bool,
    fields: Vec<RowField>,
}

struct RowField {
    column: String,
    identifier: String,
    field_type: FieldType,
    // Whether a sampled row lacks the column or holds null in it.
    optional: bool,
    doc: Option<String>,
}

impl RowStruct {
    // The row struct `name` of `pipeline`, typed from the `sample` rows. `None` when nothing
    // names the columns, with no sample and no select list: the rows are then documents.
    pub(super) fn new(
        name: &str,
        pipeline: &FirestorePipeline,
        sample: &[FirestoreDocument],
    ) -> FsqResult<Option<Self>> {
        let Some(mut columns) = Self::columns(pipeline, sample)? else {
            return Ok(None);
        };
        let named_column = columns
            .iter()
            .position(|column| column == NAME_COLUMN)
            .map(|position| columns.remove(position));
        let named = match sample {
            [] => named_column.is_some(),
            rows => rows.iter().any(|row| !row.name.is_empty()),
        };
        let mut identifiers = match named {
            true => Identifiers::reserving(&["id"]),
            false => Identifiers::default(),
        };
        let fields = columns
            .into_iter()
            .map(|column| RowField::new(column, &mut identifiers, sample))
            .collect();
        Ok(Some(Self {
            name: name.to_string(),
            named,
            fields,
        }))
    }

    // The names the rows hold their values under, in order: those of the select list when the
    // pipeline ends with one, and otherwise the sampled rows' field names alphabetically, since a
    // document's fields have no order.
    fn columns(
        pipeline: &FirestorePipeline,
        sample: &[FirestoreDocument],
    ) -> FsqResult<Option<Vec<String>>> {
        let projection = pipeline.stages.iter().rev().find(|stage| {
            !matches!(
                stage,
                FirestorePipelineStage::Sort(_)
                    | FirestorePipelineStage::Limit(_)
                    | FirestorePipelineStage::Offset(_)
            )
        });
        Ok(match projection {
            Some(FirestorePipelineStage::Fields(FirestoreFieldsStage { fields })) => {
                let mut names = Vec::new();
                for selection in fields {
                    let name = column_name(selection)?;
                    // Columns under one parent, `a.b` and `a.c`, arrive in one map, `a`.
                    if !names.contains(&name) {
                        names.push(name);
                    }
                }
                Some(names)
            }
            _ if sample.is_empty() => None,
            _ => Some(
                sample
                    .iter()
                    .flat_map(|row| row.fields.keys().cloned())
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect(),
            ),
        })
    }
}

// The name that the rows hold the value of `selection` under. Firestore reads an alias as a field
// path, just as it reads the path of a column without one.
fn column_name(selection: &FirestoreSelection) -> FsqResult<String> {
    match (&selection.alias, &selection.expr) {
        (Some(path), _) | (None, FirestoreExpr::Field(path)) => Ok(top_level_name(path)),
        (None, _) => Err(FsqError::CodegenNotShown(UnshownConstruct::NotFromASelect)),
    }
}

// The first name of the field path `path`, without its quotes. A dot outside backticks nests the
// value in a map of that name, and a backslash inside them stands for the character after it.
fn top_level_name(path: &str) -> String {
    let Some(quoted) = path.strip_prefix('`') else {
        return path
            .split_once('.')
            .map_or(path, |(name, _)| name)
            .to_string();
    };
    let mut name = String::new();
    let mut characters = quoted.chars();
    while let Some(character) = characters.next() {
        match character {
            '`' => break,
            '\\' => name.extend(characters.next()),
            _ => name.push(character),
        }
    }
    name
}

impl RowField {
    // The field of `column`, typed across the sampled rows, with a doc comment that says why
    // when the type is less than the values suggest.
    fn new(column: String, identifiers: &mut Identifiers, sample: &[FirestoreDocument]) -> Self {
        let identifier = identifiers.name(&column);
        if sample.is_empty() {
            return Self {
                column,
                identifier,
                field_type: FieldType::Json,
                optional: true,
                doc: None,
            };
        }
        let mut types = BTreeSet::new();
        let mut optional = false;
        for row in sample {
            let observed = row.fields.get(&column).and_then(FieldType::of);
            match observed {
                Some(observed) => {
                    types.insert(observed);
                }
                None => optional = true,
            }
        }
        let numbers = types.len() == 2
            && types.contains(&FieldType::Integer)
            && types.contains(&FieldType::Double);
        let types: Vec<FieldType> = types.into_iter().collect();
        let (field_type, doc) = match types[..] {
            [] => (
                FieldType::Json,
                Some("Absent or null in every sampled row.".to_string()),
            ),
            [only] => (only, None),
            _ if numbers => (FieldType::Double, None),
            [ref head @ .., last] => {
                let head: Vec<&str> = head.iter().map(|observed| observed.name()).collect();
                let doc = format!(
                    "Observed as {} and {} in the sample.",
                    head.join(", "),
                    last.name()
                );
                (FieldType::Json, Some(doc))
            }
        };
        Self {
            column,
            identifier,
            field_type,
            optional,
            doc,
        }
    }
}

impl Display for RowStruct {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "#[derive(Debug, Clone, Deserialize)]")?;
        writeln!(f, "struct {} {{", self.name)?;
        // A rename, not an alias, so that `id` does not also read a column named `id`.
        if self.named {
            writeln!(
                f,
                "#[serde(rename = \"_firestore_id\")] id: Option<String>,"
            )?;
        }
        for field in &self.fields {
            if let Some(doc) = &field.doc {
                writeln!(f, "/// {doc}")?;
            }
            if field.identifier.trim_start_matches("r#") != field.column {
                writeln!(f, "#[serde(rename = {:?})]", field.column)?;
            }
            if field.field_type == FieldType::Bytes {
                // `Vec<u8>` is a sequence to serde, so `serde_bytes` reads it as a byte string. A
                // field with `with` is no longer `None` when missing, so `default` restores that.
                let default = if field.optional { "default, " } else { "" };
                writeln!(f, "#[serde({default}with = \"serde_bytes\")]")?;
            }
            let rust_type = field.field_type.rust_type();
            match field.optional {
                true => writeln!(f, "{}: Option<{rust_type}>,", field.identifier)?,
                false => writeln!(f, "{}: {rust_type},", field.identifier)?,
            }
        }
        write!(f, "}}")
    }
}
