use crate::errors::{FsqError, FsqResult, InvalidCollectionPath};
use firestore::FirestoreCollectionId;
use std::fmt::{Display, Formatter};
use std::str::FromStr;

/// A collection by its path from the documents root: `books`, or `users/alice/orders` for a
/// subcollection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectionPath {
    parent: Option<String>,
    collection_id: FirestoreCollectionId,
}

impl CollectionPath {
    pub fn parent(&self) -> Option<&str> {
        self.parent.as_deref()
    }

    pub fn collection_id(&self) -> &FirestoreCollectionId {
        &self.collection_id
    }

    /// The collection `collection_id` under the document at `parent`, a path from the documents
    /// root.
    pub fn in_document(parent: &str, collection_id: FirestoreCollectionId) -> Self {
        Self {
            parent: Some(parent.to_string()),
            collection_id,
        }
    }

    /// The full resource name of the parent document, given the documents path of the database.
    pub fn parent_name(&self, documents_path: &str) -> Option<String> {
        self.parent
            .as_ref()
            .map(|parent| format!("{documents_path}/{parent}"))
    }
}

impl Display for CollectionPath {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match &self.parent {
            Some(parent) => write!(f, "{parent}/{}", self.collection_id),
            None => self.collection_id.fmt(f),
        }
    }
}

impl From<FirestoreCollectionId> for CollectionPath {
    fn from(collection_id: FirestoreCollectionId) -> Self {
        Self {
            parent: None,
            collection_id,
        }
    }
}

impl FromStr for CollectionPath {
    type Err = FsqError;

    fn from_str(path: &str) -> FsqResult<Self> {
        let invalid = |reason| {
            FsqError::InvalidCollectionPath(InvalidCollectionPath {
                path: path.to_string(),
                reason,
            })
        };
        if path.split('/').any(str::is_empty) {
            return Err(invalid("a segment is empty"));
        }
        if path.split('/').count().is_multiple_of(2) {
            return Err(invalid(
                "it names a document; a collection path has an odd number of segments",
            ));
        }
        let (parent, collection_id) = match path.rsplit_once('/') {
            Some((parent, collection_id)) => (Some(parent.to_string()), collection_id),
            None => (None, path),
        };
        Ok(Self {
            parent,
            collection_id: collection_id.parse()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_collection_path_names_a_root_collection_or_one_under_a_document() {
        let nested: CollectionPath = "users/alice/orders".parse().expect("a collection path");

        assert_eq!(nested.parent(), Some("users/alice"));
        assert_eq!(
            nested.collection_id(),
            &"orders"
                .parse::<FirestoreCollectionId>()
                .expect("a collection ID")
        );
        assert_eq!(
            "books"
                .parse::<CollectionPath>()
                .expect("a collection path")
                .parent(),
            None
        );
        assert!(matches!(
            "users/alice".parse::<CollectionPath>(),
            Err(FsqError::InvalidCollectionPath(_))
        ));
        assert!(matches!(
            "users//orders".parse::<CollectionPath>(),
            Err(FsqError::InvalidCollectionPath(_))
        ));
    }
}
