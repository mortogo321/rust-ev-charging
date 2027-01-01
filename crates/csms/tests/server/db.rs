//! How the server prepares its database.

use csms::db;
use sqlx::PgPool;

#[sqlx::test(migrations = false)]
async fn only_migrations_may_take_their_time(db: PgPool) {
    sqlx::raw_sql(
        "CREATE TABLE limits (statement_timeout text, lock_timeout text);
        CREATE FUNCTION note_limits() RETURNS event_trigger LANGUAGE plpgsql AS $$ BEGIN
            INSERT INTO limits
            VALUES (current_setting('statement_timeout'), current_setting('lock_timeout'));
        END $$;
        CREATE EVENT TRIGGER note_limits ON ddl_command_end EXECUTE FUNCTION note_limits();",
    )
    .execute(&db)
    .await
    .unwrap();

    let options = db.connect_options();
    // Nodes that start at the same time do not get in each other's way.
    tokio::try_join!(db::migrate(&options), db::migrate(&options)).unwrap();
    let limits: Vec<(String, String)> = sqlx::query_as("SELECT DISTINCT * FROM limits")
        .fetch_all(&db)
        .await
        .unwrap();
    assert_eq!(limits, [("0".into(), "0".into())]);

    let pool = db::connect((*options).clone(), 1).await.unwrap();
    let timeout: String = sqlx::query_scalar("SHOW statement_timeout")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(timeout, "10s");
    pool.close().await;
}
