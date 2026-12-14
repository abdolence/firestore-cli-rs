use crate::databases::EditionName;
use crate::errors::{is_failed_precondition, FsqError, FsqResult};
use firestore::errors::FirestoreError;
use firestore::{
    FirestoreDatabaseEdition, FirestoreDatabaseId, FirestoreDb, FirestoreDbOptions,
    FirestoreLiteralsSource, FirestorePipeline, FirestorePipelineSource, FirestoreResult,
    ValueStruct, FIREBASE_DEFAULT_DATABASE_ID,
};
use std::fmt::{Display, Formatter};
use tracing::debug;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectId(String);

impl From<&str> for ProjectId {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

impl Display for ProjectId {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseId(String);

impl DatabaseId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for DatabaseId {
    fn default() -> Self {
        Self(FIREBASE_DEFAULT_DATABASE_ID.to_string())
    }
}

impl From<&str> for DatabaseId {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

impl From<FirestoreDatabaseId> for DatabaseId {
    fn from(id: FirestoreDatabaseId) -> Self {
        Self(id.into_value())
    }
}

impl Display for DatabaseId {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug)]
pub enum EditionStatus {
    Known(FirestoreDatabaseEdition),
    Unreadable(FirestoreError),
}

impl EditionStatus {
    /// The edition Firestore reported. A database that does not exist cannot be connected to, and
    /// fails here; any other failure to read the edition, a missing permission for one, leaves it
    /// unreadable and the connection usable.
    fn of(outcome: FirestoreResult<FirestoreDatabaseEdition>) -> FsqResult<Self> {
        match outcome {
            Ok(edition) => Ok(Self::Known(edition)),
            Err(error @ FirestoreError::DataNotFoundError(_)) => Err(error.into()),
            Err(error) => Ok(Self::Unreadable(error)),
        }
    }
}

impl Display for EditionStatus {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Known(edition) => EditionName(*edition).fmt(f),
            Self::Unreadable(_) => f.write_str("edition unknown"),
        }
    }
}

/// What Firestore answered to a pipeline that reads nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipelineProbe {
    Accepted,
    /// Firestore refused to run pipelines on this database.
    Refused,
    /// The probe failed for another reason, such as the network or a permission, so it says
    /// nothing about pipelines.
    Failed,
}

impl PipelineProbe {
    /// Runs a pipeline over no rows, which reads nothing and bills no read units.
    pub async fn run(db: &FirestoreDb) -> Self {
        let pipeline = FirestorePipeline::new(FirestorePipelineSource::Literals(
            FirestoreLiteralsSource::new(vec![]),
        ));
        let outcome = db
            .fluent()
            .pipeline()
            .select()
            .from_pipeline(pipeline)
            .query()
            .await
            .map(drop);
        Self::of(outcome)
    }

    fn of(outcome: FirestoreResult<()>) -> Self {
        match outcome {
            Ok(()) => Self::Accepted,
            Err(error) if is_failed_precondition(&error) => Self::Refused,
            Err(error) => {
                debug!(%error, "The pipeline probe failed.");
                Self::Failed
            }
        }
    }
}

pub struct Connection {
    pub db: FirestoreDb,
    pub project: ProjectId,
    pub database: DatabaseId,
    pub edition: EditionStatus,
    pub pipelines: PipelineProbe,
}

pub enum Reached {
    Connected(Connection),
    Missing(MissingDatabase),
}

impl Reached {
    pub fn into_connection(self) -> FsqResult<Connection> {
        match self {
            Self::Connected(connection) => Ok(connection),
            Self::Missing(missing) => Err(missing.error),
        }
    }
}

/// A database that Firestore says does not exist. Its client still lists the databases of the
/// project, which the browser opens on to choose another.
pub struct MissingDatabase {
    pub db: FirestoreDb,
    pub project: ProjectId,
    pub database: DatabaseId,
    pub error: FsqError,
}

impl Connection {
    /// Connects to `database` of `project`, or of the project the firestore crate detects from the
    /// environment when none is given.
    pub async fn open(project: Option<ProjectId>, database: DatabaseId) -> FsqResult<Self> {
        Self::reach(project, database).await?.into_connection()
    }

    /// Connects as [`Self::open`] does, except that a database that does not exist is a result
    /// and no failure.
    pub async fn reach(project: Option<ProjectId>, database: DatabaseId) -> FsqResult<Reached> {
        let options = match project {
            Some(project) => FirestoreDbOptions::new(project.0),
            None => FirestoreDbOptions::for_default_project_id()
                .await
                .ok_or(FsqError::NoProject)?,
        }
        .with_database_id(database.as_str().to_string());
        let project = ProjectId(options.google_project_id.clone());
        let db = FirestoreDb::with_options(options).await?;
        let edition = match EditionStatus::of(db.read_database_edition().await) {
            Ok(edition) => edition,
            Err(error) => {
                return Ok(Reached::Missing(MissingDatabase {
                    db,
                    project,
                    database,
                    error,
                }))
            }
        };
        let pipelines = PipelineProbe::run(&db).await;
        Ok(Reached::Connected(Self {
            db,
            project,
            database,
            edition,
            pipelines,
        }))
    }

    /// A client of `database` of `project`, which asks Firestore nothing: a database that does not
    /// exist shows when it is first read.
    pub async fn client(project: &ProjectId, database: &DatabaseId) -> FsqResult<FirestoreDb> {
        let options = FirestoreDbOptions::new(project.0.clone())
            .with_database_id(database.as_str().to_string());
        Ok(FirestoreDb::with_options(options).await?)
    }

    pub fn label(&self) -> String {
        format!("{}/{} ({})", self.project, self.database, self.edition)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use firestore::gcloud_sdk::tonic::{Code, Status};

    #[test]
    fn a_database_that_does_not_exist_is_no_connection_and_an_unreadable_edition_is_one() {
        let answered = |code: Code| Err(FirestoreError::from(Status::new(code, "answer")));

        assert!(matches!(
            EditionStatus::of(answered(Code::NotFound)),
            Err(FsqError::Firestore(FirestoreError::DataNotFoundError(_)))
        ));
        assert!(matches!(
            EditionStatus::of(answered(Code::PermissionDenied)),
            Ok(EditionStatus::Unreadable(_))
        ));
        assert!(matches!(
            EditionStatus::of(Ok(FirestoreDatabaseEdition::Standard)),
            Ok(EditionStatus::Known(FirestoreDatabaseEdition::Standard))
        ));
    }

    #[test]
    fn a_refused_pipeline_probe_is_the_edition_refusal_and_no_other_failure() {
        let answered = |code: Code| Err(FirestoreError::from(Status::new(code, "answer")));

        assert_eq!(PipelineProbe::of(Ok(())), PipelineProbe::Accepted);
        assert_eq!(
            PipelineProbe::of(answered(Code::FailedPrecondition)),
            PipelineProbe::Refused
        );
        assert_eq!(
            PipelineProbe::of(answered(Code::PermissionDenied)),
            PipelineProbe::Failed
        );
        assert_eq!(
            PipelineProbe::of(answered(Code::Unavailable)),
            PipelineProbe::Failed
        );
    }

    #[cfg(feature = "ci-live")]
    #[tokio::test]
    async fn a_database_that_does_not_exist_is_missing_and_its_client_lists_the_databases() {
        use crate::databases::DatabaseListing;

        let project = std::env::var("GCP_PROJECT").expect("GCP_PROJECT");
        let existing =
            std::env::var("GCP_ENTERPRISE_DATABASE_ID").expect("GCP_ENTERPRISE_DATABASE_ID");

        let reached = Connection::reach(
            Some(ProjectId::from(project.as_str())),
            DatabaseId::from("fsq-live-no-such-database"),
        )
        .await
        .expect("a client");

        let Reached::Missing(missing) = reached else {
            panic!("a database that does not exist connected")
        };
        let listing = DatabaseListing::read(&missing.db)
            .await
            .expect("the databases of the project");
        assert!(listing
            .rows()
            .iter()
            .any(|row| row.id == DatabaseId::from(existing.as_str())));
    }
}
