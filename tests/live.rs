#![cfg(feature = "ci-live")]

use serde_json::Value;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How long after its stamp the index of a killed run is deleted by the next one.
const STALE_AFTER: Duration = Duration::from_secs(60 * 60);

struct Run {
    succeeded: bool,
    stdout: String,
    stderr: String,
}

fn fsq(arguments: &[&str], stdin: &str) -> Run {
    let mut child = Command::new(env!("CARGO_BIN_EXE_fsq"))
        .args([
            "-p",
            &std::env::var("GCP_PROJECT").expect("GCP_PROJECT"),
            "-d",
            &std::env::var("GCP_ENTERPRISE_DATABASE_ID").expect("GCP_ENTERPRISE_DATABASE_ID"),
        ])
        .args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("fsq starts");
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(stdin.as_bytes())
        .expect("stdin is written");
    let output = child.wait_with_output().expect("fsq finishes");
    Run {
        succeeded: output.status.success(),
        stdout: String::from_utf8(output.stdout).expect("UTF-8 output"),
        stderr: String::from_utf8(output.stderr).expect("UTF-8 output"),
    }
}

fn nanos_since_epoch() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("a time after the epoch")
        .as_nanos()
}

fn unique_name(prefix: &str) -> String {
    format!("{prefix}-{}", nanos_since_epoch())
}

/// Deletes the indexes of `fsq-live-` groups whose stamp is older than `STALE_AFTER`. A killed
/// run leaves its indexes behind, and they count toward the database's limit of 200.
fn delete_stale_indexes() {
    let cutoff = nanos_since_epoch() - STALE_AFTER.as_nanos();
    let listing = fsq(&["--format", "jsonl", "index", "list"], "");
    assert!(listing.succeeded, "{}", listing.stderr);
    for row in listing
        .stdout
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("a JSON line"))
    {
        let stamp = row["collection_group"].as_str().and_then(|group| {
            group
                .strip_prefix("fsq-live-")?
                .rsplit_once('-')?
                .1
                .parse::<u128>()
                .ok()
        });
        if let (Some(id), Some(stamp)) = (row["id"].as_str(), stamp) {
            if stamp < cutoff {
                fsq(&["index", "delete", id, "--if-exists"], "");
            }
        }
    }
}

/// Deletes the documents of the collections it names when the test ends, even when it fails.
struct Collections(Vec<String>);

impl Drop for Collections {
    fn drop(&mut self) {
        for collection in &self.0 {
            fsq(
                &[
                    "sql",
                    "-e",
                    &format!("DELETE FROM `{collection}` WHERE TRUE"),
                ],
                "",
            );
        }
    }
}

fn exported_names(collection: &str, recursive: bool) -> Vec<String> {
    let mut arguments = vec!["export", collection];
    if recursive {
        arguments.push("--recursive");
    }
    let run = fsq(&arguments, "");
    assert!(run.succeeded, "{}", run.stderr);
    let mut names: Vec<String> = run
        .stdout
        .lines()
        .map(|line| {
            let document: Value = serde_json::from_str(line).expect("a JSON line");
            document["__name__"].as_str().expect("a name").to_string()
        })
        .collect();
    names.sort();
    names
}

#[test]
fn recursive_export_reaches_the_subcollections_of_a_missing_document() {
    let root = unique_name("fsq-live-tree");
    let _cleanup = Collections(vec![format!("{root}/x/b"), root.clone()]);
    let lines = format!(
        "{{\"__name__\":\"{root}/w\",\"title\":\"w\"}}\n{{\"__name__\":\"{root}/x/b/y\",\"title\":\"y\"}}\n"
    );
    assert!(fsq(&["import", "-"], &lines).succeeded);

    assert_eq!(exported_names(&root, false), [format!("{root}/w")]);
    assert_eq!(
        exported_names(&root, true),
        [format!("{root}/w"), format!("{root}/x/b/y")]
    );
}

/// `root` with a document `w`, and under a document `x` that is never written a collection `b`
/// with a document `y` that has a collection `c`.
fn tree_with_a_missing_parent(root: &str) -> Collections {
    let cleanup = Collections(vec![
        format!("{root}/x/b/y/c"),
        format!("{root}/x/b"),
        root.to_string(),
    ]);
    let lines = format!(
        "{{\"__name__\":\"{root}/w\",\"n\":1}}\n{{\"__name__\":\"{root}/x/b/y\",\"n\":2}}\n\
         {{\"__name__\":\"{root}/x/b/y/c/z\",\"n\":3}}\n"
    );
    assert!(fsq(&["import", "-"], &lines).succeeded);
    cleanup
}

/// The path and `seen_under` of every collection `\l --recursive` lists under `root`.
fn listed_tree(root: &str, options: &str) -> Vec<(String, Option<String>)> {
    let run = fsq(
        &["--format", "jsonl"],
        &format!("\\l --recursive {options}\n"),
    );
    assert!(run.succeeded, "{}", run.stderr);
    run.stdout
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("a JSON line"))
        .filter(|row| {
            row["path"]
                .as_str()
                .is_some_and(|path| path.starts_with(root))
        })
        .map(|row| {
            (
                row["path"].as_str().expect("a path").to_string(),
                row["seen_under"].as_str().map(str::to_string),
            )
        })
        .collect()
}

#[test]
fn recursive_listing_walks_down_through_a_missing_document() {
    let root = unique_name("fsq-live-listing");
    let _cleanup = tree_with_a_missing_parent(&root);

    assert_eq!(
        listed_tree(&root, "--depth 3 --sample 2"),
        [
            (root.clone(), None),
            (
                format!("{root}/*/b"),
                Some(format!("1 of 2 sampled {root}"))
            ),
            (
                format!("{root}/*/b/*/c"),
                Some("1 of 1 sampled b".to_string())
            ),
        ]
    );
    assert_eq!(listed_tree(&root, "--depth 2 --sample 2").len(), 2);
}

#[test]
fn recursive_listing_walks_no_more_documents_than_the_sample() {
    let root = unique_name("fsq-live-listing-sample");
    let _cleanup = tree_with_a_missing_parent(&root);

    assert_eq!(listed_tree(&root, "--depth 3 --sample 1"), [(root, None)]);
}

fn lines_naming_d1_three_times(root: &str) -> String {
    format!(
        "{{\"__name__\":\"{root}/d1\",\"n\":1}}\n{{\"__name__\":\"{root}/d1\",\"n\":2}}\n\
         {{\"__name__\":\"{root}/d1\",\"n\":3}}\n{{\"__name__\":\"{root}/d2\",\"n\":4}}\n"
    )
}

#[test]
fn import_counts_a_repeated_document_by_its_conflict_policy() {
    let roots = [
        unique_name("fsq-live-stops"),
        unique_name("fsq-live-goes-on"),
        unique_name("fsq-live-replaces"),
        unique_name("fsq-live-skips"),
    ];
    let _cleanup = Collections(roots.to_vec());

    let stops = fsq(
        &["import", "-", "--on-conflict", "fail"],
        &lines_naming_d1_three_times(&roots[0]),
    );
    assert!(!stops.succeeded);
    assert!(
        stops
            .stderr
            .contains("1 document written, 0 skipped, 1 failed"),
        "{}",
        stops.stderr
    );

    let goes_on = fsq(
        &["import", "-", "--on-conflict", "fail", "--keep-going"],
        &lines_naming_d1_three_times(&roots[1]),
    );
    assert!(!goes_on.succeeded);
    assert!(
        goes_on
            .stderr
            .contains("2 documents written, 0 skipped, 2 failed"),
        "{}",
        goes_on.stderr
    );
    assert_eq!(
        exported_names(&roots[1], false),
        [format!("{}/d1", roots[1]), format!("{}/d2", roots[1])]
    );

    let replaces = fsq(&["import", "-"], &lines_naming_d1_three_times(&roots[2]));
    assert!(replaces.succeeded, "{}", replaces.stderr);
    assert!(
        replaces
            .stderr
            .contains("4 documents written, 0 skipped, 0 failed"),
        "{}",
        replaces.stderr
    );

    let skips = fsq(
        &["import", "-", "--on-conflict", "skip"],
        &lines_naming_d1_three_times(&roots[3]),
    );
    assert!(skips.succeeded, "{}", skips.stderr);
    assert!(
        skips
            .stderr
            .contains("2 documents written, 2 skipped, 0 failed"),
        "{}",
        skips.stderr
    );
    assert_eq!(
        exported_names(&roots[3], false),
        [format!("{}/d1", roots[3]), format!("{}/d2", roots[3])]
    );
}

#[test]
fn import_without_keep_going_names_every_document_of_the_request_that_failed() {
    let root = unique_name("fsq-live-names-failures");
    let _cleanup = Collections(vec![root.clone()]);
    let lines: String = (1..=4)
        .map(|number| format!("{{\"__name__\":\"{root}/d{number}\",\"n\":{number}}}\n"))
        .collect();
    assert!(fsq(&["import", "-"], &lines).succeeded);

    let again = fsq(&["import", "-", "--on-conflict", "fail"], &lines);

    assert!(!again.succeeded);
    for number in 1..=4 {
        assert!(
            again.stderr.contains(&format!("{root}/d{number}")),
            "{}",
            again.stderr
        );
    }
}

#[test]
fn x_full_shows_every_field_of_a_row_and_a_script_gets_no_hint() {
    let collection = unique_name("fsq-live-detail");
    let _cleanup = Collections(vec![collection.clone()]);
    let document = format!(
        "{{\"__name__\":\"{collection}/dune\",\"title\":\"Dune\",\
         \"address\":{{\"city\":\"London\",\"zip\":\"N1 9GU\"}},\"tags\":[\"sf\",\"classic\"]}}\n"
    );
    assert!(fsq(&["import", "-"], &document).succeeded);
    let select = format!("SELECT * FROM `{collection}`;\n");

    let table = fsq(&[], &select);
    assert!(table.succeeded, "{}", table.stderr);
    assert!(table.stdout.contains("{city, zip}"));
    assert!(!table.stdout.contains("\\x full") && !table.stderr.contains("\\x full"));

    for script in [
        format!("\\x full\n{select}"),
        format!("{select}\\x full 1\n"),
    ] {
        let detail = fsq(&[], &script);
        assert!(detail.succeeded, "{}", detail.stderr);
        for path in ["address.city", "tags[1]", "__update_time__"] {
            assert!(detail.stdout.contains(path), "{path}:\n{}", detail.stdout);
        }
    }

    let beyond = fsq(&[], &format!("{select}\\x full 2\n"));
    assert!(!beyond.succeeded);
}

#[test]
fn a_failed_statement_of_a_script_is_named() {
    let run = fsq(
        &["sql", "-e", "SHOW COLLECTIONS; SELECT marker_field FROM"],
        "",
    );

    assert!(!run.succeeded);
    assert!(run.stderr.contains("marker_field"), "{}", run.stderr);
}

// The `index_rights_` prefix keeps a test out of CI, whose account has no Firestore index rights.
#[test]
fn index_rights_sync_declares_the_indexes_of_every_group_of_the_file() {
    delete_stale_indexes();
    let groups = [unique_name("fsq-live-sync"), unique_name("fsq-live-sync")];
    let file: PathBuf = std::env::temp_dir().join(format!("{}.json", groups[0]));
    let indexes: Vec<Value> = groups
        .iter()
        .map(|group| {
            serde_json::json!({
                "collectionGroup": group,
                "queryScope": "COLLECTION",
                "fields": [
                    { "fieldPath": "a", "order": "ASCENDING" },
                    { "fieldPath": "b", "order": "DESCENDING" }
                ]
            })
        })
        .collect();
    std::fs::write(
        &file,
        serde_json::json!({ "indexes": indexes, "fieldOverrides": [] }).to_string(),
    )
    .expect("the file is written");
    let path = file.to_str().expect("a UTF-8 path");

    let run = fsq(
        &["--format", "jsonl", "--no-wait", "index", "sync", path],
        "",
    );

    for group in &groups {
        fsq(
            &["index", "delete", group, "a:asc", "b:desc", "--if-exists"],
            "",
        );
    }
    std::fs::remove_file(&file).expect("the file is removed");
    assert!(run.succeeded, "{}", run.stderr);
    let created: Vec<String> = run
        .stdout
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("a JSON line"))
        .filter(|row| row["action"] == "create")
        .map(|row| {
            row["collection_group"]
                .as_str()
                .expect("a group")
                .to_string()
        })
        .collect();
    let mut expected = groups.to_vec();
    expected.sort();
    assert_eq!(created, expected);
}

#[test]
fn c_without_a_database_lists_the_databases_and_marks_the_current_one() {
    let current = std::env::var("GCP_ENTERPRISE_DATABASE_ID").expect("GCP_ENTERPRISE_DATABASE_ID");

    let run = fsq(&["--format", "jsonl"], "\\c\n");

    assert!(run.succeeded, "{}", run.stderr);
    let rows: Vec<Value> = run
        .stdout
        .lines()
        .map(|line| serde_json::from_str(line).expect("a JSON line"))
        .collect();
    let marked: Vec<&Value> = rows.iter().filter(|row| row["current"] == true).collect();
    assert_eq!(marked.len(), 1, "{rows:?}");
    assert_eq!(marked[0]["database"], current.as_str());
    assert_eq!(marked[0]["edition"], "enterprise");
    assert!(marked[0]["location"].is_string(), "{:?}", marked[0]);
    assert!(
        rows.iter().all(|row| row["type"] != "datastore"),
        "{rows:?}"
    );
}
