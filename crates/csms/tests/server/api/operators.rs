//! What admins do to the accounts of others.

use csms::api::Role;
use serde_json::json;
use sqlx::PgPool;

use super::{Client, PASSWORD, operator};
use crate::support::{Node, TIMING, World};

const EMAIL: &str = "somebody@example.com";

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn changes_to_an_account_apply_at_once(db: PgPool) {
    let world = World::new(db.clone()).await;
    let node = Node::start(&db, TIMING).await;
    let (admin, _) = Client::with_role(&node, "admin").await;
    let mut client = Client::new(&node);

    let new = json!({ "email": EMAIL, "role": "viewer", "password": PASSWORD });
    let account = admin.post("/operators", new).await;
    assert_eq!(account.status, 201, "{}", account.body);
    let path = format!("/operators/{}", account.body["id"].as_str().unwrap());
    assert_eq!(client.sign_in(EMAIL, PASSWORD).await.status, 200);
    assert_eq!(client.get("/tokens").await.status, 403);

    let edit = json!({ "role": "operator", "enabled": true });
    assert_eq!(admin.put(&path, edit).await.status, 200);
    assert_eq!(client.get("/tokens").await.status, 200);

    let edit = json!({ "role": "operator", "enabled": false });
    let disabled = admin.put(&path, edit).await;
    assert_eq!(client.get("/me").await.status, 401);
    assert_eq!(client.sign_in(EMAIL, PASSWORD).await.status, 401);
    let listed = admin.get("/operators?limit=1").await;
    assert_eq!(listed.body["items"], json!([disabled.body]));

    // Being enabled again does not bring the old session back.
    let edit = json!({ "role": "operator", "enabled": true });
    admin.put(&path, edit).await;
    assert_eq!(client.get("/me").await.status, 401);
    assert_eq!(client.sign_in(EMAIL, PASSWORD).await.status, 200);

    let reset = json!({ "password": "a completely new one" });
    let answer = admin.put(&format!("{path}/password"), reset).await;
    assert_eq!(answer.status, 204, "{}", answer.body);
    assert_eq!(client.get("/me").await.status, 401);
    assert_eq!(client.sign_in(EMAIL, PASSWORD).await.status, 401);
    let answer = client.sign_in(EMAIL, "a completely new one").await;
    assert_eq!(answer.status, 200);

    let actions = world.events("operator.action").await;
    let names: Vec<_> = actions.iter().map(|it| &it["action"]).collect();
    let changed = "operator.changed";
    let expected = [
        "operator.created",
        changed,
        changed,
        changed,
        "operator.password_reset",
    ];
    assert_eq!(names, expected);
    let recorded = json!(actions).to_string();
    assert!(!recorded.contains(PASSWORD) && !recorded.contains("argon2"));
}

#[sqlx::test(migrator = "csms::db::MIGRATOR")]
async fn an_admin_cannot_change_their_own_account(db: PgPool) {
    operator(&db, EMAIL, Role::Admin).await;
    let node = Node::start(&db, TIMING).await;
    let (admin, id) = Client::with_role(&node, "admin").await;
    let path = format!("/operators/{id}");
    let edit = json!({ "role": "viewer", "enabled": true });
    assert_eq!(admin.put(&path, edit).await.status, 403);
    let reset = json!({ "password": PASSWORD });
    let answer = admin.put(&format!("{path}/password"), reset).await;
    assert_eq!(answer.status, 403);
}
