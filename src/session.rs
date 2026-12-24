mod indexes;
mod rows;
mod statement;

use crate::browse::FilterHistory;
use crate::codegen::CodegenOptions;
use crate::collection_tree::{CollectionTree, CollectionTreeTarget};
use crate::connection::{Connection, EditionStatus, PipelineProbe};
use crate::databases::DatabaseListing;
use crate::describe::{DescribeTarget, Description};
use crate::errors::{FsqError, FsqResult};
use crate::meta::{meta_help, MetaCommand, Switch};
use crate::render::{
    counted, ExpandedMode, Footer, Grid, Output, OutputFormat, Theme, View, NAME_COLUMN,
};
use crate::script::{Input, Script};
use crate::walk::Walk;
use firestore::FirestoreCollectionId;
use rows::LastResult;
use std::collections::BTreeSet;
use std::future::Future;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::task::JoinHandle;

pub struct Settings {
    pub format: OutputFormat,
    pub expanded: ExpandedMode,
    pub timing: Switch,
    pub wait: Switch,
}

/// Whether a person is at the keyboard, who can be asked for the next page of rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interaction {
    Repl,
    Script,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flow {
    Continue,
    Quit,
}

/// The names the REPL completes: the collections and databases listed so far and the fields seen in
/// results.
#[derive(Debug, Default)]
pub struct Vocabulary {
    pub collections: BTreeSet<String>,
    pub databases: BTreeSet<String>,
    pub fields: BTreeSet<String>,
}

impl Vocabulary {
    fn remember_databases(&mut self, listing: &DatabaseListing) {
        self.databases
            .extend(listing.rows().iter().map(|row| row.id.to_string()));
    }

    fn remember_collections(&mut self, collection_ids: &[FirestoreCollectionId]) {
        self.collections
            .extend(collection_ids.iter().map(ToString::to_string));
    }
}

pub type SharedVocabulary = Arc<Mutex<Vocabulary>>;

pub struct Session {
    pub connection: Connection,
    pub settings: Settings,
    pub vocabulary: SharedVocabulary,
    pub output: Output,
    pub theme: Theme,
    interaction: Interaction,
    /// The text of the last `SELECT` that ran, for `\gen` without one.
    last_select: Option<String>,
    /// The rows of the last result, for `\x full N`.
    last_result: LastResult,
    /// The task that lists the root collections for completion while the prompt is already open.
    collections_loading: Option<JoinHandle<()>>,
    /// The filters `\browse` ran, which every later `\browse` of the session recalls.
    filter_history: FilterHistory,
}

impl Session {
    pub fn new(connection: Connection, settings: Settings, interaction: Interaction) -> Self {
        let output = Output::detect();
        Self {
            connection,
            settings,
            vocabulary: SharedVocabulary::default(),
            theme: output.theme(),
            output,
            interaction,
            last_select: None,
            last_result: LastResult::default(),
            collections_loading: None,
            filter_history: FilterHistory::default(),
        }
    }

    fn view(&self) -> View<'_> {
        View {
            theme: &self.theme,
            format: self.settings.format,
            expanded: self.settings.expanded,
            width: self.output.width(),
            documents_path: self.connection.db.get_documents_path(),
        }
    }

    /// Runs every statement and meta-command of `text` in order, and stops at the first error,
    /// which names the input it came from.
    pub async fn run_script(&mut self, text: &str) -> FsqResult<()> {
        for (index, input) in Script::parse(text).into_inputs().iter().enumerate() {
            let flow = self
                .run_input(input)
                .await
                .map_err(|error| error.in_input(index + 1, input))?;
            if flow == Flow::Quit {
                break;
            }
        }
        Ok(())
    }

    pub async fn run_input(&mut self, input: &Input) -> FsqResult<Flow> {
        match input {
            Input::Statement(sql) => {
                self.run_statement(sql).await?;
                Ok(Flow::Continue)
            }
            Input::Meta(line) => self.run_meta(line.parse()?).await,
        }
    }

    async fn run_meta(&mut self, command: MetaCommand) -> FsqResult<Flow> {
        match command {
            MetaCommand::Quit => return Ok(Flow::Quit),
            MetaCommand::Help => self
                .output
                .print(&meta_help(&self.theme, self.output.width()))?,
            MetaCommand::ListDatabases => self.list_databases().await?,
            MetaCommand::ListCollections(None) => self.run_statement("SHOW COLLECTIONS").await?,
            MetaCommand::ListCollections(Some(target)) => self.list_collection_tree(target).await?,
            MetaCommand::Describe(target) => self.describe(&target).await?,
            MetaCommand::Browse(target) => {
                crate::browse::run(&self.connection, target, &mut self.filter_history).await?
            }
            MetaCommand::ExpandedRow(row) => self.show_row(row)?,
            MetaCommand::Expanded(mode) => {
                self.settings.expanded = mode.unwrap_or(match self.settings.expanded {
                    ExpandedMode::Off => ExpandedMode::On,
                    ExpandedMode::On | ExpandedMode::Auto | ExpandedMode::Full => ExpandedMode::Off,
                });
                self.output
                    .notice(&format!("Expanded display is {}.", self.settings.expanded))?;
            }
            MetaCommand::Connect(database) => {
                let connecting = self.output.spinner("connecting", self.settings.format);
                let connected =
                    Connection::open(Some(self.connection.project.clone()), database).await;
                drop(connecting);
                self.connection = connected?;
                self.stop_loading_collections().await;
                self.greet()?;
                // The databases belong to the project, which stays.
                if let Ok(mut vocabulary) = self.vocabulary.lock() {
                    vocabulary.collections.clear();
                    vocabulary.fields.clear();
                }
                if self.interaction == Interaction::Repl {
                    self.start_loading_collections();
                }
            }
            MetaCommand::Timing(switch) => {
                self.settings.timing = self.switched("Timing", self.settings.timing, switch)?;
            }
            MetaCommand::Generate(generate) => {
                self.codegen(generate.sql.as_deref(), &generate.options)
                    .await?
            }
            MetaCommand::Wait(switch) => {
                self.settings.wait =
                    self.switched("Waiting for index builds", self.settings.wait, switch)?;
            }
        }
        Ok(Flow::Continue)
    }

    /// The switch `\timing` or `\wait` leaves `current` at: `requested`, or the other position
    /// when none was named. Tells the user which it is.
    fn switched(
        &self,
        name: &str,
        current: Switch,
        requested: Option<Switch>,
    ) -> FsqResult<Switch> {
        let switch = requested.unwrap_or(current.toggled());
        self.output.notice(&format!("{name} is {switch}."))?;
        Ok(switch)
    }

    pub async fn describe(&mut self, target: &DescribeTarget) -> FsqResult<()> {
        let started = Instant::now();
        let description = self
            .waiting(
                "sampling documents",
                Description::sample(&self.connection, target),
            )
            .await??;
        if let Ok(mut vocabulary) = self.vocabulary.lock() {
            vocabulary
                .fields
                .extend(description.top_level_fields().iter().cloned());
        }
        let documents = description.documents();
        let grid = description.into_grid();
        let footer = Footer {
            counted: counted(grid.len(), "field path", "field paths"),
            elapsed: started.elapsed(),
            notes: vec![format!(
                "from a sample of {}",
                counted(documents, "document", "documents")
            )],
        };
        self.print_grids(&[("", &grid)], &footer)
    }

    /// Prints the fluent Rust code of `sql`, or of the last `SELECT` that ran when it is `None`.
    pub async fn codegen(&self, sql: Option<&str>, options: &CodegenOptions) -> FsqResult<()> {
        let sql = sql
            .or(self.last_select.as_deref())
            .ok_or(FsqError::NoSelectToGenerate)?;
        let snippet = match options.sample_rows() {
            Some(rows) => {
                self.waiting(
                    "sampling documents",
                    options.sampled(&self.connection.db, sql, rows),
                )
                .await??
            }
            None => options.offline(sql)?,
        };
        self.output.print(&snippet)
    }

    async fn list_databases(&self) -> FsqResult<()> {
        let started = Instant::now();
        let listing = self
            .waiting(
                "listing databases",
                DatabaseListing::read(&self.connection.db),
            )
            .await??;
        self.remember_databases(&listing);
        if !listing.unreachable().is_empty() {
            self.output.notice(
                &self
                    .theme
                    .warning
                    .apply_to(format!(
                        "The list is incomplete: Firestore could not reach {}.",
                        listing.unreachable().join(", ")
                    ))
                    .to_string(),
            )?;
        }
        let grid = Grid::databases(listing.rows(), &self.connection.database);
        let footer = Footer {
            counted: counted(grid.len(), "database", "databases"),
            elapsed: started.elapsed(),
            notes: Vec::new(),
        };
        self.print_grids(&[("", &grid)], &footer)
    }

    async fn list_collection_tree(&self, target: CollectionTreeTarget) -> FsqResult<()> {
        let started = Instant::now();
        let tree = self
            .waiting(
                "listing collections",
                CollectionTree::walk(&self.connection.db, target),
            )
            .await??;
        let sample = tree.sample();
        let grid = tree.into_grid();
        let footer = Footer {
            counted: counted(grid.len(), "collection", "collections"),
            elapsed: started.elapsed(),
            notes: sample
                .map(|sample| {
                    let documents = counted(sample.documents(), "doc", "docs");
                    format!("sampled {documents} per collection")
                })
                .into_iter()
                .collect(),
        };
        self.print_grids(&[("", &grid)], &footer)
    }

    /// Prints row `number` of the last result in the expanded view without running anything.
    fn show_row(&self, number: NonZeroUsize) -> FsqResult<()> {
        let (documents, column_order) = self.last_result.row(number)?;
        self.output
            .print(&self.view().details(documents, number.get(), column_order))
    }

    /// Prints the grids of a statement and its footer in one write.
    fn print_grids(&self, grids: &[(&str, &Grid)], footer: &Footer) -> FsqResult<()> {
        let view = self.view();
        self.output
            .print(&format!("{}{}", view.grids(grids), view.footer(footer)))
    }

    pub fn greet(&self) -> FsqResult<()> {
        self.output
            .notice(&format!("Connected to {}.", self.connection.label()))?;
        if self.connection.pipelines == PipelineProbe::Refused {
            self.output.notice(
                &self
                    .theme
                    .warning
                    .apply_to("SQL may need an Enterprise edition database.")
                    .to_string(),
            )?;
        }
        match &self.connection.edition {
            EditionStatus::Unreadable(error) => self.output.notice(&format!(
                "The edition of the database could not be read: {error}"
            )),
            EditionStatus::Known(_) => Ok(()),
        }
    }

    /// Starts listing the root collections for completion in the background, since Firestore can
    /// take seconds to list them. Completion works without them until they arrive, and a listing
    /// that fails shows no error.
    pub fn start_loading_collections(&mut self) {
        let db = self.connection.db.clone();
        let vocabulary = self.vocabulary.clone();
        self.collections_loading = Some(tokio::spawn(async move {
            match Walk::new(&db).collection_ids(None).await {
                Ok(collection_ids) => {
                    if let Ok(mut vocabulary) = vocabulary.lock() {
                        vocabulary.remember_collections(&collection_ids);
                    }
                }
                Err(error) => tracing::debug!(%error, "no collections listed for completion"),
            }
        }));
    }

    /// Lists the databases of the project for completion in the background, as
    /// [`Self::start_loading_collections`] lists the collections. A refused listing leaves `\c`
    /// without names to complete.
    pub fn start_loading_databases(&self) {
        let db = self.connection.db.clone();
        let vocabulary = self.vocabulary.clone();
        tokio::spawn(async move {
            match DatabaseListing::read(&db).await {
                Ok(listing) => {
                    if let Ok(mut vocabulary) = vocabulary.lock() {
                        vocabulary.remember_databases(&listing);
                    }
                }
                Err(error) => tracing::debug!(%error, "no databases listed for completion"),
            }
        });
    }

    /// Ends the listing that [`Self::start_loading_collections`] started and waits until it has
    /// stopped touching the vocabulary, so that a listing of the previous database cannot land
    /// in the vocabulary of the next one.
    async fn stop_loading_collections(&mut self) {
        if let Some(loading) = self.collections_loading.take() {
            loading.abort();
            let _ = loading.await;
        }
    }

    fn remember_databases(&self, listing: &DatabaseListing) {
        if let Ok(mut vocabulary) = self.vocabulary.lock() {
            vocabulary.remember_databases(listing);
        }
    }

    fn remember_collections(&self, collection_ids: &[FirestoreCollectionId]) {
        if let Ok(mut vocabulary) = self.vocabulary.lock() {
            vocabulary.remember_collections(collection_ids);
        }
    }

    /// Waits for `future` as [`interruptible`] does, with a spinner reading `message` once the
    /// wait has lasted a moment.
    async fn waiting<F: Future>(&self, message: &str, future: F) -> FsqResult<F::Output> {
        let _spinner = self.output.spinner(message, self.settings.format);
        interruptible(future).await
    }

    pub fn report(&self, error: &FsqError) {
        self.output.report(error);
    }

    fn remember_fields(&self, grid: &Grid) {
        if let Ok(mut vocabulary) = self.vocabulary.lock() {
            vocabulary.fields.extend(
                grid.columns()
                    .iter()
                    .filter(|column| *column != NAME_COLUMN)
                    .cloned(),
            );
        }
    }
}

/// Runs `future` until it finishes or Ctrl-C stops it. Dropping a call stops the client's wait
/// for it, not Firestore's work on it.
async fn interruptible<F: Future>(future: F) -> FsqResult<F::Output> {
    tokio::select! {
        output = future => Ok(output),
        _ = tokio::signal::ctrl_c() => Err(FsqError::Interrupted),
    }
}
