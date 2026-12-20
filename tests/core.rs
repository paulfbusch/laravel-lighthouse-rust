/*
MIT License

Copyright (c) 2018 Christopher Moore

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
*/
//! The framework-independent core: schema loading, checks, manipulation and execution over a custom data source.

use std::sync::{Arc, Mutex};

use futures_util::future::BoxFuture;
use laravel_lighthouse::query::{Aggregate, Condition, Operator, QuerySpec};
use laravel_lighthouse::schema::{Directive, Kind, document::EnumValueDef};
use laravel_lighthouse::{Context, DataSource, GraphQL, Lighthouse, Mutation, MutationOutput, Row, SchemaError};
use serde_json::{Value, json};

/// A tiny in-memory store that understands equality, `in`, ordering and paging.
#[derive(Default)]
struct Memory {
    tables: Mutex<std::collections::HashMap<String, Vec<Row>>>,
}

impl Memory {
    fn with(table: &str, rows: Value) -> Arc<Self> {
        let memory = Self::default();
        let rows = rows
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row.as_object().unwrap().clone())
            .collect();
        memory.tables.lock().unwrap().insert(table.to_owned(), rows);
        Arc::new(memory)
    }

    fn matches(row: &Row, condition: &Condition) -> bool {
        match condition {
            Condition::Compare {
                column,
                operator: Operator::Eq,
                value,
                ..
            } => row.get(column) == Some(value),
            Condition::All(conditions) => conditions.iter().all(|condition| Self::matches(row, condition)),
            Condition::In { column, values, negate } => {
                values.contains(row.get(column).unwrap_or(&Value::Null)) != *negate
            }
            _ => true,
        }
    }

    fn rows(&self, query: &QuerySpec) -> Vec<Row> {
        let tables = self.tables.lock().unwrap();
        let mut rows: Vec<Row> = tables
            .get(&query.table)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|row| query.conditions.iter().all(|condition| Self::matches(row, condition)))
            .collect();

        for order in query.orders.iter().rev() {
            rows.sort_by(|a, b| {
                let ordering = a[&order.column].to_string().cmp(&b[&order.column].to_string());
                if order.descending { ordering.reverse() } else { ordering }
            });
        }

        let offset = usize::try_from(query.offset.unwrap_or(0)).unwrap();
        let limit = query.limit.map_or(usize::MAX, |limit| usize::try_from(limit).unwrap());
        rows.into_iter().skip(offset).take(limit).collect()
    }
}

impl DataSource for Memory {
    fn select(&self, query: QuerySpec) -> BoxFuture<'_, laravel_lighthouse::Result<Vec<Row>>> {
        Box::pin(async move { Ok(self.rows(&query)) })
    }

    fn aggregate(
        &self,
        query: QuerySpec,
        _function: Aggregate,
        _column: String,
        group_by: Option<String>,
    ) -> BoxFuture<'_, laravel_lighthouse::Result<Vec<(Value, Value)>>> {
        Box::pin(async move {
            let rows = self.rows(&query);
            Ok(match group_by {
                None => vec![(Value::Null, json!(rows.len()))],
                Some(column) => {
                    let mut counts: Vec<(Value, Value)> = Vec::new();
                    for row in rows {
                        let key = row[&column].clone();
                        match counts.iter_mut().find(|(existing, _)| *existing == key) {
                            Some((_, count)) => *count = json!(count.as_u64().unwrap() + 1),
                            None => counts.push((key, json!(1))),
                        }
                    }
                    counts
                }
            })
        })
    }

    fn mutate(&self, mutations: Vec<Mutation>) -> BoxFuture<'_, laravel_lighthouse::Result<Vec<MutationOutput>>> {
        Box::pin(async move {
            let mut outputs = Vec::new();
            for mutation in mutations {
                if let Mutation::Create { table, key, mut values } = mutation {
                    let mut tables = self.tables.lock().unwrap();
                    let rows = tables.entry(table).or_default();
                    values.insert(key, json!(rows.len() + 1));
                    rows.push(values.clone());
                    outputs.push(MutationOutput::One(Some(values)));
                }
            }
            Ok(outputs)
        })
    }
}

const SCHEMA: &str = r#"
type Query {
    users(role: Role @eq): [User!]! @all @orderBy(column: "name")
    pagedUsers: [User!]! @paginate(defaultCount: 1)
    greeting(name: String! = "world"): String! @field(resolver: "Greeting")
}

extend type Query {
    countUsers: Int! @count(model: "User")
}

type Mutation {
    createUser(name: String!, role: Role!): User! @create
}

type User {
    id: ID!
    name: String!
    role: Role!
    posts: [Post!]! @hasMany
    postCount: Int! @count(relation: "posts")
}

type Post {
    id: ID!
    title: String!
}

enum Role {
    ADMIN @enum(value: "admin")
    MEMBER @enum(value: "member")
}
"#;

fn lighthouse() -> Lighthouse {
    Lighthouse::new()
        .schema_sdl(SCHEMA)
        .resolver("Greeting", |info| async move {
            Ok(json!(format!(
                "Hello, {}!",
                info.args["name"].as_str().unwrap_or_default()
            )))
        })
}

fn source() -> Arc<Memory> {
    let memory = Memory::with(
        "users",
        json!([
            { "id": 1, "name": "Taylor", "role": "admin" },
            { "id": 2, "name": "Abigail", "role": "member" }
        ]),
    );
    memory.tables.lock().unwrap().insert(
        "posts".to_owned(),
        vec![
            json!({ "id": 1, "user_id": 1, "title": "One" })
                .as_object()
                .unwrap()
                .clone(),
            json!({ "id": 2, "user_id": 1, "title": "Two" })
                .as_object()
                .unwrap()
                .clone(),
            json!({ "id": 3, "user_id": 2, "title": "Three" })
                .as_object()
                .unwrap()
                .clone(),
        ],
    );
    memory
}

async fn run(graphql: &GraphQL, source: Arc<Memory>, query: &str) -> Value {
    graphql.execute_json(query, Context::new(source)).await
}

#[tokio::test]
async fn validator_callback_parse_errors_fail_closed_before_resolver() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let calls = Arc::new(AtomicUsize::new(0));
    let resolver_calls = Arc::clone(&calls);
    let graphql = GraphQL::build(
        Lighthouse::new()
            .schema_sdl(
                r#"type Query {
                    checked(email: String): Boolean @field(resolver: "Checked") @validator(class: "CheckedRules")
                }"#,
            )
            .validator("CheckedRules", |_| {
                vec![(
                    "email".to_owned(),
                    vec!["required".to_owned(), "unsupported_private_marker".to_owned()],
                )]
            })
            .resolver("Checked", move |_| {
                resolver_calls.fetch_add(1, Ordering::SeqCst);
                async { Ok(json!(true)) }
            }),
    )
    .unwrap();

    let response = run(&graphql, source(), r#"{ checked(email: "input_private_marker") }"#).await;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "invalid rules must stop before the resolver"
    );
    assert_eq!(response["errors"][0]["message"], "Internal server error");
    assert_eq!(response["data"]["checked"], Value::Null);
}

#[tokio::test]
async fn invalid_validator_rules_are_redacted_on_fields_and_nested_lists() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    for rule in ["unsupported_private_marker:parameter_private_marker", "between:1"] {
        for debug in [false, true] {
            for (query, nested_calls, field_calls) in [
                (r#"{ checked(email: "input_private_marker") }"#, 0, 1),
                (
                    r#"{ checked(input: {items: [{email: "valid"}, {email: "input_private_marker"}, {email: "unvisited"}]}) }"#,
                    2,
                    0,
                ),
                (r#"{ checked(item: {email: "input_private_marker"}) }"#, 1, 0),
            ] {
                let visits = Arc::new(AtomicUsize::new(0));
                let fields = Arc::new(AtomicUsize::new(0));
                let calls = Arc::new(AtomicUsize::new(0));
                let input_visits = Arc::clone(&visits);
                let field_visits = Arc::clone(&fields);
                let resolver_calls = Arc::clone(&calls);
                let mut lighthouse = Lighthouse::new()
                    .schema_sdl(
                        r#"input Item @validator(class: "ItemRules") { email: String }
                        input Batch { items: [Item!]! }
                        type Query {
                            checked(email: String, input: Batch, item: Item): Boolean
                                @field(resolver: "Checked") @validator(class: "FieldRules")
                        }"#,
                    )
                    .validator("ItemRules", move |input| {
                        input_visits.fetch_add(1, Ordering::SeqCst);
                        let rules = if input["email"] == "valid" {
                            vec!["email".to_owned()]
                        } else {
                            vec!["required".to_owned(), rule.to_owned()]
                        };
                        vec![("email".to_owned(), rules)]
                    })
                    .validator("FieldRules", move |_| {
                        field_visits.fetch_add(1, Ordering::SeqCst);
                        vec![("email".to_owned(), vec!["required".to_owned(), rule.to_owned()])]
                    })
                    .resolver("Checked", move |_| {
                        resolver_calls.fetch_add(1, Ordering::SeqCst);
                        async { Ok(json!(true)) }
                    });
                lighthouse.settings_mut().debug = debug;
                let response = run(&GraphQL::build(lighthouse).unwrap(), source(), query).await;
                assert_eq!(calls.load(Ordering::SeqCst), 0);
                assert_eq!(visits.load(Ordering::SeqCst), nested_calls);
                assert_eq!(fields.load(Ordering::SeqCst), field_calls);
                assert_eq!(response["data"], json!({"checked": null}));
                assert_eq!(response["errors"].as_array().unwrap().len(), 1);
                let error = &response["errors"][0];
                assert_eq!(error["message"], "Internal server error");
                assert_eq!(error["path"], json!(["checked"]));
                if debug {
                    assert_eq!(
                        error["extensions"],
                        json!({"debugMessage": "A registered validator returned an unsupported or malformed validation rule."})
                    );
                } else {
                    assert!(error.get("extensions").is_none());
                }
                let output = response.to_string();
                assert!(!output.contains("private_marker"), "callback details must stay private");
                assert!(!output.contains("between"), "malformed rule details must stay private");
            }
        }
    }
}

#[tokio::test]
async fn valid_and_empty_validator_callbacks_preserve_input_and_order() {
    let visits = Arc::new(Mutex::new(Vec::new()));
    let input_visits = Arc::clone(&visits);
    let field_visits = Arc::clone(&visits);
    let resolver_visits = Arc::clone(&visits);
    let graphql = GraphQL::build(
        Lighthouse::new()
            .schema_sdl(
                r#"input CheckedItem @validator(class: "ItemRules") { email: String }
                type Query {
                    checked(items: [CheckedItem!]!): [Item!]! @field(resolver: "Checked") @validator(class: "FieldRules")
                }
                type Item { email: String }"#,
            )
            .validator("ItemRules", move |input| {
                input_visits.lock().unwrap().push(input["email"].as_str().unwrap().to_owned());
                if input["email"] == "empty" { Vec::new() } else { vec![("email".to_owned(), vec!["required".to_owned(), "email".to_owned()])] }
            })
            .validator("FieldRules", move |_| {
                field_visits.lock().unwrap().push("field".to_owned());
                Vec::new()
            })
            .resolver("Checked", move |info| {
                resolver_visits.lock().unwrap().push("resolver".to_owned());
                async move { Ok(info.args["items"].clone()) }
            }),
    ).unwrap();
    let response = run(
        &graphql,
        source(),
        r#"{ checked(items: [{email: "ok@example.com"}, {email: "empty"}]) { email } }"#,
    )
    .await;
    assert_eq!(
        response,
        json!({"data": {"checked": [{"email": "ok@example.com"}, {"email": "empty"}]}})
    );
    assert_eq!(
        *visits.lock().unwrap(),
        ["ok@example.com", "empty", "field", "resolver"]
    );
}

#[tokio::test]
async fn where_key_keeps_each_constraint_on_the_model_key() {
    let graphql = GraphQL::build(Lighthouse::new().model_table("Role", "roles", "name").schema_sdl(
        r#"
        type Query {
            roles(keys: [ID!] @whereKey, other: [ID!] @whereKey, key: ID @whereKey): [Role!]! @all
        }
        type Role { name: ID! }
        "#,
    ))
    .unwrap();
    let source = Memory::with("roles", json!([{"name":"a"}, {"name":"b"}, {"name":"c"}]));
    let response = run(
        &graphql,
        source,
        r#"query ($missing: [ID!], $empty: [ID!] = [], $nothing: [ID!] = null) {
            omitted: roles { name }
            empty: roles(keys: []) { name }
            explicitNull: roles(key: null) { name }
            overlap: roles(keys: ["a", "b"], other: ["b", "c"]) { name }
            disjoint: roles(keys: ["a"], key: "b") { name }
            missing: roles(keys: ["a"], other: $missing) { name }
            defaulted: roles(keys: ["a"], other: $empty) { name }
            nullDefault: roles(keys: ["a"], other: $nothing) { name }
        }"#,
    )
    .await;

    assert_eq!(
        response,
        json!({"data": {
            "omitted": [{"name":"a"}, {"name":"b"}, {"name":"c"}],
            "empty": [], "explicitNull": [], "overlap": [{"name":"b"}],
            "disjoint": [], "missing": [{"name":"a"}], "defaulted": [], "nullDefault": []
        }})
    );
}

#[tokio::test]
async fn where_key_filters_nested_inputs_and_each_list_item() {
    let graphql = GraphQL::build(Lighthouse::new().schema_sdl(
        r#"
        input Filter { ids: [ID!] = [] @whereKey, other: [ID!] @whereKey }
        input Wrapper { filter: Filter = {ids: [3]}, next: Wrapper }
        type Query {
            posts(filter: Filter @spread): [Post!]! @all
            post(filters: [[Wrapper!]!]!): Post @find
        }
        type Post { id: ID! }
        "#,
    ))
    .unwrap();
    let response = run(
        &graphql,
        source(),
        r#"query ($missing: [ID!]) {
            omitted: posts { id }
            defaulted: posts(filter: {}) { id }
            singleton: posts(filter: {ids: "2"}) { id }
            nested: post(filters: [[{}]]) { id }
            selected: post(filters: [[{filter: {ids: [1, 2], other: $missing}}], [{filter: {ids: [2, 3]}}]]) { id }
            empty: post(filters: [[{next: {filter: {ids: []}}}]]) { id }
        }"#,
    )
    .await;

    assert_eq!(
        response,
        json!({"data": {
            "omitted": [{"id":"1"}, {"id":"2"}, {"id":"3"}],
            "defaulted": [], "singleton": [{"id":"2"}],
            "nested": {"id":"3"}, "selected": {"id":"2"}, "empty": null
        }})
    );
}

#[tokio::test]
async fn nested_where_key_does_not_enable_scope_removal() {
    let graphql = GraphQL::build(
        Lighthouse::new()
            .global_scope("Post", "visible", |query| {
                query.where_eq("user_id", json!(1));
            })
            .schema_sdl(
                r#"
                input Settings { all: Boolean @withoutGlobalScopes(names: ["visible"]) }
                input Filter { ids: [ID!] @whereKey, settings: Settings = {all: true} @spread }
                type Query {
                    nested(filter: Filter): [Post!]! @all
                    spread(filter: Filter @spread): [Post!]! @all
                }
                type Post { id: ID! }
                "#,
            ),
    )
    .unwrap();
    let response = run(
        &graphql,
        source(),
        "{
            nested(filter: {ids: [2, 3], settings: {all: true}}) { id }
            defaulted: spread(filter: {ids: [2, 3]}) { id }
            spread(filter: {ids: [2, 3], settings: {all: true}}) { id }
        }",
    )
    .await;

    assert_eq!(
        response,
        json!({"data": {"nested": [{"id":"2"}], "defaulted": [{"id":"2"}], "spread": [{"id":"2"}, {"id":"3"}]}})
    );
}

#[test]
fn where_key_rejects_authorizing_deletes_and_restores_after_the_write() {
    for resolver in ["delete", "forceDelete", "restore"] {
        for gate in [
            r#"@canResolved(ability: "write")"#,
            r#"@can(ability: "write", resolved: true)"#,
        ] {
            let schema = format!(
                "type Query {{ post: Post }} type Post {{ id: ID! }}
                 type Mutation {{ change(id: ID @whereKey): Post @{resolver} {gate} }}"
            );
            let result = GraphQL::build(
                Lighthouse::new()
                    .gate("write", |_| async { Ok(false) })
                    .schema_sdl(schema),
            );
            assert!(matches!(result, Err(error) if error.to_string().contains("Use @canFind or @canQuery")));
        }
    }
}

#[tokio::test]
async fn executes_directives_over_a_custom_data_source() {
    let graphql = GraphQL::build(lighthouse()).unwrap();
    let source = source();

    let response = run(
        &graphql,
        Arc::clone(&source),
        "{ users { name role posts { title } postCount } countUsers greeting }",
    )
    .await;
    assert_eq!(
        response,
        json!({ "data": {
            "users": [
                { "name": "Abigail", "role": "MEMBER", "posts": [{ "title": "Three" }], "postCount": 1 },
                { "name": "Taylor", "role": "ADMIN", "posts": [{ "title": "One" }, { "title": "Two" }], "postCount": 2 }
            ],
            "countUsers": 2,
            "greeting": "Hello, world!"
        } })
    );

    let response = run(&graphql, Arc::clone(&source), "{ users(role: ADMIN) { id } }").await;
    assert_eq!(response, json!({ "data": { "users": [{ "id": "1" }] } }));

    let response = run(
        &graphql,
        Arc::clone(&source),
        "{ pagedUsers(page: 2) { paginatorInfo { total lastPage } data { id } } }",
    )
    .await;
    assert_eq!(
        response["data"]["pagedUsers"],
        json!({ "paginatorInfo": { "total": 2, "lastPage": 2 }, "data": [{ "id": "2" }] })
    );

    let response = run(
        &graphql,
        Arc::clone(&source),
        r#"mutation { createUser(name: "Jess", role: MEMBER) { id role } }"#,
    )
    .await;
    assert_eq!(
        response,
        json!({ "data": { "createUser": { "id": "3", "role": "MEMBER" } } })
    );
    assert_eq!(source.tables.lock().unwrap()["users"][2]["role"], "member");
}

fn value_twice(query: &mut QuerySpec, conditions: &Value) {
    let column = conditions["column"].as_str().unwrap();
    let value = conditions["value"].as_str().unwrap();
    query.where_eq(column, format!("{value}{value}"));
}

fn where_conditions_source() -> Arc<Memory> {
    Memory::with(
        "users",
        json!([{ "id": 1, "name": "foo" }, { "id": 2, "name": "foofoo" }]),
    )
}

fn where_conditions_with_handler(handler: &str) -> Lighthouse {
    Lighthouse::new()
        .schema_sdl(format!(
            r#"
            type User {{ id: ID! }}
            type Query {{
                users(where: _ @whereConditions(columns: ["name"], handler: {handler})): [User!]! @all
            }}
            "#,
        ))
        .builder_method("ValueTwice", value_twice)
}

// Port of nuwave/lighthouse v6.77.1, 66fcd2d85abd64891ffed227ab884c2ce174ed7f:
// tests/Integration/WhereConditions/WhereConditionsDirectiveTest.php::testHandler.
#[tokio::test]
async fn where_conditions_handler_doubles_the_prepared_value() {
    let graphql = GraphQL::build(
        Lighthouse::new()
            .schema_sdl(
                r#"
                type User { id: ID! }
                type Query {
                    users(where: _ @whereConditions(columns: ["name"], handler: "ValueTwice")): [User!]! @all
                }
                "#,
            )
            .builder_method("ValueTwice", |query, conditions| {
                let column = conditions["column"].as_str().expect("the column should be prepared");
                let value = conditions["value"].as_str().expect("the value should be a string");
                query.where_eq(column, format!("{value}{value}"));
            }),
    )
    .unwrap();
    let source = Memory::with(
        "users",
        json!([{ "id": 1, "name": "foo" }, { "id": 2, "name": "foofoo" }]),
    );

    let response = run(
        &graphql,
        source,
        r#"{ users(where: { column: NAME, value: "foo" }) { id } }"#,
    )
    .await;

    assert_eq!(response, json!({ "data": { "users": [{ "id": "2" }] } }));
}

#[test]
fn where_conditions_rejects_unknown_handler_at_schema_build() {
    let result = GraphQL::build(where_conditions_with_handler("\"valuetwice\""));

    match result {
        Err(SchemaError::Definition(message)) => {
            assert_eq!(
                message,
                "[Query.users](where:): no builder method [valuetwice] is registered for @whereConditions(handler:)."
            );
        }
        other => panic!("expected an unknown-handler definition error, got {other:?}"),
    }
}

#[test]
fn where_has_conditions_rejects_a_handler_at_schema_build() {
    let result = GraphQL::build(
        Lighthouse::new()
            .schema_sdl(
                r#"
                type User { id: ID! posts: [Post!]! @hasMany }
                type Post { id: ID! title: String }
                type Query {
                    users(where: _ @whereHasConditions(relation: "posts", columns: ["title"], handler: "ValueTwice")): [User!]! @all
                }
                "#,
            )
            .builder_method("ValueTwice", |_, _| {}),
    );

    match result {
        Err(SchemaError::Definition(message)) => assert_eq!(
            message,
            "[Query.users](where:): @whereHasConditions(handler:) is not supported; remove it or use @whereConditions(handler:)."
        ),
        other => panic!("expected a whereHasConditions handler definition error, got {other:?}"),
    }
}

#[test]
fn where_conditions_treat_the_explicit_php_default_handler_as_built_in() {
    for directive in [
        r#"@whereConditions(columns: ["title"], handler: "\\Nuwave\\Lighthouse\\WhereConditions\\WhereConditionsHandler")"#,
        r#"@whereHasConditions(relation: "posts", columns: ["title"], handler: "Nuwave\\Lighthouse\\WhereConditions\\WhereConditionsHandler")"#,
    ] {
        let sdl = format!(
            r#"
            type User {{ id: ID! posts: [Post!]! @hasMany }}
            type Post {{ id: ID! title: String }}
            type Query {{ users(where: _ {directive}): [User!]! @all }}
            "#
        );
        let result = GraphQL::build(Lighthouse::new().schema_sdl(sdl));
        assert!(result.is_ok(), "{directive}: {:?}", result.err());
    }
}

#[test]
fn where_conditions_rejects_malformed_explicit_handlers() {
    let mut accepted = Vec::new();
    for handler in [
        "null",
        "true",
        "7",
        "[\"ValueTwice\"]",
        "{ name: \"ValueTwice\" }",
        "ValueTwice",
        "\"\"",
    ] {
        let result = GraphQL::build(where_conditions_with_handler(handler));
        match result {
            Err(SchemaError::Definition(message)) => {
                assert_eq!(
                    message, "[Query.users](where:): @whereConditions(handler:) must be a non-empty string.",
                    "handler {handler}; previously accepted malformed handlers: {accepted:?}"
                );
            }
            Ok(_) => accepted.push(handler),
            Err(other) => panic!("expected a handler definition error for {handler}, got {other:?}"),
        }
    }
    assert!(accepted.is_empty(), "malformed handlers accepted: {accepted:?}");
}

#[tokio::test]
async fn where_conditions_preserves_omitted_null_and_default_values() {
    let graphql = GraphQL::build(
        Lighthouse::new()
            .schema_sdl(
                r#"
                type User { id: ID! }
                type Query {
                    users(where: _ @whereConditions(columns: ["name"])): [User!]! @all
                    handled(where: _ @whereConditions(columns: ["name"], handler: "ValueTwice")): [User!]! @all
                    defaulted(where: _ = { column: NAME, value: "foo" }
                        @whereConditions(columns: ["name"], handler: "ValueTwice")): [User!]! @all
                }
                "#,
            )
            .builder_method("ValueTwice", value_twice),
    )
    .unwrap();
    let source = where_conditions_source();
    let response = run(
        &graphql,
        source,
        r#"{
            omitted: handled { id }
            explicitNull: handled(where: null) { id }
            defaulted { id }
            overrideDefault: defaulted(where: null) { id }
            builtin: users(where: { column: NAME, value: "foo" }) { id }
        }"#,
    )
    .await;
    assert_eq!(
        response,
        json!({ "data": {
            "omitted": [{ "id": "1" }, { "id": "2" }],
            "explicitNull": [{ "id": "1" }, { "id": "2" }],
            "defaulted": [{ "id": "2" }],
            "overrideDefault": [{ "id": "1" }, { "id": "2" }],
            "builtin": [{ "id": "1" }]
        } })
    );
}

#[tokio::test]
async fn where_conditions_validates_handlers_after_ast_changes() {
    for (source_handler, final_handler, expected_error) in [
        (
            "\"ValueTwice\"",
            async_graphql::Value::from("Missing"),
            Some("no builder method [Missing]"),
        ),
        (
            "\"ValueTwice\"",
            async_graphql::Value::Null,
            Some("must be a non-empty string"),
        ),
        ("null", async_graphql::Value::from("ValueTwice"), None),
    ] {
        let result = GraphQL::build(
            where_conditions_with_handler(source_handler).manipulate_ast(move |event| {
                let query = event.document.types.get_mut("Query").unwrap();
                let users = query
                    .fields_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|field| field.name == "users")
                    .unwrap();
                let directive = users.args[0]
                    .directives
                    .iter_mut()
                    .find(|directive| directive.name == "whereConditions")
                    .unwrap();
                directive.args.insert("handler".into(), final_handler.clone());
                Ok(())
            }),
        );
        match (result, expected_error) {
            (Err(SchemaError::Definition(message)), Some(expected)) => assert!(message.contains(expected), "{message}"),
            (Ok(graphql), None) => {
                let source = where_conditions_source();
                let response = run(
                    &graphql,
                    source,
                    r#"{ users(where: { column: NAME, value: "foo" }) { id } }"#,
                )
                .await;
                assert_eq!(response, json!({ "data": { "users": [{ "id": "2" }] } }));
            }
            (result, expected) => panic!("expected {expected:?}, got {result:?}"),
        }
    }
}

#[test]
fn eager_scopes_reject_registration_on_the_method_return_type() {
    for (directive, result, wrong_model) in [("with", "[ID!]!", "ID"), ("withCount", "Int!", "Int")] {
        let lighthouse = Lighthouse::new()
            .schema_sdl(format!(
                r#"type Query {{ user: User @first }}
                type User {{
                    posts: [Post!]! @hasMany
                    loaded: {result} @{directive}(relation: "posts", scopes: ["onlyPost"]) @method(name: "loaded")
                }}
                type Post {{ id: ID! }}"#,
            ))
            .scope(wrong_model, "onlyPost", |_, _| {})
            .method("User", "loaded", |_, _| Ok(Value::Null));
        let error = GraphQL::build(lighthouse)
            .expect_err("eager scopes belong to the related model")
            .to_string();
        assert!(
            error.contains("no scope [onlyPost] is registered for the model [Post]"),
            "{error}"
        );
    }
}

#[tokio::test]
async fn eager_missing_keys_skip_reads_and_source_errors_stop_methods() {
    use laravel_lighthouse::{Error, Result};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct FailedReads(AtomicUsize);
    impl DataSource for FailedReads {
        fn select(&self, _: QuerySpec) -> BoxFuture<'_, Result<Vec<Row>>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err(Error::internal("eager source failed")) })
        }
        fn aggregate(
            &self,
            _: QuerySpec,
            _: Aggregate,
            _: String,
            _: Option<String>,
        ) -> BoxFuture<'_, Result<Vec<(Value, Value)>>> {
            Box::pin(async { Err(Error::internal("unexpected aggregate")) })
        }
        fn mutate(&self, _: Vec<Mutation>) -> BoxFuture<'_, Result<Vec<MutationOutput>>> {
            Box::pin(async { Err(Error::internal("unexpected mutation")) })
        }
    }

    for debug in [false, true] {
        let methods = Arc::new(AtomicUsize::new(0));
        let scopes = Arc::new(AtomicUsize::new(0));
        let calls = Arc::clone(&methods);
        let scope_calls = Arc::clone(&scopes);
        let source = Arc::new(FailedReads::default());
        let mut lighthouse = Lighthouse::new()
            .schema_sdl(
                r#"type Query {
                    absent: User @field(resolver: "Absent")
                    missing: User @field(resolver: "Missing")
                    nullKey: User @field(resolver: "NullKey")
                    present: User @field(resolver: "Present")
                }
                type User {
                    posts: [Post!]! @hasMany
                    summary: Summary @with(relation: "posts", scopes: ["visible"])
                        @withCount(relation: "posts", scopes: ["visible"]) @method(name: "summary")
                    native: Summary @with(relation: "posts") @withCount(relation: "posts") @method(name: "summary")
                }
                type Summary { rows: [Post!]! total: Int! }
                type Post { id: ID! }"#,
            )
            .resolver("Absent", |_| async { Ok(Value::Null) })
            .resolver("Missing", |_| async { Ok(json!({})) })
            .resolver("NullKey", |_| async { Ok(json!({"id": null})) })
            .resolver("Present", |_| async { Ok(json!({"id": 1})) })
            .scope("Post", "visible", move |_, value| {
                assert_eq!(value, &Value::Null);
                scope_calls.fetch_add(1, Ordering::SeqCst);
            })
            .method("User", "summary", move |row, _| {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(json!({"rows": row["posts"], "total": row["posts_count"]}))
            });
        lighthouse.settings_mut().debug = debug;
        let graphql = GraphQL::build(lighthouse).unwrap();
        let response = graphql.execute_json("{ absent { summary { rows { id } total } } missing { summary { rows { id } total } } nullKey { summary { rows { id } total } } }", Context::new(source.clone())).await;
        assert_eq!(
            response,
            json!({"data": {"absent": null, "missing": {"summary": {"rows": [], "total": 0}}, "nullKey": {"summary": {"rows": [], "total": 0}}}})
        );
        assert_eq!(source.0.load(Ordering::SeqCst), 0);
        assert_eq!(methods.load(Ordering::SeqCst), 2);
        assert_eq!(
            scopes.load(Ordering::SeqCst),
            4,
            "missing keys preserve scope callback timing"
        );

        let response = graphql
            .execute_json(
                "{ broken: present { summary { rows { id } total } } }",
                Context::new(source.clone()),
            )
            .await;
        let native = graphql
            .execute_json(
                "{ broken: present { summary: native { rows { id } total } } }",
                Context::new(source.clone()),
            )
            .await;
        assert_eq!(response["data"], json!({"broken": {"summary": null}}));
        assert_eq!(response["data"], native["data"]);
        let errors = |response: &Value| {
            response["errors"].as_array().unwrap().iter().map(|error| {
            json!({"message": error["message"], "path": error["path"], "extensions": error["extensions"]})
        }).collect::<Vec<_>>()
        };
        assert_eq!(
            errors(&response),
            errors(&native),
            "scopes must preserve native error completion"
        );
        assert_eq!(response["errors"][0]["message"], "Internal server error");
        assert_eq!(response["errors"][0]["path"], json!(["broken", "summary"]));
        if debug {
            assert_eq!(
                response["errors"][0]["extensions"]["debugMessage"],
                "eager source failed"
            );
        } else {
            assert!(response["errors"][0].get("extensions").is_none());
        }
        assert_eq!(
            source.0.load(Ordering::SeqCst),
            2,
            "one read per field, without fallback"
        );
        assert_eq!(scopes.load(Ordering::SeqCst), 5);
        assert_eq!(
            methods.load(Ordering::SeqCst),
            2,
            "failed reads must stop before the method"
        );
    }
}

#[test]
fn eager_missing_relation_and_unknown_related_scope_are_rejected() {
    for directive in ["with", "withCount"] {
        for (arguments, expected) in [
            (String::new(), "requires the argument `relation`"),
            (
                r#"(relation: "missing")"#.to_owned(),
                "needs a relation field [missing]",
            ),
            (
                r#"(relation: "posts", scopes: ["missing"])"#.to_owned(),
                "no scope [missing] is registered for the model [Post]",
            ),
        ] {
            let lighthouse = Lighthouse::new()
                .schema_sdl(format!("type Query {{ user: User @first }} type User {{ posts: [Post!]! @hasMany loaded: Int @{directive}{arguments} @method(name: \"loaded\") }} type Post {{ id: ID! }}"))
                .method("User", "loaded", |_, _| Ok(json!(0)));
            let error = GraphQL::build(lighthouse)
                .expect_err("invalid eager configuration must fail at build time")
                .to_string();
            assert!(error.contains(expected), "{error}");
        }
    }
}

#[test]
fn prints_the_client_schema_with_generated_types() {
    let sdl = GraphQL::build(lighthouse()).unwrap().sdl();

    assert!(sdl.contains("type UserPaginator"), "{sdl}");
    assert!(sdl.contains("paginatorInfo: PaginatorInfo!"), "{sdl}");
    assert!(sdl.contains("pagedUsers(\n"), "{sdl}");
    assert!(sdl.contains("first: Int! = 1"), "{sdl}");
    assert!(!sdl.contains("@all"), "{sdl}");
}

fn build_error(sdl: &str) -> String {
    match GraphQL::build(Lighthouse::new().schema_sdl(sdl)) {
        Err(error) => error.to_string(),
        Ok(_) => panic!("the schema should be rejected: {sdl}"),
    }
}

#[test]
fn rejects_invalid_schemas_with_clear_messages() {
    assert!(build_error("type Query { a: String @nope }").contains("No directive found for `nope`"));
    assert!(build_error("type Query { a: String @async }").contains("not supported"));
    assert!(build_error("type Query { a: String @field(resolver: \"Missing\") }").contains("no resolver [Missing]"));
    assert!(build_error("type Query { a: Missing }").contains("[Missing]"));
    assert!(build_error("type Query { a: String @eq }").contains("needs a `key`"));
    assert!(
        build_error("type Query { a: A } type A { b: [A!]! @morphMany(type: BOGUS) }")
            .contains("The pagination type [BOGUS] of @morphMany is not one of PAGINATOR, SIMPLE or CONNECTION.")
    );
    assert!(
        build_error("type Query { a(x: Int @rules(apply: [\"what\"])): String }").contains("[what] is not supported")
    );
    assert!(
        build_error("type Query { a: [String] @paginate } type Subscription { b: String }").contains("Subscriptions")
    );
    assert!(build_error("type Mutation { a: String }").contains("Query type"));
    assert!(build_error("type Query { a: String").contains("Syntax error"));
    assert!(matches!(
        GraphQL::build(Lighthouse::new().schema_path("does/not/exist.graphql")),
        Err(SchemaError::Io { .. })
    ));
}

#[test]
fn loads_imports_relative_to_the_schema_file() {
    let graphql = GraphQL::build(
        Lighthouse::new()
            .schema_path(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/graphql/schema.graphql"))
            .resolver("Secret", |_| async { Ok(json!(null)) })
            .resolver("App\\GraphQL\\Queries\\Hello", |_| async { Ok(json!(null)) })
            .resolver("Ping", |_| async { Ok(json!(null)) })
            .method("User", "shout", |_, _| Ok(json!(null)))
            .scalar("Email", |_| true)
            .method("User", "postTitles", |_, _| Ok(json!(null)))
            .method("User", "postsTotal", |_, _| Ok(json!(null)))
            .resolver("Counter", |_| async { Ok(json!(null)) })
            .resolver("EchoFile", |_| async { Ok(json!(null)) })
            .resolver("AllNamed", |_| async { Ok(json!(null)) })
            .resolver("SearchAll", |_| async { Ok(json!(null)) })
            .type_resolver("NamedResolver", |_| None)
            .type_resolver("SearchResultType", |_| None)
            .complexity("Ten", |_, _| 10)
            .builder_method("minVotes", |_, _| {})
            .builder_method("orderById", |_, _| {})
            .validator("ValidatedInputValidator", |_| Vec::new())
            .validator("FieldValidator", |_| Vec::new())
            .event("PostCreated", |_, _| async { Ok(()) })
            .scope("Post", "published", |_, _| {})
            .scope("Post", "status", |_, _| {})
            .builder("MinVotes", |_, _| {})
            .search("Post", |_| async { Ok(Vec::new()) })
            .gate("admin", |_| async { Ok(true) })
            .gate("view", |_| async { Ok(true) })
            .gate("update", |_| async { Ok(true) }),
    )
    .unwrap();

    assert!(graphql.document().get("Post").is_some());
    assert!(graphql.document().get("Role").is_some());
}
// nuwave/lighthouse 574cdcfe20331cb8bb8c3a82288a3d78f9656561,
// ErrorTest::testReturnsPartialDataIfNullableFieldFails. Same Int fixture and
// literal success/fail values; native errors replace PHP exception identity.
#[tokio::test]
async fn nullable_field_failure_preserves_original_success_fixture() {
    let mut lighthouse = Lighthouse::new()
        .schema_sdl(r#"type Query { success: Int! @field(resolver: "Success") fail: Int @field(resolver: "Fail") }"#)
        .resolver("Success", |_| async { Ok(json!(1)) })
        .resolver("Fail", |_| async { Err(laravel_lighthouse::Error::internal("fail")) });
    lighthouse.settings_mut().debug = true;
    let graphql = GraphQL::build(lighthouse).unwrap();
    let response = run(&graphql, Arc::new(Memory::default()), "{ success fail }").await;
    assert_eq!(response["data"], json!({"success":1,"fail":null}));
    assert_eq!(response["errors"].as_array().unwrap().len(), 1);
    assert_eq!(response["errors"][0]["message"], "Internal server error");
    assert_eq!(response["errors"][0]["extensions"], json!({"debugMessage":"fail"}));
    assert_eq!(response["errors"][0]["path"], json!(["fail"]));
}

const S5A_USERS_SCHEMA: &str = r#"
    type User { id: ID! }
    type Query { users(where: _ @whereConditions(columns: ["id"])): [User!]! @all }
"#;

fn s5a_users_schema() -> Lighthouse {
    Lighthouse::new().schema_sdl(S5A_USERS_SCHEMA)
}

fn s5a_operator_rows() -> Arc<Memory> {
    Memory::with("users", json!([{ "id": 2 }, { "id": 4 }]))
}

fn s5a_with_operators(
    lighthouse: Lighthouse,
    change: impl Fn(&mut Vec<EnumValueDef>) + Send + Sync + 'static,
) -> Lighthouse {
    lighthouse.manipulate_ast(move |event| {
        let Kind::Enum { values } = &mut event.document.types.get_mut("SQLOperator").unwrap().kind else {
            panic!("SQLOperator should be an enum");
        };
        change(values);
        Ok(())
    })
}

fn s5a_alias(name: &str, internal: &str) -> EnumValueDef {
    EnumValueDef {
        name: name.to_owned(),
        description: None,
        directives: vec![Directive::new("enum").arg("value", internal)],
    }
}

fn s5a_reject(lighthouse: Lighthouse, fragments: &[&str]) {
    let error = GraphQL::build(lighthouse).expect_err("invalid operator configuration should fail");
    let SchemaError::Definition(message) = error else {
        panic!("{error}");
    };
    for fragment in fragments {
        assert!(message.contains(fragment), "{message}");
    }
}

fn s5a_registered_operator_schema() -> Lighthouse {
    s5a_users_schema().where_operator("DOUBLE_EQ", |column, value| {
        let value = value
            .and_then(Value::as_i64)
            .and_then(|value| value.checked_mul(2))
            .ok_or_else(|| laravel_lighthouse::Error::client("DOUBLE_EQ requires a doubling-safe integer."))?;
        Ok(Condition::eq(column, value))
    })
}

fn s5a_operator_schema() -> Lighthouse {
    s5a_registered_operator_schema()
}

#[tokio::test]
async fn registered_where_operator_translates_leaf_value() {
    let graphql = GraphQL::build(s5a_operator_schema()).expect("the advertised operator schema should build");
    assert!(graphql.sdl_sorted().contains("DOUBLE_EQ"));
    let source = Memory::with("users", json!([{ "id": 2 }, { "id": 4 }]));
    let response = run(
        &graphql,
        source,
        "{ users(where: { column: ID, operator: DOUBLE_EQ, value: 2 }) { id } }",
    )
    .await;
    println!("S5A_TRACER_RESPONSE {response}");
    assert_eq!(response, json!({ "data": { "users": [{ "id": "4" }] } }));
}

#[tokio::test]
async fn registered_where_operator_supplies_generated_enum() {
    let graphql =
        GraphQL::build(s5a_registered_operator_schema()).expect("the registered operator schema should build");
    let source = s5a_operator_rows();
    let response = run(
        &graphql,
        source,
        "{ users(where: { column: ID, operator: DOUBLE_EQ, value: 2 }) { id } }",
    )
    .await;
    println!("S5A_GENERATED_RESPONSE {response}");
    assert_eq!(response, json!({ "data": { "users": [{ "id": "4" }] } }));
    assert!(graphql.sdl_sorted().contains("DOUBLE_EQ"));
}

#[test]
fn registered_where_operators_reject_duplicate_names() {
    s5a_reject(
        s5a_registered_operator_schema().where_operator("DOUBLE_EQ", |column, value| {
            Ok(Condition::eq(column, value.cloned().unwrap_or(Value::Null)))
        }),
        &["DOUBLE_EQ", "registered more than once"],
    );
}

fn s5a_unused_operator(name: &str) -> Lighthouse {
    Lighthouse::new()
        .schema_sdl("type Query { value: Int }")
        .where_operator(name, |column, value| {
            Ok(Condition::eq(column, value.cloned().unwrap_or(Value::Null)))
        })
}

#[test]
fn registered_where_operators_reject_invalid_enum_names() {
    for name in ["", "9BAD", "BAD-NAME", "BAD NAME", " BAD", "X} enum Other { Y"] {
        s5a_reject(s5a_unused_operator(name), &["valid GraphQL enum name"]);
    }
}

#[test]
fn registered_where_operators_reject_reserved_enum_names() {
    for name in ["__PRIVATE", "true", "false", "null"] {
        s5a_reject(s5a_unused_operator(name), &[name, "reserved"]);
    }
}

#[test]
fn registered_where_operators_reject_native_names_and_internal_values() {
    for name in ["EQ", "JSON_CONTAINS", "In", "Null", "JsonLengthEq"] {
        s5a_reject(s5a_unused_operator(name), &[name, "native operator"]);
    }
}

#[test]
fn registered_where_operators_reject_native_parse_aliases() {
    for name in ["ILIKE", "ilike", "LiKe", "like"] {
        s5a_reject(s5a_unused_operator(name), &[name, "native operator"]);
    }
}

#[test]
fn registered_where_operators_reject_native_json_length_prefix() {
    for name in ["JsonLengthUnexpected", "JsonLength"] {
        s5a_reject(s5a_unused_operator(name), &[name, "native operator"]);
    }
}

#[test]
fn registered_where_operators_reject_final_ast_removal() {
    s5a_reject(
        s5a_with_operators(s5a_registered_operator_schema(), |values| {
            values.retain(|value| value.name != "DOUBLE_EQ");
        }),
        &["DOUBLE_EQ", "missing from final SQLOperator"],
    );
}

#[test]
fn registered_where_operators_reject_final_ast_remapping() {
    for target in [json!("="), json!("OTHER"), json!(7)] {
        s5a_reject(
            s5a_with_operators(s5a_registered_operator_schema(), move |values| {
                let value = values.iter_mut().find(|value| value.name == "DOUBLE_EQ").unwrap();
                value.directives.push(
                    Directive::new("enum").arg("value", async_graphql::Value::from_json(target.clone()).unwrap()),
                );
            }),
            &["DOUBLE_EQ", "must map to itself"],
        );
    }
}

#[test]
fn registered_where_operators_reject_shadowed_native_aliases() {
    for alias in ["EQ", "ILIKE", "Null", "JsonLengthHidden"] {
        s5a_reject(
            s5a_with_operators(s5a_registered_operator_schema(), move |values| {
                values.retain(|value| value.name != alias);
                values.push(s5a_alias(alias, "DOUBLE_EQ"));
            }),
            &[alias, "shadows a native operator"],
        );
    }
}

#[test]
fn registered_where_operators_reject_duplicate_final_enum_entries() {
    s5a_reject(
        s5a_with_operators(s5a_registered_operator_schema(), |values| {
            let value = values.iter().find(|value| value.name == "DOUBLE_EQ").unwrap().clone();
            values.push(value);
        }),
        &["DOUBLE_EQ", "more than once in final SQLOperator"],
    );
}

#[tokio::test]
async fn registered_where_operator_alias_and_default_controls() {
    let graphql = GraphQL::build(s5a_with_operators(
        s5a_registered_operator_schema()
            .where_operator("ZZ_EQ", |_, _| {
                Err(laravel_lighthouse::Error::client("unused operator"))
            })
            .where_operator("AA_EQ", |_, _| {
                Err(laravel_lighthouse::Error::client("unused operator"))
            }),
        |values| {
            for (name, internal) in [("TWICE", "DOUBLE_EQ"), ("PLAIN_EQ", "=")] {
                values.push(s5a_alias(name, internal));
            }
        },
    ))
    .unwrap();

    let operator = graphql.document().types.get("SQLOperator").unwrap();
    let Kind::Enum { values } = &operator.kind else {
        panic!("operator enum")
    };
    let names: Vec<_> = values
        .iter()
        .filter(|value| ["AA_EQ", "DOUBLE_EQ", "ZZ_EQ"].contains(&value.name.as_str()))
        .map(|value| value.name.as_str())
        .collect();
    assert_eq!(names, ["AA_EQ", "DOUBLE_EQ", "ZZ_EQ"]);
    let source = s5a_operator_rows();
    let response = run(
        &graphql,
        source,
        "{
        native: users(where: { column: ID, operator: EQ, value: 2 }) { id }
        defaulted: users(where: { column: ID, value: 2 }) { id }
        nativeAlias: users(where: { column: ID, operator: PLAIN_EQ, value: 2 }) { id }
        customAlias: users(where: { column: ID, operator: TWICE, value: 2 }) { id }
        omitted: users { id }
        explicitNull: users(where: null) { id }
    }",
    )
    .await;
    assert_eq!(
        response,
        json!({"data": {
            "native": [{"id":"2"}], "defaulted": [{"id":"2"}], "nativeAlias": [{"id":"2"}],
            "customAlias": [{"id":"4"}], "omitted": [{"id":"2"},{"id":"4"}], "explicitNull": [{"id":"2"},{"id":"4"}]
        }})
    );
}

#[test]
fn registered_where_operator_does_not_activate_unused_schemas() {
    let plain = GraphQL::build(Lighthouse::new().schema_sdl("type Query { value: Int }")).unwrap();
    for name in ["DOUBLE_EQ", "_", "True", "double_eq"] {
        let graphql = GraphQL::build(s5a_unused_operator(name)).unwrap();
        assert_eq!(graphql.sdl_sorted(), plain.sdl_sorted());
        assert!(!graphql.document().types.contains_key("SQLOperator"));
        GraphQL::build(graphql.lighthouse().clone()).expect("a cloned validated registration should build again");
    }
}

#[tokio::test]
async fn registered_where_operator_source_enum_and_registration_scope_controls() {
    let schema = |internal: &str| {
        format!(
            r#"
        enum SQLOperator {{ EQ @enum(value: "=") GTE @enum(value: ">=") DOUBLE_EQ @enum(value: "{internal}") ILIKE @enum(value: "=") }}
        type User {{ id: ID! }}
        type Query {{ users(where: _ @whereConditions(columns: ["id"])): [User!]! @all }}
    "#
        )
    };
    for (lighthouse, expected) in [
        (Lighthouse::new().schema_sdl(schema("=")), "2"),
        (s5a_registered_operator_schema().schema_sdl(schema("DOUBLE_EQ")), "4"),
    ] {
        let graphql = GraphQL::build(lighthouse).unwrap();
        let source = s5a_operator_rows();
        let response = run(
            &graphql,
            source,
            "{ users(where: { column: ID, operator: DOUBLE_EQ, value: 2 }) { id } }",
        )
        .await;
        assert_eq!(response, json!({"data":{"users":[{"id":expected}]}}));
    }
    s5a_reject(
        s5a_registered_operator_schema().schema_sdl(schema("=")),
        &["DOUBLE_EQ", "must map to itself"],
    );
}

#[tokio::test]
async fn registered_where_operator_runtime_value_and_error_controls() {
    let graphql = GraphQL::build(s5a_with_operators(
        s5a_registered_operator_schema().where_operator("OPTION_EQ", |column, value| {
            Ok(Condition::eq(
                column,
                match value {
                    None => json!(2),
                    Some(Value::Null) => json!(4),
                    Some(value) => value.clone(),
                },
            ))
        }),
        |values| values.push(s5a_alias("UNKNOWN_TOKEN", "UNREGISTERED_INTERNAL")),
    ))
    .unwrap();
    let source = s5a_operator_rows;
    let response = run(
        &graphql,
        source(),
        "{
        literal: users(where: {column: ID, operator: DOUBLE_EQ, value: 2}) {id}
        missing: users(where: {column: ID, operator: OPTION_EQ}) {id}
        explicitNull: users(where: {column: ID, operator: OPTION_EQ, value: null}) {id}
    }",
    )
    .await;
    assert_eq!(
        response,
        json!({"data":{"literal":[{"id":"4"}],"missing":[{"id":"2"}],"explicitNull":[{"id":"4"}]}})
    );
    let aliased = GraphQL::build(s5a_with_operators(s5a_registered_operator_schema(), |values| {
        values.push(s5a_alias("TWICE", "DOUBLE_EQ"));
    }))
    .unwrap();
    for (graphql, operator) in [(&graphql, "DOUBLE_EQ"), (&aliased, "TWICE")] {
        let request = laravel_lighthouse::Request::new(
            "query($where: QueryUsersWhereWhereConditions) {users(where: $where) {id}}",
        )
        .variables(laravel_lighthouse::Variables::from_json(
            json!({"where":{"column":"ID","operator":operator,"value":2}}),
        ));
        let response = graphql.execute_json(request, Context::new(source())).await;
        assert_eq!(response, json!({"data":{"users":[{"id":"4"}]}}));
    }
    for (predicate, message) in [
        ("column: ID, operator: BOGUS, value: 2", "BOGUS"),
        (
            "column: ID, operator: UNKNOWN_TOKEN, value: 2",
            "The operator UNREGISTERED_INTERNAL is not supported.",
        ),
        (
            "column: ID, operator: DOUBLE_EQ, value: \"bad\"",
            "DOUBLE_EQ requires a doubling-safe integer.",
        ),
        (
            "column: ID, operator: DOUBLE_EQ, value: null",
            "DOUBLE_EQ requires a doubling-safe integer.",
        ),
        (
            "column: ID, operator: DOUBLE_EQ",
            "DOUBLE_EQ requires a doubling-safe integer.",
        ),
        ("column: NOPE, operator: DOUBLE_EQ, value: 2", "NOPE"),
    ] {
        let response = run(&graphql, source(), &format!("{{users(where: {{{predicate}}}) {{id}}}}")).await;
        assert!(response["data"].is_null(), "{response}");
        assert!(
            response["errors"].as_array().is_some_and(|errors| errors
                .iter()
                .any(|error| error["message"].as_str().is_some_and(|text| text.contains(message)))),
            "{response}"
        );
    }
}

#[tokio::test]
async fn registered_where_operator_instance_and_handler_controls() {
    let first = GraphQL::build(s5a_registered_operator_schema()).unwrap();
    let second =
        GraphQL::build(s5a_users_schema().where_operator("DOUBLE_EQ", |column, _| Ok(Condition::eq(column, 2))))
            .unwrap();
    let query = "{users(where: {column: ID, operator: DOUBLE_EQ, value: 2}) {id}}";
    for (graphql, expected) in [(&first, "4"), (&second, "2"), (&first, "4")] {
        let response = run(graphql, s5a_operator_rows(), query).await;
        assert_eq!(response, json!({"data":{"users":[{"id":expected}]}}));
    }
    let plain = GraphQL::build(s5a_users_schema()).unwrap();
    let response = run(&plain, s5a_operator_rows(), query).await;
    assert!(
        response["data"].is_null()
            && response["errors"][0]["message"]
                .as_str()
                .is_some_and(|message| message.contains("DOUBLE_EQ")),
        "{response}"
    );
    let handled = GraphQL::build(Lighthouse::new().schema_sdl(
        "type User {id: ID!} type Query {users(where: _ @whereConditions(columns: [\"id\"], handler: \"Existing\")): [User!]! @all}",
    ).where_operator("DOUBLE_EQ", |_, _| Err(laravel_lighthouse::Error::client("leaf callback must not run")))
      .builder_method("Existing", |query, value| { query.where_eq(value["column"].as_str().unwrap(), value["value"].clone()); })).unwrap();
    let response = run(&handled, s5a_operator_rows(), query).await;
    assert_eq!(response, json!({"data":{"users":[{"id":"2"}]}}));
}
