#![cfg(feature = "matrix")]
#![allow(clippy::unwrap_used)]

use kuang::{db, matrix};

#[tokio::test]
async fn a_matrix_store_opens_beside_the_kuang_database() {
    let dir = tempfile::tempdir().unwrap();
    let pool = db::open(dir.path()).await.unwrap();

    matrix::probe(dir.path()).await.unwrap();

    assert!(dir.path().join("matrix-sdk-crypto.sqlite3").is_file());
    let users: i64 = sqlx::query_scalar("SELECT count(*) FROM oc_users").fetch_one(&pool).await.unwrap();
    assert_eq!(users, 0);
}
