//! Running a field: guards, throttling, the argument pipeline, authorization and the resolver itself.

use std::sync::Arc;
use std::time::Duration;

use async_graphql::dataloader::DataLoader;
use base64::Engine as _;
use serde_json::{Map, Value as Json, json};

use super::args::{BuilderArgs, builder_args, collect_rules, finalize, inject, prepare, transform};
use super::loader::{AggregateBatch, AggregateKey, Batch, BatchLoader, KeyValue, PivotRows, RelationKey, load_related};
use super::plan::{FieldPlan, ModelRef, MorphTo, Relation, Resolver};
use super::value::Enums;
use crate::datasource::{Context, Mutation, MutationOutput, Row};
use crate::error::{Error, Result};
use crate::query::{Aggregate, Condition, QuerySpec, Trashed};
use crate::registry::{GateCheck, Lighthouse, ResolveInfo};
use crate::schema::Pagination;
use crate::schema::{Directive, Document, HasDirectives, PaginationKind};

/// State shared by every resolver of a schema.
pub(crate) struct Shared {
    #[cfg(feature = "laravel")]
    pub(crate) enhancement: Arc<super::enhancement::State>,
    pub(crate) document: Document,
    pub(crate) enums: Enums,
    pub(crate) lighthouse: Lighthouse,
    /// Every relation field, by parent type and field name.
    pub(crate) relations: std::collections::HashMap<(String, String), Relation>,
}

impl Shared {
    /// The relation field `name` of a type.
    pub(crate) fn relation(&self, type_name: &str, name: &str) -> Option<&Relation> {
        self.relations.get(&(type_name.to_owned(), name.to_owned()))
    }
}

/// The inputs of one field resolution.
pub(crate) struct Call<'a> {
    pub(crate) context: &'a Context,
    pub(crate) loader: Option<&'a DataLoader<BatchLoader>>,
    pub(crate) root: Option<&'a Row>,
    pub(crate) args: Row,
}

/// Keep immutable processed inputs alive for finishing and escaped resolver info.
/// Eligible callbacks share this owner instead of copying both payloads into a snapshot.
// Keep the existing native inputs inline; boxing would add an allocation to non-enhancement paths.
#[allow(clippy::large_enum_variant)]
enum Prepared {
    Owned(BuilderArgs, Row),
    #[cfg(feature = "laravel")]
    Enhancement(Arc<super::enhancement::Snapshot>),
}

impl Prepared {
    fn new(_shared: &Shared, _plan: &FieldPlan, builder: BuilderArgs, args: Row) -> Self {
        #[cfg(feature = "laravel")]
        if _plan.enhancement {
            return Self::Enhancement(Arc::new(super::enhancement::Snapshot::capture(
                &_shared.enhancement,
                builder,
                args,
            )));
        }
        Self::Owned(builder, args)
    }

    fn builder(&self) -> &BuilderArgs {
        match self {
            Self::Owned(builder, _) => builder,
            #[cfg(feature = "laravel")]
            Self::Enhancement(snapshot) => &snapshot.builder,
        }
    }

    fn args(&self) -> &Row {
        match self {
            Self::Owned(_, args) => args,
            #[cfg(feature = "laravel")]
            Self::Enhancement(snapshot) => &snapshot.args,
        }
    }

    #[cfg(feature = "laravel")]
    fn enhancement(&self) -> Option<&Arc<super::enhancement::Snapshot>> {
        match self {
            Self::Owned(..) => None,
            Self::Enhancement(snapshot) => Some(snapshot),
        }
    }
}

/// Resolve a field to JSON, which the caller converts into a GraphQL value of the field's type.
pub(crate) async fn run(shared: &Shared, plan: &FieldPlan, call: Call<'_>) -> Result<Json> {
    if plan.simple
        && let Resolver::Attribute(attribute) = &plan.resolver
    {
        return Ok(call
            .root
            .and_then(|root| path_value(root, attribute))
            .cloned()
            .unwrap_or(Json::Null));
    }

    let context = call.context;

    if let Some(guards) = &plan.guards
        && context.user().is_none()
    {
        return Err(Error::Authentication { guards: guards.clone() });
    }

    if let Some(throttle) = &plan.throttle {
        check_throttle(plan, throttle, context).await?;
    }

    let document = &shared.document;
    let mut args = call.args;
    if plan.has_where_key {
        let parent = plan.is_keyed_mutation().then_some(plan.model_type.as_str());
        super::args::coerce_filters(document, &plan.field.args, &mut args, parent, &mut Vec::new())?;
    }
    prepare(
        document,
        &shared.enums,
        &plan.field.args,
        &mut args,
        plan.trim,
        plan.empty_to_null,
    );

    if plan.has_rules || plan.validator.is_some() {
        let mut rules = Vec::new();
        collect_rules(
            &shared.lighthouse,
            document,
            &plan.field.args,
            &args,
            "",
            plan.has_where_key,
            &mut rules,
        )?;
        if let Some(name) = &plan.validator
            && let Some(validator) = shared.lighthouse.validators.get(name)
        {
            rules.extend(super::args::validator_rules(validator.as_ref(), &args, "")?);
        }
        if !rules.is_empty() {
            context.source().validate(rules, args.clone()).await?;
        }
    }

    if plan.has_hash {
        transform(document, &plan.field.args, &mut args, context.source().as_ref()).await?;
    }

    super::uploads::store(document, &plan.field.args, &mut args, context).await?;

    inject(&mut args, &plan.injects, context);

    let mut builder = builder_args(document, plan, &args)?;
    // Keep filters that @spread, @rename or @drop can hide in the final arguments.
    let cache_args = (plan.has_where_key && plan.cache.is_some()).then(|| args.clone());

    if let Some(relation) = &plan.where_auth
        && let Some(found) = shared.relation(&plan.model_type, relation)
    {
        let user_key = context
            .user()
            .and_then(|user| user.attributes().get(&found.related.key).cloned())
            .unwrap_or(Json::Null);
        let condition = json!({ "column": found.related.key, "operator": "=", "value": user_key });
        builder.conditions.push(super::conditions::has(
            shared,
            &plan.model_type,
            relation,
            Some(&condition),
            crate::query::Operator::Ge,
            1,
        )?);
    }
    let (final_args, nested) = if plan.is_mutation() {
        super::nested::split(shared, &plan.model_type, &plan.field.args, args)?
    } else {
        (finalize(document, &plan.field.args, args), Vec::new())
    };

    let prepared = Prepared::new(shared, plan, builder, final_args);
    let builder = prepared.builder();
    let final_args = prepared.args();

    let mut root = call.root.cloned();
    if !plan.withs.is_empty()
        && let Some(row) = root.as_mut()
    {
        super::eager::load_withs(shared, context, &plan.parent, &plan.withs, row).await?;
    }
    let root = root.as_ref();

    let mut authorized = Vec::new();
    for can in plan.cans.iter().filter(|can| !can.bool("resolved").unwrap_or(false)) {
        let outcome = authorize(shared, plan, can, context, final_args, root, builder, None).await;
        if let Ok(Some(keys)) = outcome {
            authorized.push(keys);
        } else if let Some(value) = can_outcome(can, outcome)? {
            return Ok(value);
        }
    }

    if plan.middleware.is_empty() {
        return finish(
            shared,
            plan,
            call.loader,
            ResolvedCall {
                context,
                root,
                args: final_args,
                cache_args: cache_args.as_ref(),
                authorized: &authorized,
                #[cfg(feature = "laravel")]
                enhancement: prepared.enhancement(),
                parent_type: &plan.parent,
                field_name: &plan.field.name,
            },
            builder,
            nested,
        )
        .await;
    }

    let info = ResolveInfo::new(
        root.cloned(),
        final_args.clone(),
        context.clone(),
        plan.parent.as_str(),
        plan.field.name.as_str(),
    );
    let mut next = crate::schema::extensions::Next::new(move |info| {
        Box::pin(async move {
            if info.args != *prepared.args() {
                return Err(Error::client("Field middleware cannot change processed arguments."));
            }
            // The field identity always comes from the plan, never from the forwarded info.
            let resolved = ResolvedCall {
                context: &info.context,
                root: info.root.as_ref(),
                args: &info.args,
                cache_args: cache_args.as_ref(),
                authorized: &authorized,
                #[cfg(feature = "laravel")]
                enhancement: prepared.enhancement(),
                parent_type: &plan.parent,
                field_name: &plan.field.name,
            };
            finish(shared, plan, call.loader, resolved, prepared.builder(), nested).await
        })
    });
    for middleware in plan.middleware.iter().rev() {
        next = crate::schema::extensions::Next::new(move |info| middleware(info, next));
    }
    next.run(info).await
}

/// The rows checked by a same-model @canFind or @canQuery before a keyed write.
struct AuthorizedKeys {
    ids: Vec<Json>,
    by_query: bool,
}

#[derive(Clone, Copy)]
struct ResolvedCall<'a> {
    context: &'a Context,
    root: Option<&'a Row>,
    args: &'a Row,
    cache_args: Option<&'a Row>,
    authorized: &'a [AuthorizedKeys],
    #[cfg(feature = "laravel")]
    enhancement: Option<&'a Arc<super::enhancement::Snapshot>>,
    parent_type: &'a str,
    field_name: &'a str,
}

async fn finish(
    shared: &Shared,
    plan: &FieldPlan,
    loader: Option<&DataLoader<BatchLoader>>,
    call: ResolvedCall<'_>,
    builder: &BuilderArgs,
    nested: Vec<super::nested::NestedOp>,
) -> Result<Json> {
    let context = call.context;
    let root = call.root;
    let final_args = call.args;
    let cache_key = match &plan.cache {
        Some(cache) => Some(
            super::cache::key(
                shared,
                plan,
                cache,
                context,
                root,
                call.cache_args.unwrap_or(final_args),
            )
            .await?,
        ),
        None => None,
    };
    if let Some(key) = &cache_key
        && let Some(hit) = context.source().cache_get(key.clone()).await?
    {
        return Ok(hit);
    }

    let mut result = if plan.is_mutation() {
        let work = async {
            let target = if plan.is_keyed_mutation() {
                let Some(query) = keyed_target(shared, plan, call, builder, !nested.is_empty()).await? else {
                    return Ok(empty_selection(plan));
                };
                Some(query)
            } else {
                None
            };
            let mut attributes = final_args.clone();
            let after = super::nested::apply_before(shared, context, &plan.model_type, nested, &mut attributes).await?;
            let result = resolve(
                shared,
                plan,
                loader,
                ResolvedCall {
                    args: &attributes,
                    ..call
                },
                builder,
                target,
            )
            .await?;
            match &result {
                Json::Array(rows) if !after.is_empty() => {
                    for row in rows {
                        super::nested::apply_after(shared, context, &plan.model_type, row, after.clone()).await?;
                    }
                }
                row => super::nested::apply_after(shared, context, &plan.model_type, row, after).await?,
            }
            Ok(result)
        };
        context.source().transaction(Box::pin(work)).await?
    } else {
        resolve(shared, plan, loader, call, builder, None).await?
    };

    for can in plan.cans.iter().filter(|can| can.bool("resolved").unwrap_or(false)) {
        let outcome = authorize(shared, plan, can, context, final_args, root, builder, Some(&result)).await;
        if let Some(value) = can_outcome(can, outcome)? {
            return Ok(value);
        }
    }

    if plan.global_id && !result.is_null() {
        result = Json::String(encode_global_id(&plan.parent, &result));
    }

    if !plan.lazy_loads.is_empty() {
        super::eager::lazy_load(shared, context, &plan.model_type, &plan.lazy_loads, &mut result).await?;
    }

    if let (Some(key), Some(cache)) = (cache_key, &plan.cache) {
        context
            .source()
            .cache_put(key, result.clone(), cache.max_age.map(Duration::from_secs))
            .await?;
    }

    for directive in &plan.clear_caches {
        super::cache::clear(shared, directive, context, final_args, &result).await?;
    }

    for event in &plan.events {
        if let Some(listener) = shared.lighthouse.events.get(event) {
            listener(result.clone(), context.clone()).await?;
        }
    }

    Ok(result)
}

/// Apply a `@can*` directive's `action` to a failed check: pass the error on, report it as unauthorized, or
/// return the `returnValue` instead.
fn can_outcome<T>(can: &Directive, outcome: Result<T>) -> Result<Option<Json>> {
    let Err(error) = outcome else {
        return Ok(None);
    };

    match can.string("action").unwrap_or("EXCEPTION_PASS") {
        "EXCEPTION_NOT_AUTHORIZED" => Err(Error::Authorization(None)),
        "RETURN_VALUE" => Ok(Some(
            can.args
                .get("returnValue")
                .cloned()
                .map_or(Json::Null, super::value::to_json),
        )),
        _ => Err(error),
    }
}

async fn check_throttle(plan: &FieldPlan, throttle: &Directive, context: &Context) -> Result<()> {
    if throttle.has("name") {
        return Err(Error::internal(
            "named rate limiters are not supported by @throttle in laravel-lighthouse yet",
        ));
    }

    let max = throttle
        .int("maxAttempts")
        .and_then(|max| u32::try_from(max).ok())
        .unwrap_or(60);
    let decay_minutes = throttle.float("decayMinutes").unwrap_or(1.0);
    let prefix = throttle.string("prefix").unwrap_or_default();
    let key = format!("lighthouse:throttle:{prefix}{}", context.ip().unwrap_or_default());
    let decay = Duration::from_secs_f64((decay_minutes * 60.0).max(0.001));

    if context.source().throttle(key, max.max(1), decay).await? {
        Ok(())
    } else {
        Err(Error::RateLimit(plan.reference()))
    }
}

/// Apply the builder arguments, field-level conditions, scopes, a custom builder and searches to a model query.
async fn model_query(
    shared: &Shared,
    plan: &FieldPlan,
    model: &ModelRef,
    builder: &BuilderArgs,
    final_args: &Row,
    with_field_constraints: bool,
) -> Result<QuerySpec> {
    let lighthouse = &shared.lighthouse;
    let mut spec = QuerySpec::table(model.table.clone());

    if with_field_constraints {
        spec.conditions.extend(plan.field_conditions.iter().cloned());
    }
    spec.conditions.extend(builder.conditions.iter().cloned());

    for keys in &builder.key_sets {
        spec.filter(Condition::is_in(model.key.clone(), keys.clone()));
    }

    spec.orders.extend(builder.orders.iter().cloned());
    if with_field_constraints {
        spec.orders.extend(plan.field_orders.iter().cloned());
    }
    spec.limit = builder.limit;

    let scopes = plan
        .scopes
        .iter()
        .map(|name| (name.clone(), Json::Null))
        .chain(builder.scopes.iter().cloned());

    for (name, value) in scopes {
        let scope = lighthouse
            .scopes
            .get(&(model.name.clone(), name.clone()))
            .ok_or_else(|| Error::internal(format!("no scope [{name}] is registered for [{}]", model.name)))?;
        scope(&mut spec, &value);
    }

    if let Some(name) = &plan.builder
        && let Some(custom) = lighthouse.builders.get(name)
    {
        custom(&mut spec, final_args);
    }

    for terms in &builder.searches {
        let search = lighthouse
            .searches
            .get(&model.name)
            .ok_or_else(|| Error::internal(format!("no search is registered for [{}]", model.name)))?;
        let keys = search(terms.clone()).await?;
        spec.filter(Condition::is_in(model.key.clone(), keys));
    }

    let builder_methods = if with_field_constraints {
        plan.field_builders
            .iter()
            .chain(builder.builder_methods.iter())
            .collect::<Vec<_>>()
    } else {
        builder.builder_methods.iter().collect()
    };
    for (method, value) in builder_methods {
        let apply = lighthouse
            .builder_methods
            .get(method)
            .ok_or_else(|| Error::internal(format!("no builder method [{method}] is registered")))?;
        apply(&mut spec, value);
    }

    let model_type = if model.name == plan.model.name {
        plan.model_type.as_str()
    } else {
        model.name.as_str()
    };
    for conditions in &builder.where_conditions {
        match conditions {
            super::args::WhereConditions::Handler { value, name } => {
                let apply = lighthouse
                    .builder_methods
                    .get(name)
                    .ok_or_else(|| Error::internal(format!("no builder method [{name}] is registered")))?;
                apply(&mut spec, value);
            }
            super::args::WhereConditions::BuiltIn { value, relation } => {
                let condition = super::conditions::where_conditions(shared, model_type, value, relation.as_deref())?;
                spec.filter(condition);
            }
        }
    }

    // Ordering, limits and global scopes alone must not select rows to modify.
    if plan.is_keyed_mutation() && spec.conditions.iter().all(unrestricted) {
        return Err(Error::client("Would modify all models, use an argument to filter."));
    }

    apply_global_scopes(lighthouse, model, &mut spec, builder.trashed, &builder.without_scopes);
    if model.table == plan.model.table {
        mutation_visibility(plan, builder, &mut spec);
    }

    Ok(spec)
}

/// Empty condition groups and empty exclusion lists compile to true.
fn unrestricted(condition: &Condition) -> bool {
    match condition {
        Condition::All(items) => items.iter().all(unrestricted),
        Condition::Any(items) => items.iter().any(unrestricted),
        Condition::In {
            values, negate: true, ..
        } => values.is_empty(),
        Condition::JsonContains {
            value: Json::Array(items),
            ..
        } => items.is_empty(),
        _ => false,
    }
}

/// Authorization must see the same soft-deleted rows as the write.
fn mutation_visibility(plan: &FieldPlan, builder: &BuilderArgs, query: &mut QuerySpec) {
    match plan.resolver {
        Resolver::ForceDelete if builder.trashed.is_none() => query.trashed = Trashed::With,
        Resolver::Restore => query.trashed = Trashed::Only,
        _ => {}
    }
}

/// Apply a model's global scopes and its soft delete scope, except the ones an argument turned off.
pub(crate) fn apply_global_scopes(
    lighthouse: &Lighthouse,
    model: &ModelRef,
    spec: &mut QuerySpec,
    trashed: Option<Trashed>,
    without: &[String],
) {
    spec.trashed = trashed.unwrap_or_default();
    let disabled = |name: &str| {
        without
            .iter()
            .any(|candidate| candidate == name || candidate.rsplit('\\').next() == Some(name))
    };

    if spec.trashed == Trashed::Without && disabled("SoftDeletingScope") {
        spec.trashed = Trashed::With;
    }

    for (name, scope) in lighthouse.global_scopes.get(&model.name).into_iter().flatten() {
        if !disabled(name) {
            scope(spec);
        }
    }
}

fn rows_json(rows: Vec<Row>) -> Json {
    Json::Array(rows.into_iter().map(Json::Object).collect())
}

fn single(rows: Vec<Row>) -> Json {
    rows.into_iter().next().map_or(Json::Null, Json::Object)
}

fn empty_selection(plan: &FieldPlan) -> Json {
    if plan.field.ty.is_list() {
        Json::Array(Vec::new())
    } else {
        Json::Null
    }
}

fn selected_keys<'a>(rows: impl Iterator<Item = &'a Row>, key: &str) -> Result<Vec<Json>> {
    rows.map(|row| row.get(key).filter(|id| !id.is_null()).cloned())
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| Error::internal("Selected row has no primary key."))
}

/// Select inside the transaction before any nested writes. Bulk UPDATE and DELETE
/// do not carry a SELECT's limit or offset, so pin those writes to the selected keys.
async fn keyed_target(
    shared: &Shared,
    plan: &FieldPlan,
    call: ResolvedCall<'_>,
    builder: &BuilderArgs,
    nested: bool,
) -> Result<Option<QuerySpec>> {
    if builder.selects_nothing() {
        return Ok(None);
    }

    let mut query = model_query(shared, plan, &plan.model, builder, call.args, true).await?;
    let key = &plan.model.key;
    for checked in call.authorized {
        if checked.ids.is_empty() {
            return Ok(None);
        }
        query.filter(Condition::is_in(key, checked.ids.clone()));
        if checked.by_query {
            // The gate already selected this page. A changed sort order must not select different rows.
            query.limit = None;
            query.offset = None;
        }
    }
    if nested || query.limit.is_some() || query.offset.is_some() {
        let rows = call.context.source().select(query.clone()).await?;
        if rows.is_empty() {
            return Ok(None);
        }
        query.filter(Condition::is_in(key, selected_keys(rows.iter(), key)?));
        query.limit = None;
        query.offset = None;
    }
    Ok(Some(query))
}

#[allow(clippy::too_many_arguments)]
async fn resolve(
    shared: &Shared,
    plan: &FieldPlan,
    loader: Option<&DataLoader<BatchLoader>>,
    call: ResolvedCall<'_>,
    builder: &BuilderArgs,
    target: Option<QuerySpec>,
) -> Result<Json> {
    let context = call.context;
    let root = call.root;
    let final_args = call.args;
    let source = context.source();
    let model = &plan.model;

    match &plan.resolver {
        Resolver::Attribute(attribute) => Ok(root
            .and_then(|root| path_value(root, attribute))
            .cloned()
            .unwrap_or(Json::Null)),
        Resolver::Method(name) => {
            let lighthouse = &shared.lighthouse;
            let method = lighthouse
                .methods
                .get(&(plan.parent.clone(), name.clone()))
                .or_else(|| {
                    let parent_model = super::plan::model_for_type(&shared.document, lighthouse, &plan.parent);
                    lighthouse.methods.get(&(parent_model.name, name.clone()))
                })
                .ok_or_else(|| Error::internal(format!("no method [{name}] is registered")))?;
            let empty = Map::new();
            method(root.unwrap_or(&empty), final_args)
        }
        Resolver::Custom(resolver) | Resolver::CustomPaginate(_, resolver) => {
            let pagination = if let Resolver::CustomPaginate(pagination, _) = &plan.resolver {
                Some((pagination, page_args(pagination, final_args)?.0))
            } else {
                None
            };
            let info = ResolveInfo::new(
                root.cloned(),
                final_args.clone(),
                context.clone(),
                call.parent_type,
                call.field_name,
            );
            #[cfg(feature = "laravel")]
            let info = {
                let mut info = info;
                info.enhancement = call.enhancement.cloned();
                info
            };
            let value = resolver(info).await?;
            if let Some((pagination, 0)) = pagination {
                let total = if pagination.kind == PaginationKind::Simple {
                    0
                } else {
                    let info = if pagination.kind == PaginationKind::Connection {
                        "pageInfo"
                    } else {
                        "paginatorInfo"
                    };
                    value[info]["total"]
                        .as_u64()
                        .or_else(|| value[info]["total"].as_str().and_then(|total| total.parse().ok()))
                        .ok_or_else(|| Error::internal("Custom paginator result requires a non-negative total."))?
                };
                return paginate_rows(context, Vec::new(), total, pagination, final_args);
            }
            Ok(value)
        }
        Resolver::Auth => Ok(context
            .user()
            .map_or(Json::Null, |user| Json::Object(user.attributes().clone()))),
        Resolver::All => {
            let spec = model_query(shared, plan, model, builder, final_args, true).await?;
            Ok(rows_json(source.select(spec).await?))
        }
        Resolver::First => {
            let mut spec = model_query(shared, plan, model, builder, final_args, true).await?;
            spec.limit(1);
            Ok(single(source.select(spec).await?))
        }
        Resolver::Find => {
            let mut spec = model_query(shared, plan, model, builder, final_args, true).await?;
            spec.limit(2);
            let rows = source.select(spec).await?;
            if rows.len() > 1 {
                return Err(Error::client("The query returned more than one result."));
            }
            Ok(single(rows))
        }
        Resolver::Paginate(pagination) => {
            let spec = model_query(shared, plan, model, builder, final_args, true).await?;
            paginate(context, spec, pagination, final_args).await
        }
        Resolver::Count {
            relation,
            column,
            distinct,
        } => {
            let function = if *distinct {
                Aggregate::CountDistinct
            } else {
                Aggregate::Count
            };
            aggregate(
                shared,
                plan,
                context,
                loader,
                root,
                final_args,
                builder,
                relation.as_ref(),
                function,
                column,
            )
            .await
        }
        Resolver::Aggregate {
            relation,
            column,
            function,
        } => {
            aggregate(
                shared,
                plan,
                context,
                loader,
                root,
                final_args,
                builder,
                relation.as_ref(),
                *function,
                column,
            )
            .await
        }
        Resolver::Relation(relation, pagination) => {
            relation_field(
                shared,
                plan,
                context,
                loader,
                root,
                final_args,
                builder,
                relation,
                pagination.as_ref(),
            )
            .await
        }
        Resolver::Create => {
            let output = mutate_one(
                context,
                Mutation::Create {
                    table: model.table.clone(),
                    key: model.key.clone(),
                    values: final_args.clone(),
                },
            )
            .await?;
            Ok(output.map_or(Json::Null, Json::Object))
        }
        Resolver::CreateMany | Resolver::UpdateMany | Resolver::UpsertMany(_) => {
            let items = list_argument(final_args, &plan.reference())?;
            let mut mutations = Vec::with_capacity(items.len());

            for item in items {
                mutations.push(match &plan.resolver {
                    Resolver::CreateMany => Mutation::Create {
                        table: model.table.clone(),
                        key: model.key.clone(),
                        values: item,
                    },
                    Resolver::UpdateMany => update_mutation(model, item)?,
                    Resolver::UpsertMany(identifying) => Mutation::Upsert {
                        table: model.table.clone(),
                        key: model.key.clone(),
                        identifying: identifying.clone(),
                        values: item,
                    },
                    _ => unreachable_mutation()?,
                });
            }

            let ids: Vec<Json> = mutations
                .iter()
                .map(|mutation| match mutation {
                    Mutation::Update { id, .. } => id.clone(),
                    _ => Json::Null,
                })
                .collect();

            let outputs = source.mutate(mutations).await?;
            let mut rows = Vec::with_capacity(outputs.len());
            for (output, id) in outputs.into_iter().zip(ids) {
                match output {
                    MutationOutput::One(Some(row)) => rows.push(Json::Object(row)),
                    _ => return Err(not_found(model, &id)),
                }
            }
            Ok(Json::Array(rows))
        }
        Resolver::Update => {
            let mutation = update_mutation(model, final_args.clone())?;
            let id = match &mutation {
                Mutation::Update { id, .. } => id.clone(),
                _ => Json::Null,
            };
            match mutate_one(context, mutation).await? {
                Some(row) => Ok(Json::Object(row)),
                None => Err(not_found(model, &id)),
            }
        }
        Resolver::Upsert(identifying) => {
            let output = mutate_one(
                context,
                Mutation::Upsert {
                    table: model.table.clone(),
                    key: model.key.clone(),
                    identifying: identifying.clone(),
                    values: final_args.clone(),
                },
            )
            .await?;
            Ok(output.map_or(Json::Null, Json::Object))
        }
        Resolver::Delete | Resolver::ForceDelete | Resolver::Restore => {
            let query = if let Some(target) = target {
                target
            } else if builder.is_empty() {
                // Only plain ID mutations can use the first argument as an implicit key.
                let mut keyed = BuilderArgs::default();
                keyed.where_key(final_args.values().next().unwrap_or(&Json::Null));
                if keyed.selects_nothing() {
                    return Ok(empty_selection(plan));
                }
                keyed.trashed = builder.trashed;
                model_query(shared, plan, model, &keyed, final_args, true).await?
            } else {
                model_query(shared, plan, model, builder, final_args, true).await?
            };

            let mutation = match plan.resolver {
                Resolver::Restore => Mutation::Restore { query },
                _ => Mutation::Delete {
                    query,
                    force: matches!(plan.resolver, Resolver::ForceDelete),
                },
            };
            let outputs = source.mutate(vec![mutation]).await?;
            let rows = match outputs.into_iter().next() {
                Some(MutationOutput::Many(rows)) => rows,
                _ => Vec::new(),
            };
            Ok(if plan.field.ty.is_list() {
                rows_json(rows)
            } else {
                single(rows)
            })
        }
        Resolver::MorphTo(morph) => {
            morph_to_field(shared, plan, context, loader, root, final_args, builder, morph).await
        }
        Resolver::Namespaced => Ok(Json::Object(Row::new())),
        Resolver::Node => node(shared, context, final_args).await,
    }
}

fn unreachable_mutation() -> Result<Mutation> {
    Err(Error::internal("unexpected mutation kind"))
}

fn not_found(model: &ModelRef, id: &Json) -> Error {
    let id = match id {
        Json::String(text) => text.clone(),
        other => other.to_string(),
    };

    Error::client(format!("No query results for model [{}] {id}", model.name))
}

fn update_mutation(model: &ModelRef, mut values: Row) -> Result<Mutation> {
    let id = values.remove(&model.key).filter(|id| !id.is_null()).ok_or_else(|| {
        Error::client(format!(
            "The argument [{}] is required to update a {}.",
            model.key, model.name
        ))
    })?;

    Ok(Mutation::Update {
        table: model.table.clone(),
        key: model.key.clone(),
        id,
        values,
    })
}

fn list_argument(final_args: &Row, reference: &str) -> Result<Vec<Row>> {
    let mut lists = final_args.values().filter_map(Json::as_array);
    let (Some(list), None) = (lists.next(), lists.next()) else {
        return Err(Error::internal(format!(
            "{reference} must have exactly one list argument"
        )));
    };

    Ok(list.iter().filter_map(|item| item.as_object().cloned()).collect())
}

async fn mutate_one(context: &Context, mutation: Mutation) -> Result<Option<Row>> {
    match context.source().mutate(vec![mutation]).await?.into_iter().next() {
        Some(MutationOutput::One(row)) => Ok(row),
        Some(MutationOutput::Many(rows)) => Ok(rows.into_iter().next()),
        Some(MutationOutput::Affected(_)) | None => Ok(None),
    }
}

fn parent_value(root: Option<&Row>, relation: &Relation) -> Option<KeyValue> {
    root.and_then(|root| root.get(&relation.parent_key))
        .and_then(KeyValue::from_json)
}

#[allow(clippy::too_many_arguments)]
async fn relation_field(
    shared: &Shared,
    plan: &FieldPlan,
    context: &Context,
    loader: Option<&DataLoader<BatchLoader>>,
    root: Option<&Row>,
    final_args: &Row,
    builder: &BuilderArgs,
    relation: &Relation,
    pagination: Option<&Pagination>,
) -> Result<Json> {
    let many = relation.kind.is_many();

    // `@with` and `@lazyLoad` already loaded the relation onto the record.
    if pagination.is_none()
        && builder.is_empty()
        && let Some(loaded) = root.and_then(|root| root.get(&plan.field.name))
        && (if many {
            loaded.is_array()
        } else {
            loaded.is_object() || loaded.is_null()
        })
    {
        return Ok(loaded.clone());
    }
    let mut spec = model_query(shared, plan, &relation.related, builder, final_args, true).await?;
    let limit = spec.limit.take();

    let Some(value) = parent_value(root, relation) else {
        return match pagination {
            Some(pagination) => paginate_rows(context, Vec::new(), 0, pagination, final_args),
            None if many => Ok(Json::Array(Vec::new())),
            None => Ok(Json::Null),
        };
    };

    if let Some(pagination) = pagination {
        match &relation.pivot {
            None => {
                spec.filter(Condition::eq(relation.foreign.clone(), value.to_json()));
                if let Some((column, morph)) = &relation.morph {
                    spec.filter(Condition::eq(column.clone(), morph.clone()));
                }
            }
            Some(pivot) => {
                let parents = Condition::eq(pivot.foreign_pivot_key.clone(), value.to_json());
                let links =
                    PivotRows::load(context.source().as_ref(), pivot, parents, &relation.foreign, &mut spec).await?;
                let (rows, total) = if links.has_multiple_links() {
                    // SQL IN collapses repeated links. Count and page memberships before cloning their rows.
                    let (first, page) = page_args(pagination, final_args)?;
                    let offset = (page - 1).saturating_mul(first);
                    let simple = pagination.kind == PaginationKind::Simple;
                    let size = first + u64::from(simple);
                    if simple {
                        spec.limit = Some(offset.saturating_add(size));
                    }
                    let related = context.source().select(spec).await?;
                    let mut total = 0;
                    let mut rows = Vec::new();
                    for pair in links.matches(&related, &relation.foreign) {
                        if total >= offset && total - offset < size {
                            rows.push(PivotRows::attach(pair));
                        }
                        total += 1;
                        if simple && rows.len() as u64 == size {
                            break;
                        }
                    }
                    (rows, total)
                } else {
                    let (rows, total) = fetch_page(context, spec, pagination, final_args).await?;
                    (
                        links.matches(&rows, &relation.foreign).map(PivotRows::attach).collect(),
                        total,
                    )
                };
                return paginate_rows(context, rows, total, pagination, final_args);
            }
        }

        return paginate(context, spec, pagination, final_args).await;
    }

    let rows = match loader.filter(|_| shared.lighthouse.settings.batchload_relations) {
        Some(loader) => {
            let batch = Arc::new(Batch {
                id: format!("{}|{spec:?}|{limit:?}", plan.reference()),
                relation: relation.clone(),
                query: spec,
                limit,
            });
            loader.load_one(RelationKey { batch, value }).await?.unwrap_or_default()
        }
        None => {
            let mut rows = load_related(context.source().as_ref(), relation, &spec, std::slice::from_ref(&value))
                .await?
                .remove(&value)
                .unwrap_or_default();
            if let Some(limit) = limit {
                rows.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
            }
            rows
        }
    };

    Ok(if many { rows_json(rows) } else { single(rows) })
}

#[allow(clippy::too_many_arguments)]
async fn aggregate(
    shared: &Shared,
    plan: &FieldPlan,
    context: &Context,
    loader: Option<&DataLoader<BatchLoader>>,
    root: Option<&Row>,
    final_args: &Row,
    builder: &BuilderArgs,
    relation: Option<&Relation>,
    function: Aggregate,
    column: &str,
) -> Result<Json> {
    let model = relation.map_or(&plan.model, |relation| &relation.related);
    let mut spec = model_query(shared, plan, model, builder, final_args, true).await?;
    spec.orders.clear();
    spec.limit = None;

    let Some(relation) = relation else {
        let results = context
            .source()
            .aggregate(spec, function, column.to_owned(), None)
            .await?;
        return Ok(normalize_aggregate(
            function,
            results.into_iter().next().map(|(_, value)| value),
        ));
    };

    let Some(value) = parent_value(root, relation) else {
        return Ok(normalize_aggregate(function, None));
    };

    let batch = Arc::new(AggregateBatch {
        id: format!("{}|{spec:?}|{function:?}|{column}", plan.reference()),
        relation: relation.clone(),
        query: spec,
        function,
        column: column.to_owned(),
    });
    let key = AggregateKey { batch, value };

    let result = match loader {
        Some(loader) => loader.load_one(key).await?,
        None => super::loader_for(context).load_one(key).await?,
    };

    Ok(normalize_aggregate(function, result))
}

fn normalize_aggregate(function: Aggregate, value: Option<Json>) -> Json {
    match (function, value) {
        (Aggregate::Count | Aggregate::CountDistinct, None | Some(Json::Null)) => Json::from(0),
        (_, None) => Json::Null,
        (_, Some(value)) => value,
    }
}

fn arg_i64(args: &Row, name: &str) -> Option<i64> {
    args.get(name).and_then(Json::as_i64)
}

fn decode_cursor(cursor: &str) -> i64 {
    base64::engine::general_purpose::STANDARD
        .decode(cursor)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(0)
}

fn encode_cursor(offset: u64) -> String {
    base64::engine::general_purpose::STANDARD.encode(offset.to_string())
}

/// The page size and page number, checked against the limits like Lighthouse does.
fn page_args(pagination: &Pagination, args: &Row) -> Result<(u64, u64)> {
    let first = arg_i64(args, "first").unwrap_or(0);

    if first < 0 {
        return Err(Error::client(format!(
            "Requested pagination amount must be non-negative, got {first}."
        )));
    }

    let first = first.unsigned_abs();

    if let Some(max) = pagination.max_count
        && first > max
    {
        return Err(Error::client(format!(
            "Maximum number of {max} requested items exceeded, got {first}. Fetch smaller chunks."
        )));
    }

    let page = match pagination.kind {
        PaginationKind::Connection => {
            let after = args
                .get("after")
                .and_then(Json::as_str)
                .map_or(0, decode_cursor)
                .max(0)
                .unsigned_abs();
            if first > 0 && after > 0 {
                (first + after) / first
            } else {
                1
            }
        }
        _ => arg_i64(args, "page")
            .filter(|page| *page > 0)
            .map_or(1, i64::unsigned_abs),
    };

    Ok((first, page))
}

async fn paginate(context: &Context, spec: QuerySpec, pagination: &Pagination, args: &Row) -> Result<Json> {
    let (rows, total) = fetch_page(context, spec, pagination, args).await?;
    paginate_rows(context, rows, total, pagination, args)
}

async fn fetch_page(
    context: &Context,
    spec: QuerySpec,
    pagination: &Pagination,
    args: &Row,
) -> Result<(Vec<Row>, u64)> {
    let (first, page) = page_args(pagination, args)?;
    let source = context.source();
    let offset = (page - 1).saturating_mul(first);

    let total = if pagination.kind == PaginationKind::Simple {
        0
    } else {
        let mut count_spec = spec.clone();
        count_spec.orders.clear();
        count_spec.limit = None;
        let results = source
            .aggregate(count_spec, Aggregate::Count, "*".to_owned(), None)
            .await?;
        results
            .into_iter()
            .next()
            .and_then(|(_, value)| {
                value
                    .as_u64()
                    .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
            })
            .unwrap_or(0)
    };

    let rows = if first == 0 {
        Vec::new()
    } else {
        let mut page_spec = spec;
        page_spec.limit = Some(if pagination.kind == PaginationKind::Simple {
            first + 1
        } else {
            first
        });
        page_spec.offset = (offset > 0).then_some(offset);
        source.select(page_spec).await?
    };

    Ok((rows, total))
}

fn paginate_rows(
    _context: &Context,
    mut rows: Vec<Row>,
    total: u64,
    pagination: &Pagination,
    args: &Row,
) -> Result<Json> {
    let (first, page) = page_args(pagination, args)?;
    let offset = (page - 1).saturating_mul(first);

    let simple_more = pagination.kind == PaginationKind::Simple && u64::try_from(rows.len()).unwrap_or(0) > first;
    if simple_more {
        rows.truncate(usize::try_from(first).unwrap_or(usize::MAX));
    }

    let count = u64::try_from(rows.len()).unwrap_or(0);
    let first_item = (count > 0).then_some(offset + 1);
    let last_item = first_item.map(|first_item| first_item + count - 1);
    let last_page = if first == 0 { 1 } else { total.div_ceil(first).max(1) };
    let has_more = match pagination.kind {
        PaginationKind::Simple => simple_more,
        _ => first > 0 && page < last_page,
    };

    Ok(match pagination.kind {
        PaginationKind::Paginator => json!({
            "paginatorInfo": {
                "count": count,
                "currentPage": page,
                "firstItem": first_item,
                "hasMorePages": has_more,
                "lastItem": last_item,
                "lastPage": last_page,
                "perPage": first,
                "total": total,
            },
            "data": rows_json(rows),
        }),
        PaginationKind::Simple => json!({
            "paginatorInfo": {
                "count": count,
                "currentPage": page,
                "firstItem": first_item,
                "lastItem": last_item,
                "perPage": first,
                "hasMorePages": has_more,
            },
            "data": rows_json(rows),
        }),
        PaginationKind::Connection => {
            let edges: Vec<Json> = rows
                .into_iter()
                .enumerate()
                .map(|(index, row)| {
                    json!({
                        "node": Json::Object(row),
                        "cursor": encode_cursor(offset + 1 + u64::try_from(index).unwrap_or(0)),
                    })
                })
                .collect();

            json!({
                "pageInfo": {
                    "hasNextPage": has_more,
                    "hasPreviousPage": page > 1,
                    "startCursor": first_item.map(encode_cursor),
                    "endCursor": last_item.map(encode_cursor),
                    "total": total,
                    "count": count,
                    "currentPage": page,
                    "lastPage": last_page,
                },
                "edges": edges,
            })
        }
    })
}

fn path_value<'a>(args: &'a Row, path: &str) -> Option<&'a Json> {
    let mut segments = path.split('.');
    let mut current = args.get(segments.next()?)?;

    for segment in segments {
        current = current.get(segment)?;
    }

    Some(current)
}

#[allow(clippy::too_many_arguments)]
async fn authorize(
    shared: &Shared,
    plan: &FieldPlan,
    can: &Directive,
    context: &Context,
    final_args: &Row,
    root: Option<&Row>,
    builder: &BuilderArgs,
    resolved: Option<&Json>,
) -> Result<Option<AuthorizedKeys>> {
    let abilities = can.strings("ability").unwrap_or_default();
    let model = match can.string("model") {
        Some(class) => super::plan::model_by_class(&shared.lighthouse, class),
        None if can.bool("root").unwrap_or(false) => {
            super::plan::model_for_type(&shared.document, &shared.lighthouse, &plan.parent)
        }
        None => plan.model.clone(),
    };

    let mut gate_args = Vec::new();
    if can.bool("injectArgs").unwrap_or(false) {
        gate_args.push(Json::Object(final_args.clone()));
    }
    match can.args.get("args").cloned().map(super::value::to_json) {
        Some(Json::Array(values)) => gate_args.extend(values),
        Some(Json::Null) | None => {}
        Some(value) => gate_args.push(value),
    }

    let subjects: Vec<Option<Row>> = if let Some(resolved) = resolved {
        match resolved {
            Json::Object(row) => vec![Some(row.clone())],
            Json::Array(items) => items
                .iter()
                .filter_map(|item| item.as_object().cloned().map(Some))
                .collect(),
            _ => Vec::new(),
        }
    } else if can.bool("root").unwrap_or(false) {
        vec![root.cloned()]
    } else if let Some(find) = can.string("find") {
        let ids: Vec<Json> = match path_value(final_args, find) {
            Some(Json::Array(ids)) => ids.clone(),
            Some(Json::Null) | None => Vec::new(),
            Some(id) => vec![id.clone()],
        };
        let mut spec = QuerySpec::table(model.table.clone());
        spec.filter(Condition::is_in(model.key.clone(), ids.clone()));
        for scope in can.strings("scopes").unwrap_or_default() {
            if let Some(apply) = shared.lighthouse.scopes.get(&(model.name.clone(), scope)) {
                apply(&mut spec, &Json::Null);
            }
        }
        if plan.is_keyed_mutation() && model.table == plan.model.table {
            apply_global_scopes(
                &shared.lighthouse,
                &model,
                &mut spec,
                builder.trashed,
                &builder.without_scopes,
            );
            mutation_visibility(plan, builder, &mut spec);
        }
        let rows = context.source().select(spec).await?;
        if can.bool("findOrFail").unwrap_or(true)
            && rows.len() < ids.len()
            && let Some(missing) = ids.iter().find(|id| {
                let wanted = KeyValue::from_json(id);
                !rows
                    .iter()
                    .any(|row| row.get(&model.key).and_then(KeyValue::from_json) == wanted)
            })
        {
            return Err(not_found(&model, missing));
        }
        // An omitted key leaves other predicates active. Never authorize such
        // a write by iterating an empty list of subjects.
        if plan.is_keyed_mutation()
            && rows.is_empty()
            && !builder.selects_nothing()
            && (ids.is_empty() || model.table != plan.model.table)
        {
            return Err(Error::Authorization(None));
        }

        rows.into_iter().map(Some).collect()
    } else if can.bool("query").unwrap_or(false) {
        let spec = model_query(shared, plan, &model, builder, final_args, true).await?;
        context.source().select(spec).await?.into_iter().map(Some).collect()
    } else {
        vec![None]
    };

    for ability in &abilities {
        let gate = shared
            .lighthouse
            .gate_for(Some(&model.name), ability)
            .ok_or_else(|| Error::internal(format!("no gate for [{ability}]")))?
            .clone();

        for subject in &subjects {
            let allowed = gate(GateCheck {
                ability: ability.clone(),
                model: Some(model.name.clone()),
                subject: subject.clone(),
                args: gate_args.clone(),
                user: context.user().cloned(),
            })
            .await?;

            if !allowed {
                return Err(Error::Authorization(None));
            }
        }
    }

    let by_query = can.bool("query").unwrap_or(false);
    if plan.is_keyed_mutation() && model.table == plan.model.table && (by_query || can.string("find").is_some()) {
        let ids = selected_keys(subjects.iter().flatten(), &model.key)?;
        return Ok(Some(AuthorizedKeys { ids, by_query }));
    }
    Ok(None)
}

#[allow(clippy::too_many_arguments)]
async fn morph_to_field(
    shared: &Shared,
    plan: &FieldPlan,
    context: &Context,
    loader: Option<&DataLoader<BatchLoader>>,
    root: Option<&Row>,
    final_args: &Row,
    builder: &BuilderArgs,
    morph: &MorphTo,
) -> Result<Json> {
    let Some(root) = root else { return Ok(Json::Null) };
    let Some(type_value) = root.get(&morph.type_column).and_then(|value| match value {
        Json::String(text) => Some(text.clone()),
        Json::Null => None,
        other => Some(other.to_string()),
    }) else {
        return Ok(Json::Null);
    };
    let Some(target) = morph.target(&type_value) else {
        return Err(Error::internal(format!(
            "the morph type [{type_value}] of {} matches no type",
            plan.reference()
        )));
    };

    let relation = Relation {
        kind: super::plan::RelationKind::BelongsTo,
        related: target.model.clone(),
        related_type: target.type_name.clone(),
        parent_key: morph.id_column.clone(),
        foreign: target.model.key.clone(),
        pivot: None,
        morph: None,
    };
    let Some(value) = parent_value(Some(root), &relation) else {
        return Ok(Json::Null);
    };

    let spec = model_query(shared, plan, &target.model, builder, final_args, false).await?;
    let rows = match loader.filter(|_| shared.lighthouse.settings.batchload_relations) {
        Some(loader) => {
            let batch = Arc::new(Batch {
                id: format!("{}|{}|{spec:?}", plan.reference(), target.type_name),
                relation: relation.clone(),
                query: spec,
                limit: None,
            });
            loader.load_one(RelationKey { batch, value }).await?.unwrap_or_default()
        }
        None => load_related(
            context.source().as_ref(),
            &relation,
            &spec,
            std::slice::from_ref(&value),
        )
        .await?
        .remove(&value)
        .unwrap_or_default(),
    };

    Ok(rows.into_iter().next().map_or(Json::Null, |mut row| {
        row.insert("__typename".to_owned(), Json::String(target.type_name.clone()));
        Json::Object(row)
    }))
}

/// Decode a Relay global ID (`base64("Type:id")`).
pub(crate) fn decode_global_id(id: &str) -> Option<(String, String)> {
    let bytes = base64::engine::general_purpose::STANDARD.decode(id).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    let (type_name, key) = text.split_once(':')?;
    Some((type_name.to_owned(), key.to_owned()))
}

/// Encode a Relay global ID.
pub(crate) fn encode_global_id(type_name: &str, id: &Json) -> String {
    let id = match id {
        Json::String(text) => text.clone(),
        other => other.to_string(),
    };
    base64::engine::general_purpose::STANDARD.encode(format!("{type_name}:{id}"))
}

/// The Relay `node(id:)` field: find a record of any `@node` type by its global ID.
async fn node(shared: &Shared, context: &Context, final_args: &Row) -> Result<Json> {
    let Some(id) = final_args.get("id").and_then(Json::as_str) else {
        return Ok(Json::Null);
    };
    let Some((type_name, key)) = decode_global_id(id) else {
        return Err(Error::client(format!("The ID {id} is not a valid global ID.")));
    };
    let Some(ty) = shared.document.get(&type_name).filter(|ty| ty.has_directive("node")) else {
        return Err(Error::client(format!(
            "[{type_name}] is not a type that implements Node."
        )));
    };

    let key_value = key
        .parse::<i64>()
        .map_or_else(|_| Json::String(key.clone()), Json::from);

    let row = if let Some(resolver_name) = ty.directive("node").and_then(|directive| directive.string("resolver")) {
        let resolver = shared
            .lighthouse
            .resolvers
            .get(resolver_name)
            .ok_or_else(|| Error::internal(format!("no node resolver [{resolver_name}]")))?;
        let mut args = Row::new();
        args.insert("id".to_owned(), key_value);
        resolver(ResolveInfo::new(None, args, context.clone(), "Query", "node")).await?
    } else {
        let model = match ty.directive("node").and_then(|directive| directive.string("model")) {
            Some(class) => super::plan::model_by_class(&shared.lighthouse, class),
            None => super::plan::model_for_type(&shared.document, &shared.lighthouse, &type_name),
        };
        let mut spec = QuerySpec::table(model.table.clone());
        spec.filter(Condition::eq(model.key.clone(), key_value));
        apply_global_scopes(&shared.lighthouse, &model, &mut spec, None, &[]);
        spec.limit(1);
        single(context.source().select(spec).await?)
    };

    Ok(match row {
        Json::Object(mut row) => {
            row.insert("__typename".to_owned(), Json::String(type_name));
            Json::Object(row)
        }
        other => other,
    })
}
