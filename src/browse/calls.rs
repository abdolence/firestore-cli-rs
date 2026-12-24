//! The Firestore calls the browser waits for, and the reads and writes they send.

use super::filter::FilterTail;
use super::state::{Message, BROWSE_DOCUMENT_LIMIT};
use super::write::{RecursiveDelete, RecursiveOutcome, WriteOperation, WriteOutcome};
use crate::collection_path::CollectionPath;
use crate::connection::{Connection, DatabaseId, ProjectId};
use crate::databases::DatabaseListing;
use crate::errors::{is_existing_document, is_failed_precondition, FsqError, FsqResult};
use crate::walk::Walk;
use firestore::{
    FirestoreCollectionId, FirestoreDb, FirestoreDocument, FirestoreSqlOptions,
    FirestoreWritePrecondition,
};
use futures::channel::mpsc::{self, UnboundedReceiver};
use futures::StreamExt;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::task::JoinHandle;

/// The Firestore calls the browser waits for, one slot for each kind.
///
/// An answer does not name its call. What matches it to the state that waits: every move to a
/// waiting state returns the effect that puts a new call in its slot, a call that leaves its slot
/// is aborted and never answers, and a state that no longer waits drops the answer. Only opening
/// the database that is open already needs no call.
#[derive(Default)]
pub(super) struct Calls {
    query: Option<Call<Vec<FirestoreDocument>>>,
    listing: Option<Call<Vec<FirestoreCollectionId>>>,
    databases: Option<Call<DatabaseListing>>,
    /// The client of a database the browser is about to move to, with its ID.
    connecting: Option<Call<(DatabaseId, FirestoreDb)>>,
    write: Option<Call<WriteOutcome>>,
    pub(super) recursive: Option<RecursiveCall>,
    read: Option<Call<Option<FirestoreDocument>>>,
}

impl Calls {
    pub(super) fn query(&mut self, db: &FirestoreDb, query: DocumentsQuery) {
        let db = db.clone();
        self.query = Some(Call::spawn(async move { query.documents(&db).await }));
    }

    /// Lists the collections under the document `parent`, a full resource name, or under the root
    /// when there is none.
    pub(super) fn list_collections(&mut self, db: &FirestoreDb, parent: Option<String>) {
        let db = db.clone();
        self.listing = Some(Call::spawn(async move {
            Walk::new(&db).collection_ids(parent.as_deref()).await
        }));
    }

    pub(super) fn list_databases(&mut self, db: &FirestoreDb) {
        let db = db.clone();
        self.databases = Some(Call::spawn(async move { DatabaseListing::read(&db).await }));
    }

    pub(super) fn connect(&mut self, project: &ProjectId, database: DatabaseId) {
        let project = project.clone();
        self.connecting = Some(Call::spawn(async move {
            let client = Connection::client(&project, &database).await?;
            Ok((database, client))
        }));
    }

    pub(super) fn write(&mut self, db: &FirestoreDb, write: DocumentWrite) {
        let db = db.clone();
        self.write = Some(Call::spawn(async move { write.send(&db).await }));
    }

    pub(super) fn delete_recursively(&mut self, db: &FirestoreDb, delete: RecursiveDelete) {
        let db = db.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let (counts, progress) = mpsc::unbounded();
        let stopped = Arc::clone(&stop);
        let call = Call::spawn(async move {
            let count = |deleted| {
                // Fails only once the browser dropped the receiver, and with it the call.
                let _ = counts.unbounded_send(deleted);
            };
            delete.run(&db, &stopped, count).await
        });
        self.recursive = Some(RecursiveCall {
            call,
            progress,
            stop,
        });
    }

    pub(super) fn read_document(&mut self, db: &FirestoreDb, document: String) {
        let db = db.clone();
        self.read = Some(Call::spawn(
            async move { read_document(&db, &document).await },
        ));
    }

    pub(super) fn cancel(&mut self) {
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
    pub(super) async fn answer(&mut self) -> Answer {
        tokio::select! {
            outcome = Call::ended(&mut self.query) => {
                Answer::Message(Message::DocumentsLoaded { outcome })
            }
            outcome = Call::ended(&mut self.listing) => {
                Answer::Message(Message::CollectionsListed { outcome })
            }
            outcome = Call::ended(&mut self.databases) => {
                Answer::Message(Message::DatabasesListed { outcome })
            }
            outcome = Call::ended(&mut self.connecting) => Answer::Connected(outcome),
            outcome = Call::ended(&mut self.write) => {
                Answer::Message(Message::Written { outcome })
            }
            message = RecursiveCall::answer(&mut self.recursive) => Answer::Message(message),
            outcome = Call::ended(&mut self.read) => {
                Answer::Message(Message::DocumentRead { outcome })
            }
        }
    }
}

pub(super) enum Answer {
    Message(Message),
    /// The client of a database the browser asked to move to, or why there is none. The browser
    /// keeps the client itself, since the page does not hold a connection.
    Connected(FsqResult<(DatabaseId, FirestoreDb)>),
}

/// A Firestore call the browser waits for, stopped when it is dropped.
struct Call<T> {
    task: JoinHandle<FsqResult<T>>,
}

impl<T: Send + 'static> Call<T> {
    fn spawn(call: impl Future<Output = FsqResult<T>> + Send + 'static) -> Self {
        Self {
            task: tokio::spawn(call),
        }
    }
}

impl<T> Call<T> {
    /// Waits for the call in `slot` to end and empties the slot. Never ends while the slot is
    /// empty.
    async fn ended(slot: &mut Option<Self>) -> FsqResult<T> {
        let Some(call) = slot else {
            return std::future::pending().await;
        };
        let outcome = call.outcome().await;
        *slot = None;
        outcome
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
pub(super) struct RecursiveCall {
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
        // The delete holds the sender until it ends, so the counts run out only then.
        if let Some(deleted) = recursive.progress.next().await {
            return Message::RecursiveProgress { deleted };
        }
        let outcome = recursive.call.outcome().await;
        *slot = None;
        Message::RecursivelyDeleted { outcome }
    }
}

impl<T> Drop for Call<T> {
    fn drop(&mut self) {
        self.task.abort();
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

#[derive(Debug, PartialEq)]
pub struct DocumentWrite {
    /// The full resource name of the document.
    pub document: String,
    pub operation: WriteOperation,
    pub precondition: FirestoreWritePrecondition,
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
pub(super) async fn read_document(
    db: &FirestoreDb,
    document: &str,
) -> FsqResult<Option<FirestoreDocument>> {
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
    use crate::browse::fixtures::opened;
    use crate::browse::state::Load;
    #[cfg(feature = "ci-live")]
    use crate::browse::{
        editor::FilterHistory,
        external::EditorOutcome,
        fixtures::{field_path, live_collection, point_at, save},
        state::{Browser, Effect},
        write::{Change, Edit},
    };
    use futures::FutureExt;
    use std::time::Duration;

    fn books(filter: &str) -> DocumentsQuery {
        DocumentsQuery {
            collection: "books".parse().expect("a collection path"),
            filter: FilterTail::from(filter),
        }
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

    #[tokio::test]
    async fn a_call_replaced_or_cancelled_never_answers() {
        let listed = |id: &str| {
            let ids = vec![id.parse().expect("a collection ID")];
            Call::spawn(async { Ok(ids) })
        };
        let mut calls = Calls {
            listing: Some(listed("authors")),
            ..Calls::default()
        };
        // Lets the first call end, so that its answer waits in the slot.
        tokio::task::yield_now().await;

        calls.listing = Some(listed("books"));

        let Answer::Message(Message::CollectionsListed { outcome }) = calls.answer().await else {
            panic!("no listing")
        };
        let ids = outcome.expect("the listing");
        assert_eq!(
            ids.iter().map(ToString::to_string).collect::<Vec<_>>(),
            ["books"]
        );
        assert!(calls.answer().now_or_never().is_none());

        calls.listing = Some(listed("orders"));
        tokio::task::yield_now().await;
        calls.cancel();
        assert!(calls.answer().now_or_never().is_none());
    }

    async fn panicking_query() -> FsqResult<Vec<FirestoreDocument>> {
        panic!("a bug in the query")
    }

    #[tokio::test]
    async fn a_call_that_panics_fails_its_load() {
        let (mut browser, _) = opened("books", "");
        let mut calls = Calls {
            query: Some(Call::spawn(panicking_query())),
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
        let stale = edit.write().expect("a write");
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
        browser.update(Message::DocumentsLoaded { outcome: read });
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
            let write = edit.write().expect("a write");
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
        browser.update(Message::DocumentsLoaded { outcome: read });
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
        let outcome = stale.send(&db).await;
        let Some(Effect::ReadDocument { document }) = browser.update(Message::Written { outcome })
        else {
            panic!("no read")
        };
        let outcome = read_document(&db, &document).await;
        browser.update(Message::DocumentRead { outcome });
        let Some(Effect::Write(write)) = browser.update(Message::Confirm) else {
            panic!("no write over the document read again")
        };
        let outcome = write.send(&db).await;
        browser.update(Message::Written { outcome });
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
        let outcome = write.send(db).await;
        browser.update(Message::Written { outcome });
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
        browser.update(Message::DocumentsLoaded { outcome: read });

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
        let Some(Effect::ListSubcollections { document }) = browser.update(Message::Delete) else {
            panic!("no listing")
        };
        let outcome = Walk::new(&db).collection_ids(Some(&document)).await;
        browser.update(Message::CollectionsListed { outcome });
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
