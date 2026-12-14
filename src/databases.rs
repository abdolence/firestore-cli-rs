//! The databases of a project as Firestore lists them, which the browser's top level and `\c`
//! without a name show.

use crate::connection::DatabaseId;
use crate::errors::FsqResult;
use firestore::{
    FirestoreDatabaseEdition, FirestoreDatabaseListing, FirestoreDatabaseType, FirestoreDb,
    FirestoreListedDatabase, FirestoreLocationId, ValueStruct,
};
use std::cmp::Ordering;
use std::fmt::{Display, Formatter};

/// A database as a list shows it. The edition, type and location are information for the reader,
/// and nothing opens or skips a database because of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseRow {
    pub id: DatabaseId,
    /// `None` for a database that is known by its ID alone, which is not a listed one.
    pub edition: Option<FirestoreDatabaseEdition>,
    pub database_type: Option<FirestoreDatabaseType>,
    pub location: Option<FirestoreLocationId>,
}

impl DatabaseRow {
    pub fn edition_name(&self) -> Option<String> {
        self.edition.map(|edition| EditionName(edition).to_string())
    }

    pub fn type_name(&self) -> Option<String> {
        self.database_type
            .map(|database_type| TypeName(database_type).to_string())
    }

    /// Orders rows by their IDs, which puts `(default)` first.
    fn compare_ids(&self, other: &Self) -> Ordering {
        self.id.as_str().cmp(other.id.as_str())
    }

    /// The location the database keeps its data in, such as `europe-west3` or `eur3`.
    pub fn location_name(&self) -> Option<&str> {
        self.location
            .as_ref()
            .map(|location| location.value().as_str())
    }
}

impl From<FirestoreListedDatabase> for DatabaseRow {
    fn from(listed: FirestoreListedDatabase) -> Self {
        Self {
            id: DatabaseId::from(listed.id),
            edition: Some(listed.edition),
            database_type: listed.database_type,
            location: listed.location_id,
        }
    }
}

impl From<DatabaseId> for DatabaseRow {
    fn from(id: DatabaseId) -> Self {
        Self {
            id,
            edition: None,
            database_type: None,
            location: None,
        }
    }
}

/// The databases of a project that fsq offers, in the order of their IDs, and the locations
/// Firestore could not list databases from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseListing {
    rows: Vec<DatabaseRow>,
    /// The databases in Datastore mode, which are not offered, kept for the one the browser is on:
    /// it stays in the list with the row Firestore listed for it.
    datastore_mode: Vec<DatabaseRow>,
    unreachable: Vec<String>,
}

impl DatabaseListing {
    /// Lists the databases of the project of `db`. Firestore answers for a client whose own
    /// database does not exist too, and refuses a caller that may not list them.
    pub async fn read(db: &FirestoreDb) -> FsqResult<Self> {
        Ok(db.list_databases().await?.into())
    }

    pub fn rows(&self) -> &[DatabaseRow] {
        &self.rows
    }

    /// The rows, and `kept` among them when they do not hold it: as the row Firestore listed for
    /// it when it is in Datastore mode, else as it is, since Firestore does not list a database in
    /// a location it could not reach.
    pub fn rows_including(&self, kept: Option<&DatabaseRow>) -> Vec<DatabaseRow> {
        let mut rows = self.rows.clone();
        if let Some(kept) = kept.filter(|kept| rows.iter().all(|row| row.id != kept.id)) {
            let listed = self.datastore_mode.iter().find(|row| row.id == kept.id);
            rows.push(listed.unwrap_or(kept).clone());
            rows.sort_by(DatabaseRow::compare_ids);
        }
        rows
    }

    /// The resource names of the locations whose databases are missing from the rows.
    pub fn unreachable(&self) -> &[String] {
        &self.unreachable
    }
}

/// Leaves out the databases in Datastore mode, the older kind of database, and no other: a type
/// this version of fsq has no name for, or none, still lists, so that a new kind of database
/// stays usable.
impl From<FirestoreDatabaseListing> for DatabaseListing {
    fn from(listing: FirestoreDatabaseListing) -> Self {
        let (datastore_mode, mut rows): (Vec<_>, Vec<_>) = listing
            .databases
            .into_iter()
            .map(DatabaseRow::from)
            .partition(|row| row.database_type == Some(FirestoreDatabaseType::DatastoreMode));
        rows.sort_by(DatabaseRow::compare_ids);
        Self {
            rows,
            datastore_mode,
            unreachable: listing.unreachable,
        }
    }
}

/// An edition as the prompt and the lists name it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EditionName(pub FirestoreDatabaseEdition);

impl Display for EditionName {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            FirestoreDatabaseEdition::Standard => f.write_str("standard"),
            FirestoreDatabaseEdition::Enterprise => f.write_str("enterprise"),
            FirestoreDatabaseEdition::Unknown(raw) => write!(f, "edition unknown (raw {raw})"),
            // The crate may add editions that this version of fsq has no name for.
            _ => f.write_str("edition unknown"),
        }
    }
}

/// A database type as the lists name it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TypeName(pub FirestoreDatabaseType);

impl Display for TypeName {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            FirestoreDatabaseType::FirestoreNative => f.write_str("native"),
            FirestoreDatabaseType::DatastoreMode => f.write_str("datastore"),
            FirestoreDatabaseType::Unknown(raw) => write!(f, "type unknown (raw {raw})"),
            // The crate may add types that this version of fsq has no name for.
            _ => f.write_str("type unknown"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use firestore::FirestoreDatabaseId;

    fn listed(
        id: &str,
        edition: FirestoreDatabaseEdition,
        database_type: Option<FirestoreDatabaseType>,
    ) -> FirestoreListedDatabase {
        FirestoreListedDatabase {
            id: FirestoreDatabaseId::new(id.to_string()),
            edition,
            database_type,
            location_id: Some(FirestoreLocationId::new("eur3".to_string())),
        }
    }

    fn ids(listing: &DatabaseListing) -> Vec<String> {
        listing
            .rows()
            .iter()
            .map(|row| row.id.to_string())
            .collect()
    }

    #[test]
    fn a_database_in_datastore_mode_is_left_out_and_every_other_type_is_listed() {
        let listing = DatabaseListing::from(FirestoreDatabaseListing {
            databases: vec![
                listed(
                    "orders",
                    FirestoreDatabaseEdition::Enterprise,
                    Some(FirestoreDatabaseType::FirestoreNative),
                ),
                listed(
                    "legacy",
                    FirestoreDatabaseEdition::Standard,
                    Some(FirestoreDatabaseType::DatastoreMode),
                ),
                listed("untyped", FirestoreDatabaseEdition::Standard, None),
                listed(
                    "future",
                    FirestoreDatabaseEdition::Unknown(7),
                    Some(FirestoreDatabaseType::Unknown(9)),
                ),
            ],
            unreachable: Vec::new(),
        });

        assert_eq!(ids(&listing), ["future", "orders", "untyped"]);
    }

    #[test]
    fn the_current_database_in_datastore_mode_keeps_the_row_firestore_listed_for_it() {
        let listing = DatabaseListing::from(FirestoreDatabaseListing {
            databases: vec![
                listed("orders", FirestoreDatabaseEdition::Standard, None),
                listed(
                    "legacy",
                    FirestoreDatabaseEdition::Enterprise,
                    Some(FirestoreDatabaseType::DatastoreMode),
                ),
            ],
            unreachable: Vec::new(),
        });

        let rows = listing.rows_including(Some(&DatabaseRow::from(DatabaseId::from("legacy"))));

        let legacy = rows.iter().find(|row| row.id == DatabaseId::from("legacy"));
        assert_eq!(
            legacy.map(|row| (row.edition, row.database_type, row.location_name())),
            Some((
                Some(FirestoreDatabaseEdition::Enterprise),
                Some(FirestoreDatabaseType::DatastoreMode),
                Some("eur3")
            ))
        );
        assert_eq!(ids(&listing), ["orders"]);
    }

    #[test]
    fn the_databases_come_in_the_order_of_their_ids_with_the_default_database_first() {
        let listing = DatabaseListing::from(FirestoreDatabaseListing {
            databases: vec![
                listed("orders", FirestoreDatabaseEdition::Standard, None),
                listed("(default)", FirestoreDatabaseEdition::Standard, None),
                listed("accounts", FirestoreDatabaseEdition::Standard, None),
            ],
            unreachable: Vec::new(),
        });

        assert_eq!(ids(&listing), ["(default)", "accounts", "orders"]);
    }

    #[test]
    fn the_unreachable_locations_stay_with_the_listing() {
        let listing = DatabaseListing::from(FirestoreDatabaseListing {
            databases: Vec::new(),
            unreachable: vec!["projects/latestbit/locations/europe-west1".to_string()],
        });

        assert_eq!(
            listing.unreachable(),
            ["projects/latestbit/locations/europe-west1"]
        );
    }
}
