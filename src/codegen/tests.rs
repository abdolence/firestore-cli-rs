use super::*;
use crate::errors::UnshownConstruct;
use firestore::errors::FirestoreError;
use firestore::{
    firestore_document_from_serializable, FirestoreGeoPoint, FirestoreLatLng, FirestoreReference,
    FirestoreResult, FirestoreTimestamp,
};
use serde::Serialize;
use serde_json::json;

// Each snapshot is a module as well, so that a snippet which stops compiling fails the build.
// prettyplease, not rustfmt, formats them.
#[allow(dead_code)] // compiled to prove the snippet builds, never called
#[rustfmt::skip]
mod book_roll;

#[allow(dead_code)] // compiled to prove the snippet builds, never called
#[rustfmt::skip]
mod book_sample;

#[allow(dead_code)] // compiled to prove the snippet builds, never called
#[rustfmt::skip]
mod books;

#[allow(dead_code)] // compiled to prove the snippet builds, never called
#[rustfmt::skip]
mod genre_ratings;

// Included rather than declared as a module of its own, so that a test beside the snapshot can
// name its private row struct.
#[allow(dead_code)] // the function is compiled to prove the snippet builds, never called
mod nested_columns {
    include!("tests/nested_columns.rs");

    #[test]
    fn the_row_struct_reads_a_row_as_firestore_returns_it() -> FirestoreResult<()> {
        let row: PipelineBooksRow = firestore_document_to_serializable(&super::nested_rows()?[0])?;

        assert_eq!(row.title, "The Hitchhiker's Guide to the Galaxy");
        assert_eq!(
            row.awards,
            serde_json::json!({ "hugo": true, "nebula": false })
        );
        assert_eq!(row.won_hugo, Some(true));
        assert_eq!(row.shelf, serde_json::json!({ "pages": 224 }));
        assert_eq!(row.series_info, serde_json::json!({ "volume": 1 }));
        assert_eq!(row.my_field.as_deref(), Some("dot"));
        assert_eq!(row.my_field_2, 224);
        assert_eq!(row.unit_price, Some(9.5));
        assert_eq!(row.in_out, Some(1));
        Ok(())
    }
}

#[allow(dead_code)] // compiled to prove the snippet builds, never called
#[rustfmt::skip]
mod restaurant_distance;

#[allow(dead_code)] // compiled to prove the snippet builds, never called
#[rustfmt::skip]
mod restaurant_media;

#[allow(dead_code)] // compiled to prove the snippet builds, never called
#[rustfmt::skip]
mod restaurant_search;

#[allow(dead_code)] // compiled to prove the snippet builds, never called
#[rustfmt::skip]
mod review_documents;

#[allow(dead_code)] // compiled to prove the snippet builds, never called
#[rustfmt::skip]
mod review_restaurants;

#[allow(dead_code)] // compiled to prove the snippet builds, never called
#[rustfmt::skip]
mod year_books;

pub(crate) fn binding(argument: &str) -> ParameterBinding {
    argument.parse().expect(argument)
}

fn snippet(sql: &str, parameters: &[&str], sample: &[FirestoreDocument]) -> FsqResult<String> {
    CodegenOptions {
        parameters: parameters
            .iter()
            .map(|argument| binding(argument))
            .collect(),
        sample: SampleSize::CODEGEN_DEFAULT,
        offline: false,
    }
    .fluent_rust(sql, sample)
}

fn documents<T: Serialize>(rows: &[T]) -> FirestoreResult<Vec<FirestoreDocument>> {
    rows.iter()
        .map(|row| firestore_document_from_serializable("", row))
        .collect()
}

fn refusal(sql: &str, parameters: &[&str]) -> FsqError {
    snippet(sql, parameters, &[]).expect_err(sql)
}

#[test]
fn a_parameter_value_is_a_json_literal_that_keeps_its_type() {
    assert_eq!(binding("n=4").value, json!(4));
    assert_eq!(binding("min=4.0").value, json!(4.0));
    assert_eq!(binding("genre=\"sci fi\"").value, json!("sci fi"));
    assert_eq!(binding("subtitle=null").value, json!(null));
    assert_eq!(binding("min = 4.0").name, "min");
}

#[test]
fn a_parameter_needs_a_name_and_a_json_value() {
    let problem = |argument: &str| match argument.parse::<ParameterBinding>() {
        Err(FsqError::InvalidParameter(InvalidParameter { problem, .. })) => problem,
        other => panic!("{other:?}"),
    };

    assert!(matches!(problem("min"), ParameterProblem::MissingValue));
    assert!(matches!(problem("=4"), ParameterProblem::EmptyName));
    assert!(matches!(
        problem("genre=Dystopian"),
        ParameterProblem::NotJson(_)
    ));
}

const BOOKS: &str = "SELECT title, author, rating, publishedAt, tags, edition FROM books
WHERE genre = @genre AND rating >= @min_rating ORDER BY rating DESC LIMIT 20";

#[derive(Serialize)]
struct SampledBook {
    title: &'static str,
    author: Option<&'static str>,
    rating: serde_json::Value,
    #[serde(rename = "publishedAt")]
    published_at: FirestoreTimestamp,
    tags: Vec<&'static str>,
    edition: serde_json::Value,
}

#[test]
fn a_select_with_parameters_is_typed_from_its_sample() -> FsqResult<()> {
    let published_at = FirestoreTimestamp::now();
    let sample = documents(&[
        SampledBook {
            title: "1984",
            author: Some("George Orwell"),
            rating: json!(4.5),
            published_at,
            tags: vec!["classic"],
            edition: json!(2),
        },
        SampledBook {
            title: "We",
            author: None,
            rating: json!(4),
            published_at,
            tags: vec![],
            edition: json!("first"),
        },
    ])?;

    let snippet = snippet(BOOKS, &["genre=\"Dystopian\"", "min_rating=4.0"], &sample)?;

    assert_eq!(snippet, include_str!("tests/books.rs"));
    Ok(())
}

const GENRE_RATINGS: &str = "SELECT genre, COUNT(*) AS books, AVG(rating) AS mean_rating,
MIN(rating) AS lowest, MAX(rating) AS highest, SUM(pages) AS pages, COUNT(DISTINCT author) AS authors
FROM books WHERE stock > 0 GROUP BY genre ORDER BY books DESC";

#[test]
fn a_group_by_shows_its_accumulators() -> FsqResult<()> {
    let sample = documents(&[json!({
        "genre": "Dystopian",
        "books": 3,
        "mean_rating": 4.5,
        "lowest": 4.0,
        "highest": 5.0,
        "pages": 900,
        "authors": 2,
    })])?;

    let snippet = snippet(GENRE_RATINGS, &[], &sample)?;

    assert_eq!(snippet, include_str!("tests/genre_ratings.rs"));
    Ok(())
}

#[test]
fn a_distinct_select_of_a_collection_group_reads_every_collection_of_the_name() -> FsqResult<()> {
    let sample = documents(&[json!({ "restaurant": "restaurants/r1" })])?;

    let snippet = snippet(
        "SELECT DISTINCT restaurant FROM collection_group('reviews') WHERE rating >= 4",
        &[],
        &sample,
    )?;

    assert_eq!(snippet, include_str!("tests/review_restaurants.rs"));
    Ok(())
}

#[test]
fn a_text_search_is_part_of_the_source() -> FsqResult<()> {
    let sample = documents(&[
        json!({ "name": "Waffle House", "cuisine": "diner", "relevance": 1.5 }),
        json!({ "name": "Stack", "relevance": 0.5 }),
    ])?;

    let snippet = snippet(
        "SELECT name, cuisine, score() AS relevance FROM restaurants
WHERE document_matches('waffles -bacon') ORDER BY score() DESC LIMIT 10",
        &[],
        &sample,
    )?;

    assert_eq!(snippet, include_str!("tests/restaurant_search.rs"));
    Ok(())
}

#[test]
fn a_geo_search_is_part_of_the_source() -> FsqResult<()> {
    let sample = documents(&[json!({ "name": "Waffle House" })])?;

    let snippet = snippet(
        "SELECT name FROM restaurants
WHERE geo_distance(location, geo_point(38.989177, -107.065076)) <= 1000
ORDER BY geo_distance(location, geo_point(38.989177, -107.065076))",
        &[],
        &sample,
    )?;

    assert_eq!(snippet, include_str!("tests/restaurant_distance.rs"));
    Ok(())
}

#[test]
fn names_that_rust_cannot_use_are_made_valid() -> FsqResult<()> {
    let snippet = snippet(
        "SELECT gen, title FROM `2024-books` WHERE genre = @q AND rating > @e",
        &["q=\"Dystopian\"", "e=3"],
        &[],
    )?;

    assert_eq!(snippet, include_str!("tests/year_books.rs"));
    Ok(())
}

#[test]
fn a_function_without_arguments_is_written_raw_with_a_typed_list() -> FsqResult<()> {
    let snippet = snippet("SELECT rand() AS roll FROM books", &[], &[])?;

    assert_eq!(snippet, include_str!("tests/book_roll.rs"));
    Ok(())
}

#[test]
fn a_tablesample_is_written_as_a_sample_stage() -> FsqResult<()> {
    let snippet = snippet(
        "SELECT title FROM books TABLESAMPLE BERNOULLI (25 PERCENT) WHERE rating > 4",
        &[],
        &[],
    )?;

    assert_eq!(snippet, include_str!("tests/book_sample.rs"));
    Ok(())
}

const NESTED_COLUMNS: &str = r"SELECT title, awards.hugo, awards.nebula, awards.hugo AS won_hugo,
pages AS `shelf.pages`, `series-info`.volume, `my.field`, pages AS ```my-field```, `unit-price`, `in\out`
FROM `pipeline-books`";

// Rows as Firestore returns them for `NESTED_COLUMNS`: a dot in a field path, outside its
// backticks, nests the value in a map, which is there and empty in a row whose document has no such
// field.
fn nested_rows() -> FirestoreResult<Vec<FirestoreDocument>> {
    documents(&[
        json!({
            "title": "The Hitchhiker's Guide to the Galaxy",
            "awards": { "hugo": true, "nebula": false },
            "won_hugo": true,
            "shelf": { "pages": 224 },
            "series-info": { "volume": 1 },
            "my.field": "dot",
            "my-field": 224,
            "unit-price": 9.5,
            "in\\out": 1,
        }),
        json!({
            "title": "Untitled draft",
            "awards": {},
            "shelf": { "pages": 12 },
            "series-info": {},
            "my-field": 12,
        }),
    ])
}

#[test]
fn dotted_and_quoted_columns_are_fields_of_the_names_firestore_returns() -> FsqResult<()> {
    let snippet = snippet(NESTED_COLUMNS, &[], &nested_rows()?)?;

    assert_eq!(snippet, include_str!("tests/nested_columns.rs"));
    Ok(())
}

// Firestore refuses to run a parent selected beside its child, and its code is still generated
// offline.
#[test]
fn a_parent_and_its_child_share_one_field_without_a_sample() -> FsqResult<()> {
    let snippet = snippet(
        "SELECT awards, awards.hugo, `series-info`.volume FROM `pipeline-books`",
        &[],
        &[],
    )?;

    let row_struct = r#"struct PipelineBooksRow {
    awards: Option<serde_json::Value>,
    #[serde(rename = "series-info")]
    series_info: Option<serde_json::Value>,
}
"#;
    assert!(snippet.contains(row_struct), "{snippet}");
    Ok(())
}

#[derive(Serialize)]
struct SampledRestaurant {
    name: &'static str,
    owner: FirestoreReference,
    location: FirestoreLatLng,
    photo: serde_bytes::ByteBuf,
    thumbnail: Option<serde_bytes::ByteBuf>,
}

#[test]
fn fields_keep_the_types_json_cannot_carry_and_arguments_take_the_type_of_their_json(
) -> FsqResult<()> {
    let restaurant = |name, thumbnail| SampledRestaurant {
        name,
        owner: FirestoreReference("projects/p/databases/(default)/documents/owners/o1".into()),
        location: FirestoreLatLng(FirestoreGeoPoint {
            latitude: 38.98,
            longitude: -107.06,
        }),
        photo: serde_bytes::ByteBuf::from(vec![1, 2, 3]),
        thumbnail,
    };
    let sample = documents(&[
        restaurant("Waffle House", None),
        restaurant("Stack", Some(serde_bytes::ByteBuf::from(vec![4, 5]))),
    ])?;

    let snippet = snippet(
        "SELECT name, owner, location, photo, thumbnail FROM restaurants
WHERE open = @open AND embedding = @embedding AND address = @address AND closed = @closed",
        &[
            "open=true",
            r#"embedding={"__type__":"__vector__","value":[0.5,1.5]}"#,
            r#"address={"city":"Crested Butte"}"#,
            "closed=null",
        ],
        &sample,
    )?;

    assert_eq!(snippet, include_str!("tests/restaurant_media.rs"));
    Ok(())
}

#[test]
fn a_nested_collection_is_read_through_its_parent_document() -> FsqResult<()> {
    let snippet = snippet(
        "SELECT * FROM `restaurants/r1/reviews` WHERE __name__ = 'v1' OR rating IS NULL",
        &[],
        &[],
    )?;

    assert_eq!(snippet, include_str!("tests/review_documents.rs"));
    Ok(())
}

#[test]
fn a_select_with_a_construct_the_code_cannot_show_names_it() {
    use UnshownConstruct::*;
    let refused = |sql: &str| match refusal(sql, &[]) {
        FsqError::CodegenNotShown(construct) => construct,
        other => panic!("{sql}: {other:?}"),
    };

    assert!(matches!(
        refused("SELECT title AS name FROM books UNION ALL SELECT name FROM restaurants"),
        Union
    ));
    assert!(matches!(
        refused("SELECT * EXCEPT (title) FROM books"),
        ExceptColumns
    ));
    assert!(matches!(
        refused("SELECT *, rating + 1 AS next FROM books"),
        ColumnBesideStar
    ));
    assert!(matches!(
        refused("SELECT tag FROM books, UNNEST(tags) AS tag"),
        Unnest
    ));
    assert!(matches!(
        refused("SELECT b.title, a.name FROM books b JOIN authors a ON a.__name__ = b.author"),
        Join
    ));
    assert!(matches!(
        refused("SELECT title FROM books WHERE author IN (SELECT name FROM authors)"),
        Subquery
    ));
    assert!(matches!(
        refused("SELECT title FROM documents('books/a', 'books/b')"),
        DocumentsSource
    ));
    assert!(matches!(
        refused("SELECT title FROM database()"),
        DatabaseSource
    ));
}

#[test]
fn a_statement_that_is_not_a_select_is_refused() {
    let statements: [(&str, &[&str]); 4] = [
        (
            "INSERT INTO books (title) VALUES (@title)",
            &["title=\"We\""],
        ),
        (
            "DELETE FROM books WHERE genre = @genre",
            &["genre=\"Dystopian\""],
        ),
        ("EXPLAIN SELECT title FROM books", &[]),
        ("SHOW COLLECTIONS", &[]),
    ];

    for (sql, parameters) in statements {
        let error = refusal(sql, parameters);
        assert!(
            matches!(error, FsqError::CodegenNeedsSelect),
            "{sql}: {error:?}"
        );
    }
}

#[test]
fn a_parameter_whose_value_the_translation_reads_is_refused() {
    let refusals = [
        ("SELECT title FROM books LIMIT @n", "n=10", "@n"),
        (
            "SELECT title FROM books TABLESAMPLE BERNOULLI (@p PERCENT)",
            "p=5",
            "@p",
        ),
        (
            "SELECT title FROM books WHERE __name__ = @id",
            "id=\"b1\"",
            "@id",
        ),
        (
            "SELECT name FROM restaurants WHERE document_matches(@q)",
            "q=\"waffles\"",
            "@q",
        ),
    ];

    for (sql, parameter, field) in refusals {
        match refusal(sql, &[parameter]) {
            FsqError::Firestore(FirestoreError::InvalidParametersError(error)) => {
                assert_eq!(error.public.field, field, "{sql}")
            }
            other => panic!("{sql}: {other:?}"),
        }
    }
}
