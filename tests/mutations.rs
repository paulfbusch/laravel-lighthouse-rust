//! Mutation directives: @create, @createMany, @update, @updateMany, @upsert, @delete with @spread, @rename, @hash,
//! @drop, @inject and @rules, all in transactions.
#![cfg(all(feature = "laravel", feature = "search"))]

mod common;

use laravel::db::{self, col};
use laravel::testing::prelude::*;
use laravel_lighthouse::{AssertsGraphQL, MakesGraphQLRequests};
use serde_json::Value;

async fn password_of(app: &Application, email: &str) -> String {
    app.scope(async || {
        Ok::<_, laravel::Error>(
            db::table("users")
                .filter(col("email").eq(email))
                .value::<String>("password")
                .await?
                .unwrap_or_default(),
        )
    })
    .await
    .unwrap()
}

#[laravel::test]
async fn create_spreads_input_hashes_passwords_and_sets_timestamps() {
    let app = common::app().await;

    let response = app
        .graphql(
            r#"mutation { createUser(input: { name: "  Jess  ", email: "jess@example.com", password: "secret" }) {
                id name email created_at
            } }"#,
        )
        .await;
    response
        .assert_graphql_ok()
        .assert_json_path("data.createUser.id", "4")
        .assert_json_path("data.createUser.name", "Jess");
    assert!(response.json()["data"]["createUser"]["created_at"].is_string());

    let hash = password_of(&app, "jess@example.com").await;
    assert!(hash.starts_with("$2"), "the password should be hashed, got {hash}");

    app.assert_database_has("users", json!({ "email": "jess@example.com", "name": "Jess" }))
        .await;
}

#[laravel::test]
async fn validation_errors_use_paths_attributes_and_custom_messages() {
    let app = common::app().await;

    let response = app
        .graphql(
            r#"mutation { createUser(input: { name: "A name that is far too long", email: "nope", password: "x" }) { id } }"#,
        )
        .await;
    response
        .assert_ok()
        .assert_graphql_error_message("Validation failed for the field [createUser].")
        .assert_graphql_validation_keys(&["input.name", "input.email"])
        .assert_graphql_validation_error("input.email", "Give us a real email.");

    let name_message = response.json()["errors"][0]["extensions"]["validation"]["input.name"][0]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(name_message.contains("full name"), "{name_message}");
    assert_eq!(response.json()["data"]["createUser"], Value::Null);

    app.assert_database_missing("users", json!({ "email": "nope" })).await;
}

#[laravel::test]
async fn create_many_update_many_and_rename() {
    let app = common::app().await;

    app.graphql(
        r#"mutation { createUsers(inputs: [
            { name: "One", email: "one@example.com", password: "a" },
            { name: "Two", email: "two@example.com", password: "b" }
        ]) { id name } }"#,
    )
    .await
    .assert_graphql_ok()
    .assert_json_path(
        "data.createUsers",
        json!([{ "id": "4", "name": "One" }, { "id": "5", "name": "Two" }]),
    );

    app.graphql(r#"mutation { updateUser(id: 1, displayName: "Otwell") { id name } }"#)
        .await
        .assert_graphql_ok()
        .assert_json_path("data.updateUser", json!({ "id": "1", "name": "Otwell" }));

    app.graphql(r#"mutation { updateUser(id: 42, displayName: "Nobody") { id } }"#)
        .await
        .assert_graphql_error_message("No query results for model [User] 42");

    app.graphql(r#"mutation { updateUsers(inputs: [{ id: 2, name: "Abby" }, { id: 3, name: "Root" }]) { name } }"#)
        .await
        .assert_graphql_ok()
        .assert_json_path("data.updateUsers", json!([{ "name": "Abby" }, { "name": "Root" }]));
}

#[laravel::test]
async fn failed_batches_roll_back() {
    let app = common::app().await;

    // The second row reuses a unique email, so the whole mutation rolls back.
    app.graphql(
        r#"mutation { createUsers(inputs: [
            { name: "Kept", email: "kept@example.com", password: "a" },
            { name: "Dup", email: "taylor@example.com", password: "b" }
        ]) { id } }"#,
    )
    .await
    .assert_graphql_error_message("Internal server error");

    app.assert_database_missing("users", json!({ "email": "kept@example.com" }))
        .await;
}

#[laravel::test]
async fn upsert_by_key_and_by_identifying_columns() {
    let app = common::app().await;

    app.graphql(
        r#"mutation { upsertUser(id: 2, name: "Abigail O", email: "abigail@example.com", password: "p") { id name } }"#,
    )
    .await
    .assert_graphql_ok()
    .assert_json_path("data.upsertUser", json!({ "id": "2", "name": "Abigail O" }));

    app.graphql(r#"mutation { upsertUser(name: "New", email: "new@example.com", password: "p") { id } }"#)
        .await
        .assert_json_path("data.upsertUser.id", "4");

    app.graphql(
        r#"mutation { upsertByEmail(name: "Admin 2", email: "admin@example.com", password: "p") { id name } }"#,
    )
    .await
    .assert_graphql_ok()
    .assert_json_path("data.upsertByEmail", json!({ "id": "3", "name": "Admin 2" }));
}

#[laravel::test]
async fn delete_by_where_key_and_by_id_list() {
    let app = common::app().await;

    app.graphql("mutation { deleteUser(id: 3) { id name } }")
        .await
        .assert_graphql_ok()
        .assert_json_path("data.deleteUser", json!({ "id": "3", "name": "Admin" }));
    app.assert_database_missing("users", json!({ "id": 3 })).await;

    app.graphql("mutation { deleteUser(id: 3) { id } }")
        .await
        .assert_graphql_ok()
        .assert_json_path("data.deleteUser", Value::Null);

    app.graphql("mutation { deletePosts(ids: [1, 2]) { id } }")
        .await
        .assert_graphql_ok()
        .assert_json_path("data.deletePosts", json!([{ "id": "1" }, { "id": "2" }]));
    // Posts soft delete: the rows stay, and queries no longer see them.
    app.assert_database_count("posts", 4).await;
    app.graphql("{ postsByKey(ids: [1, 2, 3, 4]) { id } }")
        .await
        .assert_json_path("data.postsByKey", json!([{ "id": "3" }, { "id": "4" }]));
}

async fn key_mutations() -> Application {
    let lighthouse = common::lighthouse()
        .gate("never", |_| async { Ok(false) })
        .gate("published", |check| async move {
            Ok(check.subject.is_some_and(|row| row["status"] == "published"))
        })
        .gate("first", |check| async move {
            // Model a vote that changes the first result while the gate is awaiting a decision.
            db::table("posts").filter(col("id").eq(2_i64)).update(db::values! {votes: 99_i64}).await.unwrap();
            Ok(check.subject.is_some_and(|row| row["id"] == 1))
        })
        .schema_sdl(
        r#"
        type Query { posts: [Post!]! @all @orderBy(column: "id") }
        input Filter {
            ids: [ID!] @whereKey
            status: String @eq
            take: Int @limit
            except: [ID!] @notIn(key: "id")
            tags: [String!] @whereJsonContains
        }
        input Selection { ids: [ID!]! @whereKey @rulesForArray(apply: ["max:1"]) }
        input Window { filter: Filter!, take: Int @limit }
        input Options { ids: [ID!] }
        input Patch { id: ID! @whereKey, country_id: Int = 42 }
        input Related { patch: Patch = {id: 1, country_id: 42} @update(relation: "user") }
        input Edit { title: String = "Unexpected title", votes: Int }
        type Mutation {
            archive(
                ids: [ID!] @whereKey, status: String @eq, filter: Filter, note: String,
                where: _ @whereConditions(columns: ["id"]), patch: Patch @update(relation: "user"), related: Related @spread
            ): [Post!] @delete @orderBy(column: "id")
            archiveDrafts(ids: [ID!] @whereKey): [Post!]! @delete @where(key: "status", value: "draft")
            validated(filters: [[Selection!]!]!): [Post!] @delete
            limited(window: Window!): [Post!] @delete @orderBy(column: "votes", direction: DESC) @canQuery(ability: "first")
            published(ids: [ID!]! @whereKey, options: Options @spread): [Post!] @delete @canFind(ability: "published", find: "ids")
            restore(ids: [ID!] @whereKey, status: String @eq): [Post!]! @restore
            purge(ids: [ID!] @whereKey, status: String @eq): [Post!]! @forceDelete
            guarded(ids: [ID!] @whereKey): [Post!] @delete @where(key: "status", value: "draft")
                @canFind(ability: "never", find: "ids")
            checked(id: ID!, ids: [ID!] @whereKey): [Post!] @delete
                @canFind(ability: "never", find: "id", findOrFail: false)
            guardedRestore(filter: Filter): [Post!] @restore @canQuery(ability: "never")
            guardedPurge(filter: Filter): [Post!] @forceDelete @canQuery(ability: "never")
            purgePublished(filter: Filter): [Post!] @forceDelete @softDeletes
                @canFind(ability: "published", find: "filter.ids", findOrFail: false)
            change(id: ID! @whereKey, input: Edit! @spread): Post! @update
            guardedChange(id: ID! @whereKey, ids: [ID!] @whereKey @drop, title: String!): Post @update @canQuery(ability: "never")
        }
        type Post { id: ID!, user: User! @belongsTo }
        type User { id: ID!, country_id: Int }
        "#,
    );
    let provider = laravel_lighthouse::LighthouseServiceProvider::new(lighthouse)
        .model::<common::Post>()
        .model::<common::User>();
    common::app_from(common::configure_with(provider)).await
}

#[laravel::test]
async fn where_key_rejects_writes_without_an_effective_filter() {
    let app = key_mutations().await;
    for args in [
        r#"note: "1""#,
        "where: {}",
        "where: {AND: [{}]}",
        "where: {OR: [{}, {column: ID, value: 1}]}",
        "filter: {except: []}",
        "filter: {tags: []}",
        "filter: {take: 1}",
    ] {
        let response = app.graphql(&format!("mutation {{ archive({args}) {{ id }} }}")).await;
        response
            .assert_graphql_error_message("Would modify all models, use an argument to filter.")
            .assert_json_path("data", json!({"archive": null}));
        assert_eq!(response.json()["errors"].as_array().unwrap().len(), 1);
    }

    app.graphql("{ posts { id } }")
        .await
        .assert_graphql_ok()
        .assert_json_path("data.posts", json!([{"id":"1"}, {"id":"2"}, {"id":"3"}, {"id":"4"}]));
}

#[laravel::test]
async fn where_key_distinguishes_empty_and_omitted_selections_on_writes() {
    let app = key_mutations().await;

    app.graphql(
        r#"mutation {
            empty: archive(ids: [], status: "draft") { id }
            selected: archive(ids: [1, 2, 4], filter: {ids: [1, 2], status: "draft"}) { id }
            restore(ids: null, status: "draft") { id }
            purge(ids: [], status: "draft") { id }
        }"#,
    )
    .await
    .assert_graphql_ok()
    .assert_json_path(
        "data",
        json!({"empty": [], "selected": [{"id":"2"}], "restore": [], "purge": []}),
    );

    app.assert_database_count("posts", 4).await;
    app.graphql("{ posts { id } }")
        .await
        .assert_graphql_ok()
        .assert_json_path("data.posts", json!([{"id":"1"}, {"id":"3"}, {"id":"4"}]));

    // Omitting the key leaves the field's own filter in effect.
    app.graphql("mutation { archiveDrafts { id } }")
        .await
        .assert_graphql_ok()
        .assert_json_path("data.archiveDrafts", json!([{"id":"4"}]));
}

#[laravel::test]
async fn where_key_validates_filters_inside_lists_before_writing() {
    let app = key_mutations().await;
    app.graphql("mutation { validated(filters: [[{ids: [2]}], [{ids: [1, 2]}]]) { id } }")
        .await
        .assert_graphql_validation_keys(&["filters.1.0.ids"]);
    app.graphql("mutation { validated(filters: [[{ids: [2]}]]) { id } }")
        .await
        .assert_graphql_ok()
        .assert_json_path("data.validated", json!([{"id": "2"}]));
}

#[laravel::test]
async fn where_key_limits_the_actual_write_and_skips_nested_writes_without_a_parent() {
    let app = key_mutations().await;
    app.graphql(
        "mutation {
            empty: archive(ids: [], patch: {id: 1, country_id: 42}) { id }
            missing: archive(ids: [99], patch: {id: 1, country_id: 42}) { id }
            zero: archive(filter: {ids: [1, 2], take: 0}) { id }
            one: archive(filter: {ids: [1, 2], take: 1}, related: {}) { id }
        }",
    )
    .await
    .assert_graphql_ok()
    .assert_json_path(
        "data",
        json!({"empty": [], "missing": [], "zero": [], "one": [{"id":"1"}]}),
    );

    app.assert_database_has("users", json!({"id": 1, "country_id": 1}))
        .await;
    app.graphql("{ posts { id } }")
        .await
        .assert_graphql_ok()
        .assert_json_path("data.posts", json!([{"id":"2"}, {"id":"3"}, {"id":"4"}]));

    // A user key is not a second filter on posts.
    app.graphql("mutation { archive(ids: [2], patch: {id: 1, country_id: 2}) { id } }")
        .await
        .assert_graphql_ok()
        .assert_json_path("data.archive", json!([{"id":"2"}]));
    app.assert_database_has("users", json!({"id": 1, "country_id": 2}))
        .await;
}

#[laravel::test]
async fn where_key_authorizes_omitted_keys_and_soft_deleted_targets() {
    let app = key_mutations().await;
    for field in ["guarded", "guarded(ids: [2])", "guarded(ids: [2, 2])"] {
        app.graphql(&format!("mutation {{ {field} {{ id }} }}"))
            .await
            .assert_graphql_error_message("This action is unauthorized.");
    }
    app.graphql("mutation { checked(id: 99, ids: [2]) { id } }")
        .await
        .assert_graphql_ok()
        .assert_json_path("data.checked", json!([]));
    app.graphql("mutation { archive(ids: [2, 4]) { id } }")
        .await
        .assert_graphql_ok()
        .assert_json_path("data.archive", json!([{"id":"2"}, {"id":"4"}]));
    for field in ["guardedRestore", "guardedPurge"] {
        app.graphql(&format!("mutation {{ {field}(filter: {{ids: [2]}}) {{ id }} }}"))
            .await
            .assert_graphql_error_message("This action is unauthorized.");
    }
    app.graphql("mutation { purgePublished(filter: {ids: [3, 4]}, trashed: ONLY) { id } }")
        .await
        .assert_graphql_error_message("This action is unauthorized.");
    app.assert_database_count("posts", 4).await;
    app.graphql("{ posts { id } }")
        .await
        .assert_graphql_ok()
        .assert_json_path("data.posts", json!([{"id":"1"}, {"id":"3"}]));
}

#[laravel::test]
async fn where_key_writes_only_the_rows_seen_by_the_gate() {
    let app = key_mutations().await;
    app.graphql(
        "mutation {
            published(ids: [2], options: {ids: [1]}) { id }
            limited(window: {filter: {ids: [1, 2]}, take: 1}) { id }
        }",
    )
    .await
    .assert_graphql_ok()
    .assert_json_path("data", json!({"published": [], "limited": [{"id":"1"}]}));
    app.assert_database_has("posts", json!({"id": 2, "votes": 99, "deleted_at": null}))
        .await;
}

#[laravel::test]
async fn where_key_does_not_add_omitted_attributes_to_updates() {
    let app = key_mutations().await;
    app.graphql(r#"mutation { guardedChange(id: 1, ids: [], title: "Unexpected title") { id } }"#)
        .await
        .assert_graphql_error_message("This action is unauthorized.");
    app.graphql("mutation { change(id: 1, input: {votes: 22}) { id } }")
        .await
        .assert_graphql_ok();
    app.assert_database_has("posts", json!({"id": 1, "title": "Rust tips", "votes": 22}))
        .await;
}

#[laravel::test]
async fn guarded_create_injects_the_user_and_drops_arguments() {
    let app = common::app().await;

    app.graphql(r#"mutation { createPost(title: "Hello") { id } }"#)
        .await
        .assert_graphql_error_message("Unauthenticated.")
        .assert_json_path("errors.0.extensions.guards", json!([]));

    let user = common::user(&app, 2).await;
    app.graphql(r#"mutation { createPost(title: "Hello", ignored: "not a column") { id title author { name } } }"#)
        .acting_as(&user)
        .await
        .assert_graphql_ok()
        .assert_json_path(
            "data.createPost",
            json!({ "id": "5", "title": "Hello", "author": { "name": "Abigail" } }),
        );

    app.graphql(r#"mutation { createPost(title: "Hi") { id } }"#)
        .acting_as(&user)
        .await
        .assert_graphql_validation_keys(&["title"]);
}

#[laravel::test]
async fn upsert_many_updates_and_creates_in_one_transaction() {
    let app = common::app().await;

    app.graphql(
        r#"mutation { upsertUsers(inputs: [
            { id: 1, name: "Taylor O", email: "taylor@example.com", password: "a" },
            { name: "Fresh", email: "fresh@example.com", password: "b" }
        ]) { id name } }"#,
    )
    .await
    .assert_graphql_ok()
    .assert_json_path(
        "data.upsertUsers",
        json!([{ "id": "1", "name": "Taylor O" }, { "id": "4", "name": "Fresh" }]),
    );
}
