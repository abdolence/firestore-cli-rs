use crate::describe::SampleSize;
use crate::errors::{
    FsqError, FsqResult, InvalidGeneratedRust, InvalidParameter, ParameterProblem,
};
use firestore::{
    FirestoreDb, FirestoreDocument, FirestoreExpr, FirestorePipeline, FirestorePipelineSource,
    FirestoreSqlOptions, FirestoreSqlParameters, FirestoreSqlStatement, FirestoreVector,
};
use heck::{ToSnakeCase, ToUpperCamelCase};
use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;

mod emit;
use emit::Emitter;

mod row;
use row::RowStruct;

// The documents path a SELECT is translated against. The emitter writes paths relative to it,
// and the snippet reads its own `db`'s documents path at run time.
const CODEGEN_DOCUMENTS_PATH: &str = "projects/codegen/databases/(default)/documents";

#[derive(Debug, Clone, PartialEq, clap::Args)]
pub struct CodegenArgs {
    #[arg(
        value_name = "SELECT",
        help = "The SELECT to show the fluent Rust code of"
    )]
    pub sql: String,

    #[command(flatten)]
    pub options: CodegenOptions,
}

#[derive(Debug, Clone, PartialEq, clap::Args)]
pub struct CodegenOptions {
    #[arg(
        long = "param",
        value_name = "NAME=VALUE",
        help = "Bind @name to a JSON literal, which gives the argument its type: 4, 4.0, true, \"text\""
    )]
    pub parameters: Vec<ParameterBinding>,

    #[arg(
        long,
        value_name = "N",
        conflicts_with = "offline",
        default_value_t = SampleSize::CODEGEN_DEFAULT,
        help = "Run the SELECT for at most this many rows to type the row struct"
    )]
    pub sample: SampleSize,

    #[arg(
        long,
        help = "Do not run the SELECT: every field is typed as unknown JSON"
    )]
    pub offline: bool,
}

impl CodegenOptions {
    /// How many rows to run the SELECT for, or `None` when `--offline` skips the run.
    pub fn sample_rows(&self) -> Option<SampleSize> {
        (!self.offline).then_some(self.sample)
    }

    /// The code of `sql` with every field of the row struct typed as unknown, from the text alone.
    pub fn offline(&self, sql: &str) -> FsqResult<String> {
        self.fluent_rust(sql, &[])
    }

    /// The code of `sql`, with the row struct typed from the first `rows` rows that `db` returns
    /// for it. The statement is checked before it runs, so that a statement that is not a
    /// SELECT is refused and never sent.
    pub async fn sampled(
        &self,
        db: &FirestoreDb,
        sql: &str,
        rows: SampleSize,
    ) -> FsqResult<String> {
        self.offline(sql)?;
        let sample = self
            .parameters
            .iter()
            .fold(db.fluent().sql(sql), |builder, parameter| {
                builder.param(parameter.name.clone(), &parameter.value)
            })
            .options(FirestoreSqlOptions::read_only().with_max_rows(rows.documents()))
            .query()
            .await?;
        self.fluent_rust(sql, &sample)
    }

    /// The fluent pipeline code of `sql`, a `SELECT`, as a formatted Rust snippet: a row
    /// struct, and an async function that runs the pipeline and takes the parameters as its
    /// arguments, with the SQL in a comment on top.
    ///
    /// `sample` holds rows the statement returned, which type the fields of the row struct; with
    /// no rows, every field is an `Option<serde_json::Value>`, and a statement without a select
    /// list returns documents. Nothing is sent.
    ///
    /// Fails for a statement that the translator refuses, which includes a parameter whose value
    /// the translation reads, with the firestore crate's error. Fails with
    /// [`FsqError::CodegenNeedsSelect`] for any other statement than a `SELECT`, and with
    /// [`FsqError::CodegenNotShown`] for a `SELECT` with a construct the snippet cannot show.
    fn fluent_rust(&self, sql: &str, sample: &[FirestoreDocument]) -> FsqResult<String> {
        let pipeline = self.pipeline(sql)?;
        let arguments = Argument::all(&self.parameters);

        let collection_id = source_collection_id(&pipeline);
        let row_name = match collection_id.to_upper_camel_case() {
            name if name.starts_with(|first: char| first.is_ascii_digit()) => {
                format!("Collection{name}Row")
            }
            name => format!("{name}Row"),
        };
        let function_name = match collection_id.to_snake_case() {
            name if name.is_empty() => "query".to_string(),
            name => format!("query_{name}"),
        };
        let row = RowStruct::new(&row_name, &pipeline, sample)?;
        let (rows_type, run) = match &row {
            Some(_) => (
                format!("Vec<{row_name}>"),
                format!(".obj::<{row_name}>().query().await"),
            ),
            None => (
                "Vec<FirestoreDocument>".to_string(),
                ".query().await".to_string(),
            ),
        };
        let body =
            Emitter::new(&arguments).pipeline("db.fluent().pipeline().select()", &pipeline)?;
        let signature: String = arguments
            .iter()
            .map(|argument| {
                format!(
                    ", {}: {}",
                    argument.identifier,
                    argument.argument_type.rust_type()
                )
            })
            .collect();
        let function = format!(
            "async fn {function_name}(db: &FirestoreDb{signature}) -> FirestoreResult<{rows_type}> {{ {body}{run} }}"
        );
        let uses = match row {
            Some(_) => "use firestore::*;\nuse serde::Deserialize;",
            None => "use firestore::*;",
        };

        let mut snippet: String = sql
            .lines()
            .map(|line| format!("// {}\n", line.trim_end()))
            .collect();
        let items = [
            Some(uses.to_string()),
            row.map(|row| row.to_string()),
            Some(function),
        ];
        for (index, item) in items.into_iter().flatten().enumerate() {
            if index > 0 {
                snippet.push('\n');
            }
            snippet.push_str(&formatted(&item)?);
        }
        Ok(snippet)
    }

    // The pipeline of `sql`, with each parameter left as a placeholder for the emitter to name.
    fn pipeline(&self, sql: &str) -> FsqResult<FirestorePipeline> {
        // The options guard statements that run, and this one does not, so they allow all that a
        // SELECT can hold. No `with_max_rows`: it would add a `LIMIT` the snippet must not show.
        let options = FirestoreSqlOptions::new()
            .allow_subqueries()
            .allow_index_statements();
        let statement = FirestoreSqlStatement::translate_with_placeholders(
            CODEGEN_DOCUMENTS_PATH,
            sql,
            &FirestoreSqlParameters::from(self),
            &options,
        )?;
        match statement {
            FirestoreSqlStatement::Query(pipeline) => Ok(pipeline),
            _ => Err(FsqError::CodegenNeedsSelect),
        }
    }
}

fn source_collection_id(pipeline: &FirestorePipeline) -> &str {
    match &pipeline.source {
        FirestorePipelineSource::Collection(source) => &source.collection_id,
        FirestorePipelineSource::CollectionGroup(source) => &source.collection_id,
        _ => "",
    }
}

// A parameter of the statement, as an argument of the snippet's function.
struct Argument {
    // What the pipeline holds in the parameter's place: `@name`.
    placeholder: String,
    identifier: String,
    argument_type: ArgumentType,
}

impl Argument {
    // In the order of the names. A name bound twice takes its last value, as in the translator.
    fn all(parameters: &[ParameterBinding]) -> Vec<Self> {
        let bound: BTreeMap<&str, &serde_json::Value> = parameters
            .iter()
            .map(|parameter| (parameter.name.as_str(), &parameter.value))
            .collect();
        // `db` is the function's own argument, and the others are the closure parameters that
        // the emitted code binds, which an argument of the same name would shadow.
        let mut identifiers = Identifiers::reserving(&["db", "e", "q", "s"]);
        bound
            .into_iter()
            .map(|(name, value)| Self {
                placeholder: format!("@{name}"),
                identifier: identifiers.name(name),
                argument_type: ArgumentType::from(value),
            })
            .collect()
    }
}

// The type of an argument of the snippet's function, by the JSON value bound to the parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArgumentType {
    Integer,
    Double,
    String,
    Boolean,
    Vector,
    Json,
}

impl ArgumentType {
    // A borrowed type for every value that is not `Copy`, so that more than one closure can use
    // the argument.
    fn rust_type(self) -> &'static str {
        match self {
            Self::Integer => "i64",
            Self::Double => "f64",
            Self::String => "&str",
            Self::Boolean => "bool",
            Self::Vector => "&FirestoreVector",
            Self::Json => "&serde_json::Value",
        }
    }
}

impl From<&serde_json::Value> for ArgumentType {
    fn from(value: &serde_json::Value) -> Self {
        match value {
            serde_json::Value::Bool(_) => Self::Boolean,
            serde_json::Value::Number(number) if number.is_f64() => Self::Double,
            serde_json::Value::Number(_) => Self::Integer,
            serde_json::Value::String(_) => Self::String,
            // An object can spell a vector as Firestore stores it, and the statement then
            // receives a vector rather than a map.
            serde_json::Value::Object(_)
                if matches!(
                    FirestoreExpr::constant(value),
                    FirestoreExpr::Constant(constant) if FirestoreVector::is_vector(&constant.value)
                ) =>
            {
                Self::Vector
            }
            // A null says nothing of the type, and JSON holds any value.
            serde_json::Value::Null
            | serde_json::Value::Array(_)
            | serde_json::Value::Object(_) => Self::Json,
        }
    }
}

// `rust`, one item group of the snippet, as prettyplease prints it. The parse also proves that
// the emitter wrote valid Rust.
fn formatted(rust: &str) -> FsqResult<String> {
    syn::parse_file(rust)
        .map(|file| prettyplease::unparse(&file))
        .map_err(|source| {
            FsqError::InvalidGeneratedRust(InvalidGeneratedRust {
                rust: rust.to_string(),
                source,
            })
        })
}

// The identifiers given out in one scope, the row struct's fields or the function's arguments,
// so that no two names share one.
#[derive(Debug, Default)]
struct Identifiers(BTreeSet<String>);

impl Identifiers {
    fn reserving(identifiers: &[&str]) -> Self {
        Self(identifiers.iter().map(|name| name.to_string()).collect())
    }

    // The snake_case identifier for `name`, a column or a parameter. A name that starts with a
    // digit gets `field_` before it, a keyword is written raw, and a name that an earlier one
    // took gets `_2`, `_3`...
    fn name(&mut self, name: &str) -> String {
        let base = match name.to_snake_case() {
            base if base.is_empty() => "field".to_string(),
            base if base.starts_with(|first: char| first.is_ascii_digit()) => {
                format!("field_{base}")
            }
            base => base,
        };
        let mut candidate = escaped(base.clone());
        let mut count = 1;
        while !self.0.insert(candidate.clone()) {
            count += 1;
            candidate = escaped(format!("{base}_{count}"));
        }
        candidate
    }
}

// `identifier` as Rust accepts it: a keyword is a raw identifier, Rust's `r#` form, except the
// path keywords, which cannot be raw. `gen` is reserved from edition 2024 on but not by syn,
// which parses the 2021 grammar, so it is written raw to build in both.
fn escaped(identifier: String) -> String {
    match identifier.as_str() {
        "self" | "super" | "crate" => format!("{identifier}_"),
        "gen" => format!("r#{identifier}"),
        _ if syn::parse_str::<syn::Ident>(&identifier).is_err() => format!("r#{identifier}"),
        _ => identifier,
    }
}

impl From<&CodegenOptions> for FirestoreSqlParameters {
    fn from(options: &CodegenOptions) -> Self {
        options
            .parameters
            .iter()
            .fold(Self::new(), |parameters, parameter| {
                parameters.param(parameter.name.clone(), &parameter.value)
            })
    }
}

/// A `--param`: the name of a `@name` parameter and the JSON literal bound to it.
#[derive(Debug, Clone, PartialEq)]
pub struct ParameterBinding {
    pub name: String,
    pub value: serde_json::Value,
}

impl FromStr for ParameterBinding {
    type Err = FsqError;

    fn from_str(argument: &str) -> FsqResult<Self> {
        let invalid = |problem| {
            FsqError::InvalidParameter(InvalidParameter {
                argument: argument.to_string(),
                problem,
            })
        };
        let (name, value) = argument
            .split_once('=')
            .ok_or_else(|| invalid(ParameterProblem::MissingValue))?;
        if name.trim().is_empty() {
            return Err(invalid(ParameterProblem::EmptyName));
        }
        Ok(Self {
            name: name.trim().to_string(),
            value: serde_json::from_str(value.trim())
                .map_err(|source| invalid(ParameterProblem::NotJson(source)))?,
        })
    }
}

/// The arguments of `\gen`: a SELECT, or none for the last one that ran, and the options of
/// `fsq codegen`.
#[derive(Debug, Clone, PartialEq, clap::Args)]
pub struct GenerateCommand {
    #[arg(
        value_name = "SELECT",
        help = "The SELECT to show the fluent Rust code of; the last one that ran when it is left out"
    )]
    pub sql: Option<String>,

    #[command(flatten)]
    pub options: CodegenOptions,
}

#[cfg(test)]
pub(crate) mod tests;
