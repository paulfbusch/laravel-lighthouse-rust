//! `@cache`, `@cacheKey` and `@clearCache`: caching field results in the application cache.
//!
//! Every key includes version counters for the parent type, the parent record and the field. `@clearCache` bumps
//! a counter, which retires every key built with the old value without needing cache tags.

use serde_json::Value as Json;

use super::plan::{CacheSpec, FieldPlan};
use super::resolve::Shared;
use crate::datasource::{Context, Row};
use crate::error::{Error, Result};
use crate::schema::{Directive, HasDirectives};

fn tag_key(tag: &str) -> String {
    format!("lighthouse:cache-version:{tag}")
}

async fn version(context: &Context, tag: &str) -> Result<i64> {
    Ok(context
        .source()
        .cache_get(tag_key(tag))
        .await?
        .and_then(|value| value.as_i64())
        .unwrap_or(0))
}

/// The field of a type that identifies its records in cache keys: the one with `@cacheKey`, or `id`.
fn key_field(shared: &Shared, type_name: &str) -> String {
    shared
        .document
        .get(type_name)
        .and_then(|ty| ty.fields().iter().find(|field| field.has_directive("cacheKey")))
        .map_or_else(|| "id".to_owned(), |field| field.name.clone())
}

fn text(value: &Json) -> String {
    match value {
        Json::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// The cache key of a field resolution.
pub(crate) async fn key(
    shared: &Shared,
    plan: &FieldPlan,
    cache: &CacheSpec,
    context: &Context,
    root: Option<&Row>,
    args: &Row,
) -> Result<String> {
    let parent = &plan.parent;
    let id = root
        .and_then(|row| row.get(&key_field(shared, parent)))
        .map(text)
        .unwrap_or_default();

    let mut key = format!("lighthouse:{parent}:{id}:{}", plan.field.name);
    if !args.is_empty() {
        key.push(':');
        key.push_str(&serde_json::to_string(args).map_err(Error::internal)?);
    }
    // Ignore entries stored before key filters were part of the cache identity.
    if plan.has_where_key {
        key.push_str(":whereKey");
    }
    if cache.private {
        let user = context
            .user()
            .and_then(|user| user.attributes().get("id"))
            .map(text)
            .unwrap_or_else(|| "guest".to_owned());
        key.push_str(&format!(":auth:{user}"));
    }

    let tags = [
        parent.clone(),
        format!("{parent}:{id}"),
        format!("{parent}:{id}:{}", plan.field.name),
    ];
    for tag in tags {
        key.push_str(&format!(":v{}", version(context, &tag).await?));
    }

    Ok(key)
}

fn path_value<'a>(row: &'a Json, path: &str) -> Option<&'a Json> {
    path.split('.').try_fold(row, |value, segment| value.get(segment))
}

/// Retire cached results for `@clearCache(type: ..., idSource: ..., field: ...)` after a mutation.
pub(crate) async fn clear(
    shared: &Shared,
    directive: &Directive,
    context: &Context,
    args: &Row,
    result: &Json,
) -> Result<()> {
    let _ = shared;
    let Some(type_name) = directive.string("type") else {
        return Ok(());
    };

    let id_source = directive.args.get("idSource").cloned().map(super::value::to_json);
    let ids: Vec<String> = match &id_source {
        None | Some(Json::Null) => Vec::new(),
        Some(source) => {
            let found = if let Some(path) = source.get("argument").and_then(Json::as_str) {
                path_value(&Json::Object(args.clone()), path).cloned()
            } else if let Some(path) = source.get("field").and_then(Json::as_str) {
                path_value(result, path).cloned()
            } else {
                None
            };
            match found {
                Some(Json::Array(items)) => items.iter().map(text).collect(),
                Some(Json::Null) | None => Vec::new(),
                Some(value) => vec![text(&value)],
            }
        }
    };

    let field = directive.string("field");
    let tags: Vec<String> = match (ids.is_empty(), field) {
        (true, _) => vec![type_name.to_owned()],
        (false, None) => ids.iter().map(|id| format!("{type_name}:{id}")).collect(),
        (false, Some(field)) => ids.iter().map(|id| format!("{type_name}:{id}:{field}")).collect(),
    };

    for tag in tags {
        context.source().cache_increment(tag_key(&tag)).await?;
    }

    Ok(())
}
