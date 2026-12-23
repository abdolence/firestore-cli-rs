// SELECT title, awards.hugo, awards.nebula, awards.hugo AS won_hugo,
// pages AS `shelf.pages`, `series-info`.volume, `my.field`, pages AS ```my-field```, `unit-price`, `in\out`
// FROM `pipeline-books`
use firestore::*;
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
struct PipelineBooksRow {
    title: String,
    awards: serde_json::Value,
    won_hugo: Option<bool>,
    shelf: serde_json::Value,
    #[serde(rename = "series-info")]
    series_info: serde_json::Value,
    #[serde(rename = "my.field")]
    my_field: Option<String>,
    #[serde(rename = "my-field")]
    my_field_2: i64,
    #[serde(rename = "unit-price")]
    unit_price: Option<f64>,
    #[serde(rename = "in\\out")]
    in_out: Option<i64>,
}

async fn query_pipeline_books(
    db: &FirestoreDb,
) -> FirestoreResult<Vec<PipelineBooksRow>> {
    db.fluent()
        .pipeline()
        .select()
        .from("pipeline-books")
        .fields(|e| [
            FirestoreSelection::from(e.field("title")),
            FirestoreSelection::from(e.field("awards.hugo")),
            FirestoreSelection::from(e.field("awards.nebula")),
            e.field("awards.hugo").alias("won_hugo"),
            e.field("pages").alias("shelf.pages"),
            FirestoreSelection::from(e.field("`series-info`.volume")),
            FirestoreSelection::from(e.field("`my.field`")),
            e.field("pages").alias("`my-field`"),
            FirestoreSelection::from(e.field("`unit-price`")),
            FirestoreSelection::from(e.field("`in\\\\out`")),
        ])
        .obj::<PipelineBooksRow>()
        .query()
        .await
}
