// SELECT name, owner, location, photo, thumbnail FROM restaurants
// WHERE open = @open AND embedding = @embedding AND address = @address AND closed = @closed
use firestore::*;
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
struct RestaurantsRow {
    name: String,
    owner: FirestoreReference,
    location: FirestoreLatLng,
    #[serde(with = "serde_bytes")]
    photo: Vec<u8>,
    #[serde(default, with = "serde_bytes")]
    thumbnail: Option<Vec<u8>>,
}

async fn query_restaurants(
    db: &FirestoreDb,
    address: &serde_json::Value,
    closed: &serde_json::Value,
    embedding: &FirestoreVector,
    open: bool,
) -> FirestoreResult<Vec<RestaurantsRow>> {
    db.fluent()
        .pipeline()
        .select()
        .from("restaurants")
        .filter(|q| {
            q
                .for_all([
                    q.field("open").equal(open),
                    q.field("embedding").equal(embedding),
                    q.field("address").equal(address),
                    q.field("closed").equal(closed),
                ])
        })
        .fields(|e| [
            e.field("name"),
            e.field("owner"),
            e.field("location"),
            e.field("photo"),
            e.field("thumbnail"),
        ])
        .obj::<RestaurantsRow>()
        .query()
        .await
}
