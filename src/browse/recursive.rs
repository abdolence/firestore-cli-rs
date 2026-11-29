//! The delete of a document with every document under it, at any depth. Each document goes after
//! every document under it, in requests of at most [`WRITES_PER_BATCH`] deletes, and the document
//! itself goes last, alone, with the update time it was read with, so that a delete stopped
//! between two requests leaves no document under one it deleted.

use super::write::{Halt, PartialDelete, RecursiveDelete, RecursiveOutcome};
use crate::describe::CollectionPath;
use crate::errors::{DeleteRefused, FsqError, FsqResult};
use crate::import::WRITES_PER_BATCH;
use crate::walk::{DocumentStream, Walk, COLLECTION_ID_CALLS_IN_FLIGHT};
use firestore::gcloud_sdk::google::firestore::v1::write::Operation;
use firestore::gcloud_sdk::google::firestore::v1::{Precondition as WritePrecondition, Write};
use firestore::gcloud_sdk::google::rpc::Status;
use firestore::gcloud_sdk::tonic::Code;
use firestore::{
    FirestoreCollectionId, FirestoreDb, FirestoreSimpleBatchWriter, FirestoreWritePrecondition,
};
use futures::stream::BoxStream;
use futures::{StreamExt, TryStreamExt};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};

/// The reads and the writes a recursive delete is made of.
pub trait DocumentTree: Sync {
    /// The IDs of the collections under the document `document`, a full resource name.
    fn collection_ids(
        &self,
        document: &str,
    ) -> impl Future<Output = FsqResult<Vec<FirestoreCollectionId>>> + Send;

    /// The documents of the collection `collection_id` under the document `parent`, a full
    /// resource name, by ID. A document that does not exist and has subcollections is one of
    /// them, without a create time.
    fn documents(
        &self,
        parent: &str,
        collection_id: &FirestoreCollectionId,
    ) -> impl Future<Output = FsqResult<DocumentStream<'_>>> + Send;

    /// Sends `writes` in one request, and the status Firestore answered for each, in their order.
    fn write(&self, writes: Vec<Write>) -> impl Future<Output = FsqResult<Vec<Status>>> + Send;
}

/// Firestore, as a recursive delete reads and writes it.
pub struct FirestoreTree<'a> {
    db: &'a FirestoreDb,
    writer: FirestoreSimpleBatchWriter,
}

impl<'a> FirestoreTree<'a> {
    pub async fn new(db: &'a FirestoreDb) -> FsqResult<Self> {
        Ok(Self {
            db,
            writer: db.create_simple_batch_writer().await?,
        })
    }
}

impl DocumentTree for FirestoreTree<'_> {
    async fn collection_ids(&self, document: &str) -> FsqResult<Vec<FirestoreCollectionId>> {
        Walk::new(self.db).collection_ids(Some(document)).await
    }

    async fn documents(
        &self,
        parent: &str,
        collection_id: &FirestoreCollectionId,
    ) -> FsqResult<DocumentStream<'_>> {
        let parent = FirestoreDb::relative_document_name(self.db.get_documents_path(), parent);
        let path = CollectionPath::in_document(parent, collection_id.clone());
        Walk::new(self.db).documents(&path, true, None).await
    }

    async fn write(&self, writes: Vec<Write>) -> FsqResult<Vec<Status>> {
        let mut batch = self.writer.new_batch();
        batch.writes = writes;
        Ok(batch.write().await?.statuses)
    }
}

impl RecursiveDelete {
    /// Deletes every document under the document, then the document itself. `progress` takes
    /// the count of documents deleted after each request. Once `stop` is set, no further request
    /// goes out, and the delete ends with what it deleted.
    pub async fn run(
        self,
        tree: &impl DocumentTree,
        stop: &AtomicBool,
        progress: impl FnMut(usize) + Send,
    ) -> RecursiveOutcome {
        let mut deletion = Deletion {
            tree,
            stop,
            progress,
            queued: Vec::new(),
            deleted: 0,
        };
        match deletion.delete(self).await {
            Ok(()) => RecursiveOutcome::Deleted,
            Err(halt) => RecursiveOutcome::Partial(PartialDelete {
                deleted: deletion.deleted,
                halt,
            }),
        }
    }
}

/// A recursive delete under way.
struct Deletion<'t, T, P> {
    tree: &'t T,
    stop: &'t AtomicBool,
    /// Takes the count of documents deleted after each request.
    progress: P,
    /// The documents the next request deletes, each after every document under it.
    queued: Vec<String>,
    deleted: usize,
}

impl<'t, T: DocumentTree, P: FnMut(usize)> Deletion<'t, T, P> {
    async fn delete(&mut self, top: RecursiveDelete) -> Result<(), Halt> {
        self.delete_under(&top.document).await?;
        self.send_queued().await?;
        let precondition: WritePrecondition =
            FirestoreWritePrecondition::try_from(top.precondition)?
                .try_into()
                .map_err(FsqError::from)?;
        self.send(vec![top.document], Some(precondition)).await
    }

    /// Queues the delete of every document under `top`, each after every document under it, and
    /// sends the queued deletes whenever they fill a request. A document that does not exist is
    /// walked for the documents under it, and has nothing to delete.
    async fn delete_under(&mut self, top: &str) -> Result<(), Halt> {
        let tree = self.tree;
        let collection_ids = tree.collection_ids(top).await?;
        let mut parents = vec![Parent::top(top.to_string(), collection_ids)];
        while let Some(parent) = parents.last_mut() {
            self.check_stop()?;
            let Some(child) = parent.next_child(tree).await? else {
                if let Some(walked) = parents.pop().filter(|walked| walked.deletes) {
                    self.queue(walked.name).await?;
                }
                continue;
            };
            if !child.collection_ids.is_empty() {
                parents.push(Parent::from(child));
            } else if child.exists {
                self.queue(child.name).await?;
            }
        }
        Ok(())
    }

    /// Queues the delete of `document`, and sends the queued deletes once they fill a request.
    async fn queue(&mut self, document: String) -> Result<(), Halt> {
        self.queued.push(document);
        if self.queued.len() < WRITES_PER_BATCH {
            return Ok(());
        }
        self.send_queued().await
    }

    async fn send_queued(&mut self) -> Result<(), Halt> {
        if self.queued.is_empty() {
            return Ok(());
        }
        let documents = std::mem::take(&mut self.queued);
        self.send(documents, None).await
    }

    /// Sends the deletes of `documents` in one request, each with `precondition`, and counts the
    /// documents deleted. A delete that Firestore refused ends the recursive delete once the
    /// request is counted, and so does a precondition that did not hold, as [`Halt::Stale`].
    async fn send(
        &mut self,
        documents: Vec<String>,
        precondition: Option<WritePrecondition>,
    ) -> Result<(), Halt> {
        self.check_stop()?;
        let writes = documents
            .iter()
            .map(|document| Write {
                operation: Some(Operation::Delete(document.clone())),
                current_document: precondition,
                ..Write::default()
            })
            .collect();
        let statuses = self.tree.write(writes).await?;
        let mut halt = None;
        for (document, status) in documents.into_iter().zip(statuses) {
            match Code::from(status.code) {
                Code::Ok => self.deleted += 1,
                Code::FailedPrecondition if precondition.is_some() => {
                    halt.get_or_insert(Halt::Stale);
                }
                code => {
                    halt.get_or_insert(Halt::Failed(FsqError::DeleteRefused(DeleteRefused {
                        document,
                        code,
                        message: status.message,
                    })));
                }
            }
        }
        (self.progress)(self.deleted);
        halt.map_or(Ok(()), Err)
    }

    fn check_stop(&self) -> Result<(), Halt> {
        if self.stop.load(Ordering::Relaxed) {
            return Err(Halt::Stopped);
        }
        Ok(())
    }
}

/// A document whose subcollections the walk is in.
struct Parent<'t> {
    /// The full resource name of the document.
    name: String,
    /// Whether the walk deletes the document once it has queued every document under it. It
    /// does not for the top document, which goes alone, nor for one that does not exist.
    deletes: bool,
    /// The subcollections the walk has not started on.
    collection_ids: std::vec::IntoIter<FirestoreCollectionId>,
    /// The documents of the subcollection being walked.
    children: Option<BoxStream<'t, FsqResult<Child>>>,
}

/// A document of a subcollection, and the IDs of the collections under it.
struct Child {
    name: String,
    exists: bool,
    collection_ids: Vec<FirestoreCollectionId>,
}

impl From<Child> for Parent<'_> {
    fn from(child: Child) -> Self {
        Self {
            name: child.name,
            deletes: child.exists,
            collection_ids: child.collection_ids.into_iter(),
            children: None,
        }
    }
}

impl<'t> Parent<'t> {
    /// The document the recursive delete is of, `name`, with the collections under it.
    fn top(name: String, collection_ids: Vec<FirestoreCollectionId>) -> Self {
        Self {
            name,
            deletes: false,
            collection_ids: collection_ids.into_iter(),
            children: None,
        }
    }

    /// The next document under this one, of the subcollection being walked or of the next one,
    /// `None` once every subcollection is walked. The collections under the documents are listed
    /// [`COLLECTION_ID_CALLS_IN_FLIGHT`] documents at a time.
    async fn next_child(&mut self, tree: &'t impl DocumentTree) -> FsqResult<Option<Child>> {
        loop {
            if let Some(children) = &mut self.children {
                if let Some(child) = children.try_next().await? {
                    return Ok(Some(child));
                }
            }
            let Some(collection_id) = self.collection_ids.next() else {
                return Ok(None);
            };
            let documents = tree.documents(&self.name, &collection_id).await?;
            let children = documents
                .map(move |document| async move {
                    let document = document?;
                    let collection_ids = tree.collection_ids(&document.name).await?;
                    Ok(Child {
                        exists: document.create_time.is_some(),
                        name: document.name,
                        collection_ids,
                    })
                })
                .buffered(COLLECTION_ID_CALLS_IN_FLIGHT);
            self.children = Some(children.boxed());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browse::fixtures::READ_AT;
    use crate::browse::state::RequestId;
    use crate::browse::write::Precondition;
    use crate::render::fixtures::DOCUMENTS_PATH;
    use firestore::gcloud_sdk::google::firestore::v1::precondition::ConditionType;
    use firestore::FirestoreDocument;
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// Documents in memory, and the requests a delete sent to them.
    #[derive(Default)]
    struct Stored {
        /// The collections under each document, by its name, with the documents of each.
        collections: HashMap<String, Vec<(FirestoreCollectionId, Vec<FirestoreDocument>)>>,
        /// The code each delete of a document is answered with, by its name, `OK` for any other.
        answers: HashMap<String, Code>,
        /// Set while the first request is in flight, as Ctrl-C would set it, when asked to be.
        stop: AtomicBool,
        stops_during_first_request: bool,
        requests: Mutex<Vec<Vec<Write>>>,
    }

    impl Stored {
        /// These documents with the collection `collection_id` under `parent`, which holds
        /// `documents`.
        fn with(
            mut self,
            parent: &str,
            collection_id: &str,
            documents: Vec<FirestoreDocument>,
        ) -> Self {
            let collection_id = collection_id.parse().expect("a collection ID");
            self.collections
                .entry(parent.to_string())
                .or_default()
                .push((collection_id, documents));
            self
        }

        /// The names of the documents each request deleted, in order.
        fn deleted(&self) -> Vec<Vec<String>> {
            self.requests()
                .iter()
                .map(|writes| {
                    writes
                        .iter()
                        .map(|write| deleted_name(write).to_string())
                        .collect()
                })
                .collect()
        }

        fn requests(&self) -> Vec<Vec<Write>> {
            self.requests.lock().expect("an unpoisoned lock").clone()
        }
    }

    impl DocumentTree for Stored {
        async fn collection_ids(&self, document: &str) -> FsqResult<Vec<FirestoreCollectionId>> {
            let collections = self.collections.get(document).into_iter().flatten();
            Ok(collections.map(|(id, _)| id.clone()).collect())
        }

        async fn documents(
            &self,
            parent: &str,
            collection_id: &FirestoreCollectionId,
        ) -> FsqResult<DocumentStream<'_>> {
            let documents = self
                .collections
                .get(parent)
                .into_iter()
                .flatten()
                .find(|(id, _)| id == collection_id)
                .map(|(_, documents)| documents.clone())
                .unwrap_or_default();
            Ok(futures::stream::iter(documents.into_iter().map(Ok)).boxed())
        }

        async fn write(&self, writes: Vec<Write>) -> FsqResult<Vec<Status>> {
            let statuses = writes
                .iter()
                .map(|write| Status {
                    code: self
                        .answers
                        .get(deleted_name(write))
                        .copied()
                        .unwrap_or(Code::Ok)
                        .into(),
                    ..Status::default()
                })
                .collect();
            let mut requests = self.requests.lock().expect("an unpoisoned lock");
            requests.push(writes);
            if requests.len() == 1 && self.stops_during_first_request {
                self.stop.store(true, Ordering::Relaxed);
            }
            Ok(statuses)
        }
    }

    fn deleted_name(write: &Write) -> &str {
        match &write.operation {
            Some(Operation::Delete(name)) => name,
            other => panic!("not a delete: {other:?}"),
        }
    }

    const ALICE: &str = "users/alice";

    /// The full resource name of the document at `path`.
    fn name(path: &str) -> String {
        format!("{DOCUMENTS_PATH}/{path}")
    }

    fn stored_at(path: &str) -> FirestoreDocument {
        FirestoreDocument {
            name: name(path),
            fields: HashMap::new(),
            create_time: Some(READ_AT),
            update_time: Some(READ_AT),
        }
    }

    /// A document that does not exist, listed for the subcollections under it.
    fn missing_at(path: &str) -> FirestoreDocument {
        FirestoreDocument {
            create_time: None,
            update_time: None,
            ..stored_at(path)
        }
    }

    /// `count` documents of `collection`, `<collection>/<prefix>000` on.
    fn documents_of(collection: &str, prefix: &str, count: usize) -> Vec<FirestoreDocument> {
        (0..count)
            .map(|number| stored_at(&format!("{collection}/{prefix}{number:03}")))
            .collect()
    }

    /// Alice, with two orders, the first with two items, and a draft that does not exist with
    /// a line.
    fn alice_with_orders() -> Stored {
        Stored::default()
            .with(
                &name(ALICE),
                "orders",
                vec![
                    stored_at("users/alice/orders/o1"),
                    stored_at("users/alice/orders/o2"),
                ],
            )
            .with(
                &name("users/alice/orders/o1"),
                "items",
                vec![
                    stored_at("users/alice/orders/o1/items/i1"),
                    stored_at("users/alice/orders/o1/items/i2"),
                ],
            )
            .with(
                &name(ALICE),
                "drafts",
                vec![missing_at("users/alice/drafts/d1")],
            )
            .with(
                &name("users/alice/drafts/d1"),
                "lines",
                vec![stored_at("users/alice/drafts/d1/lines/l1")],
            )
    }

    fn delete_of_alice() -> RecursiveDelete {
        RecursiveDelete {
            request: RequestId::default(),
            document: name(ALICE),
            precondition: Precondition::UpdateTime(READ_AT),
        }
    }

    /// Runs the delete of Alice over `tree`, with the stop of `tree`, and the counts it reported.
    async fn delete_alice(tree: &Stored) -> (RecursiveOutcome, Vec<usize>) {
        let mut counts = Vec::new();
        let outcome = delete_of_alice()
            .run(tree, &tree.stop, |deleted| counts.push(deleted))
            .await;
        (outcome, counts)
    }

    #[tokio::test]
    async fn every_document_goes_after_the_documents_under_it_and_the_top_one_goes_last_alone() {
        let tree = alice_with_orders();

        let (outcome, _) = delete_alice(&tree).await;

        assert!(matches!(outcome, RecursiveOutcome::Deleted), "{outcome:?}");
        let under_alice = [
            "users/alice/orders/o1/items/i1",
            "users/alice/orders/o1/items/i2",
            "users/alice/orders/o1",
            "users/alice/orders/o2",
            "users/alice/drafts/d1/lines/l1",
        ];
        assert_eq!(
            tree.deleted(),
            [under_alice.map(name).to_vec(), vec![name(ALICE)]]
        );
    }

    #[tokio::test]
    async fn only_the_delete_of_the_top_document_carries_its_update_time() {
        let tree = alice_with_orders();

        delete_alice(&tree).await;

        let requests = tree.requests();
        let (top, under) = requests.split_last().expect("a request");
        assert!(under
            .iter()
            .flatten()
            .all(|write| write.current_document.is_none()));
        let [top] = top.as_slice() else {
            panic!("not one write: {top:?}")
        };
        assert_eq!(
            top.current_document,
            Some(WritePrecondition {
                condition_type: Some(ConditionType::UpdateTime(READ_AT)),
            })
        );
    }

    #[tokio::test]
    async fn a_stop_during_a_request_ends_after_it_with_its_count_and_leaves_the_top_document() {
        let tree = Stored {
            stops_during_first_request: true,
            ..Stored::default().with(
                &name(ALICE),
                "orders",
                documents_of("users/alice/orders", "o", 700),
            )
        };

        let (outcome, counts) = delete_alice(&tree).await;

        assert!(
            matches!(
                outcome,
                RecursiveOutcome::Partial(PartialDelete {
                    deleted: 500,
                    halt: Halt::Stopped
                })
            ),
            "{outcome:?}"
        );
        assert_eq!(counts, [500]);
        let deleted = tree.deleted();
        assert_eq!(deleted.len(), 1);
        assert!(!deleted
            .iter()
            .flatten()
            .any(|deleted| *deleted == name(ALICE)));
    }

    #[tokio::test]
    async fn a_refused_delete_ends_with_the_count_and_the_refusal_and_leaves_the_top_document() {
        let refused = "users/alice/orders/o550";
        let tree = Stored {
            answers: HashMap::from([(name(refused), Code::PermissionDenied)]),
            ..Stored::default().with(
                &name(ALICE),
                "orders",
                documents_of("users/alice/orders", "o", 600),
            )
        };

        let (outcome, counts) = delete_alice(&tree).await;

        let RecursiveOutcome::Partial(PartialDelete {
            deleted,
            halt: Halt::Failed(FsqError::DeleteRefused(DeleteRefused { document, code, .. })),
        }) = outcome
        else {
            panic!("not refused: {outcome:?}")
        };
        assert_eq!(
            (deleted, document, code),
            (599, name(refused), Code::PermissionDenied)
        );
        assert_eq!(counts, [500, 599]);
        assert!(!tree
            .deleted()
            .iter()
            .flatten()
            .any(|deleted| *deleted == name(ALICE)));
    }

    #[tokio::test]
    async fn a_top_document_changed_since_it_was_read_stays_once_everything_under_it_is_deleted() {
        let tree = Stored {
            answers: HashMap::from([(name(ALICE), Code::FailedPrecondition)]),
            ..alice_with_orders()
        };

        let (outcome, _) = delete_alice(&tree).await;

        assert!(
            matches!(
                outcome,
                RecursiveOutcome::Partial(PartialDelete {
                    deleted: 5,
                    halt: Halt::Stale
                })
            ),
            "{outcome:?}"
        );
    }
}
