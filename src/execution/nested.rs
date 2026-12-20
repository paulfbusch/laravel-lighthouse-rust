//! Nested mutations: `create`, `connect`, `update`, `upsert`, `delete`, `disconnect` and `sync` on relations,
//! named like Lighthouse's nested arg resolvers, plus `@nest` and the arg resolver forms of `@create`, `@update`,
//! `@upsert` and `@delete`.

use serde_json::{Map, Value as Json};

use super::args::finalize;
use super::loader::KeyValue;
use super::plan::{RelationKind, model_for_type, morph_value};
use super::resolve::Shared;
use crate::datasource::{Context, Mutation, MutationOutput, Row};
use crate::error::{Error, Result};
use crate::query::{Condition, QuerySpec, Trashed};
use crate::schema::{Directive, Document, HasDirectives, InputValueDef, Kind};

/// The operations an argument asks for on one relation.
#[derive(Debug, Clone)]
pub(crate) struct NestedOp {
    relation: String,
    ops: Row,
    /// The input type that holds the operations (implicit form), or the type of the single operation's value.
    input_type: String,
    explicit: bool,
}

const ARG_RESOLVERS: [&str; 4] = ["create", "update", "upsert", "delete"];

fn input_fields<'a>(shared: &'a Shared, type_name: &str) -> &'a [InputValueDef] {
    match shared.document.get(type_name).map(|ty| &ty.kind) {
        Some(Kind::Input { fields }) => fields,
        _ => &[],
    }
}

/// Relation inputs belong to the related model, even if they have their own key filters.
pub(crate) fn is_write(document: &Document, model_type: &str, def: &InputValueDef) -> bool {
    if def.has_directive("spread") {
        return false;
    }
    if def.has_directive("nest") || ARG_RESOLVERS.iter().any(|name| def.has_directive(name)) {
        return true;
    }
    let name = def
        .directive("rename")
        .and_then(|d| d.string("attribute"))
        .unwrap_or(&def.name);
    document.is_input(def.ty.base())
        && document
            .get(model_type)
            .and_then(|ty| ty.field(name))
            .is_some_and(|field| {
                field.has_directive("morphTo")
                    || field
                        .directives()
                        .iter()
                        .any(|d| RelationKind::from_directive(&d.name).is_some())
            })
}

fn morph_to_field<'a>(shared: &'a Shared, model_type: &str, name: &str) -> Option<&'a Directive> {
    shared.document.get(model_type)?.field(name)?.directive("morphTo")
}

/// Split mutation arguments into the model's attributes and the nested relation operations.
pub(crate) fn split(
    shared: &Shared,
    model_type: &str,
    defs: &[InputValueDef],
    args: Row,
) -> Result<(Row, Vec<NestedOp>)> {
    let mut plain_defs = Vec::new();
    let mut plain = Map::new();
    let mut extra = Map::new();
    let mut ops = Vec::new();
    let mut rest = args;

    for def in defs {
        let Some(value) = rest.remove(&def.name) else { continue };
        let name = def
            .directive("rename")
            .and_then(|directive| directive.string("attribute"))
            .unwrap_or(&def.name)
            .to_owned();
        let input = shared.document.is_input(def.ty.base());

        if input && (def.has_directive("nest") || def.has_directive("spread")) {
            if let Json::Object(row) = value {
                let (attributes, nested) = split(shared, model_type, input_fields(shared, def.ty.base()), row)?;
                if def.has_directive("spread") {
                    extra.extend(attributes);
                }
                ops.extend(nested);
            }
            continue;
        }

        if let Some(directive) = def
            .directives()
            .iter()
            .find(|directive| ARG_RESOLVERS.contains(&directive.name.as_str()))
        {
            let relation = directive.string("relation").unwrap_or(&name).to_owned();
            let mut single = Map::new();
            single.insert(directive.name.clone(), value);
            ops.push(NestedOp {
                relation,
                ops: single,
                input_type: def.ty.base().to_owned(),
                explicit: true,
            });
            continue;
        }

        if input && is_write(&shared.document, model_type, def) {
            if let Json::Object(row) = value {
                ops.push(NestedOp {
                    relation: name,
                    ops: row,
                    input_type: def.ty.base().to_owned(),
                    explicit: false,
                });
            }
            continue;
        }

        plain_defs.push(def.clone());
        plain.insert(def.name.clone(), value);
    }

    // Values `@inject` added without an argument.
    plain.extend(rest);
    let mut attributes = finalize(&shared.document, &plain_defs, plain);
    attributes.extend(extra);

    Ok((attributes, ops))
}

/// The input fields of one operation's value.
fn op_fields(shared: &Shared, op: &NestedOp, name: &str) -> Vec<InputValueDef> {
    if op.explicit {
        return input_fields(shared, &op.input_type).to_vec();
    }

    input_fields(shared, &op.input_type)
        .iter()
        .find(|field| field.name == name)
        .map(|field| input_fields(shared, field.ty.base()).to_vec())
        .unwrap_or_default()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Write {
    Create,
    Update,
    Upsert,
}

fn one(outputs: Vec<MutationOutput>) -> Option<Row> {
    match outputs.into_iter().next() {
        Some(MutationOutput::One(row)) => row,
        Some(MutationOutput::Many(rows)) => rows.into_iter().next(),
        _ => None,
    }
}

fn items(value: &Json) -> Vec<Json> {
    match value {
        Json::Array(items) => items.clone(),
        Json::Null => Vec::new(),
        other => vec![other.clone()],
    }
}

/// Create, update or upsert a model from nested input, with its own nested operations.
async fn write(
    shared: &Shared,
    context: &Context,
    type_name: &str,
    defs: &[InputValueDef],
    input: Json,
    mode: Write,
    link: &Row,
) -> Result<Row> {
    let Json::Object(input) = input else {
        return Err(Error::client(format!(
            "Expected an input object for a nested {type_name}."
        )));
    };
    let (mut attributes, ops) = split(shared, type_name, defs, input)?;
    attributes.extend(link.clone());
    let after = Box::pin(apply_before(shared, context, type_name, ops, &mut attributes)).await?;
    let model = model_for_type(&shared.document, &shared.lighthouse, type_name);

    let mutation = match mode {
        Write::Create => Mutation::Create {
            table: model.table.clone(),
            key: model.key.clone(),
            values: attributes,
        },
        Write::Upsert => Mutation::Upsert {
            table: model.table.clone(),
            key: model.key.clone(),
            identifying: Vec::new(),
            values: attributes,
        },
        Write::Update => {
            let id = attributes
                .remove(&model.key)
                .filter(|id| !id.is_null())
                .ok_or_else(|| Error::client(format!("A nested update of {type_name} needs the {}.", model.key)))?;
            Mutation::Update {
                table: model.table.clone(),
                key: model.key.clone(),
                id,
                values: attributes,
            }
        }
    };

    let row = one(context.source().mutate(vec![mutation]).await?)
        .ok_or_else(|| Error::client(format!("No query results for model [{}]", model.name)))?;
    Box::pin(apply_after(
        shared,
        context,
        type_name,
        &Json::Object(row.clone()),
        after,
    ))
    .await?;

    Ok(row)
}

async fn find(context: &Context, table: &str, key: &str, id: &Json) -> Result<Option<Row>> {
    let mut spec = QuerySpec::table(table);
    spec.filter(Condition::eq(key, id.clone()));
    spec.limit(1);
    Ok(context.source().select(spec).await?.into_iter().next())
}

/// Run the operations that set columns of the model being written (`belongsTo`, `morphTo`) and return the rest.
pub(crate) async fn apply_before(
    shared: &Shared,
    context: &Context,
    type_name: &str,
    ops: Vec<NestedOp>,
    attributes: &mut Row,
) -> Result<Vec<NestedOp>> {
    let mut after = Vec::new();
    let model = model_for_type(&shared.document, &shared.lighthouse, type_name);

    for op in ops {
        if let Some(directive) = morph_to_field(shared, type_name, &op.relation) {
            let name = crate::naming::snake(directive.string("relation").unwrap_or(&op.relation));
            let id_column = format!("{name}_id");
            let type_column = format!("{name}_type");
            for (operation, value) in &op.ops {
                match operation.as_str() {
                    "connect" => {
                        let target = value.get("type").and_then(Json::as_str).unwrap_or_default();
                        let target_model = model_for_type(&shared.document, &shared.lighthouse, target);
                        attributes.insert(id_column.clone(), value.get("id").cloned().unwrap_or(Json::Null));
                        attributes.insert(
                            type_column.clone(),
                            Json::String(morph_value(&shared.lighthouse, &target_model, target)),
                        );
                    }
                    "disconnect" | "delete" if value.as_bool() == Some(true) => {
                        attributes.insert(id_column.clone(), Json::Null);
                        attributes.insert(type_column.clone(), Json::Null);
                    }
                    _ => {}
                }
            }
            continue;
        }

        let Some(relation) = shared.relation(type_name, &op.relation).cloned() else {
            return Err(Error::internal(format!(
                "no relation [{}] on [{type_name}]",
                op.relation
            )));
        };
        if relation.kind != RelationKind::BelongsTo {
            after.push(op);
            continue;
        }

        let fk = relation.parent_key.clone();
        for (operation, value) in &op.ops {
            let defs = op_fields(shared, &op, operation);
            match operation.as_str() {
                "connect" => {
                    if !value.is_null()
                        && find(context, &relation.related.table, &relation.foreign, value)
                            .await?
                            .is_none()
                    {
                        return Err(Error::client(format!(
                            "No query results for model [{}] {}",
                            relation.related.name,
                            KeyValue::from_json(value)
                                .map_or_else(|| value.to_string(), |key| key.to_json().to_string())
                        )));
                    }
                    attributes.insert(fk.clone(), value.clone());
                }
                "create" | "update" | "upsert" => {
                    let mode = match operation.as_str() {
                        "create" => Write::Create,
                        "update" => Write::Update,
                        _ => Write::Upsert,
                    };
                    let row = write(
                        shared,
                        context,
                        &relation.related_type,
                        &defs,
                        value.clone(),
                        mode,
                        &Map::new(),
                    )
                    .await?;
                    attributes.insert(fk.clone(), row.get(&relation.foreign).cloned().unwrap_or(Json::Null));
                }
                "disconnect" => {
                    if value.as_bool() == Some(true) {
                        attributes.insert(fk.clone(), Json::Null);
                    }
                }
                "delete" => {
                    if value.as_bool() == Some(true) {
                        let current = match attributes.get(&model.key) {
                            Some(id) => find(context, &model.table, &model.key, id).await?,
                            None => None,
                        };
                        if let Some(related_id) =
                            current.and_then(|row| row.get(&fk).cloned()).filter(|id| !id.is_null())
                        {
                            let mut query = QuerySpec::table(relation.related.table.clone());
                            query.filter(Condition::eq(relation.foreign.clone(), related_id));
                            context
                                .source()
                                .mutate(vec![Mutation::Delete { query, force: false }])
                                .await?;
                        }
                        attributes.insert(fk.clone(), Json::Null);
                    }
                }
                other => {
                    return Err(Error::client(format!(
                        "The nested operation {other} is not supported on {type_name}.{}.",
                        op.relation
                    )));
                }
            }
        }
    }

    Ok(after)
}

/// Run the operations that need the written model's key (`hasOne`, `hasMany`, the many-to-many and morph
/// relations).
pub(crate) async fn apply_after(
    shared: &Shared,
    context: &Context,
    type_name: &str,
    parent: &Json,
    ops: Vec<NestedOp>,
) -> Result<()> {
    let Json::Object(parent) = parent else {
        return Ok(());
    };

    for op in ops {
        let Some(relation) = shared.relation(type_name, &op.relation).cloned() else {
            return Err(Error::internal(format!(
                "no relation [{}] on [{type_name}]",
                op.relation
            )));
        };
        let parent_value = parent.get(&relation.parent_key).cloned().unwrap_or(Json::Null);
        let related = &relation.related;

        match relation.kind {
            RelationKind::HasOne | RelationKind::HasMany | RelationKind::MorphOne | RelationKind::MorphMany => {
                let mut link = Map::new();
                link.insert(relation.foreign.clone(), parent_value.clone());
                if let Some((column, value)) = &relation.morph {
                    link.insert(column.clone(), Json::String(value.clone()));
                }

                for (operation, value) in &op.ops {
                    let defs = op_fields(shared, &op, operation);
                    match operation.as_str() {
                        "create" | "upsert" => {
                            let mode = if operation == "create" {
                                Write::Create
                            } else {
                                Write::Upsert
                            };
                            for item in items(value) {
                                write(shared, context, &relation.related_type, &defs, item, mode, &link).await?;
                            }
                        }
                        "update" => {
                            for item in items(value) {
                                write(
                                    shared,
                                    context,
                                    &relation.related_type,
                                    &defs,
                                    item,
                                    Write::Update,
                                    &Map::new(),
                                )
                                .await?;
                            }
                        }
                        "delete" | "connect" | "disconnect" => {
                            let mut query = QuerySpec::table(related.table.clone());
                            query.filter(Condition::is_in(related.key.clone(), items(value)));
                            let mutation = match operation.as_str() {
                                "delete" => {
                                    query.filter(Condition::eq(relation.foreign.clone(), parent_value.clone()));
                                    Mutation::Delete { query, force: false }
                                }
                                "connect" => Mutation::UpdateWhere {
                                    query,
                                    values: link.clone(),
                                },
                                _ => {
                                    query.filter(Condition::eq(relation.foreign.clone(), parent_value.clone()));
                                    Mutation::UpdateWhere {
                                        query,
                                        values: link.keys().map(|column| (column.clone(), Json::Null)).collect(),
                                    }
                                }
                            };
                            context.source().mutate(vec![mutation]).await?;
                        }
                        other => {
                            return Err(Error::client(format!(
                                "The nested operation {other} is not supported on {type_name}.{}.",
                                op.relation
                            )));
                        }
                    }
                }
            }
            RelationKind::BelongsToMany | RelationKind::MorphToMany | RelationKind::MorphedByMany => {
                let Some(pivot) = relation.pivot.clone() else { continue };
                let mut base = Map::new();
                base.insert(pivot.foreign_pivot_key.clone(), parent_value.clone());
                if let Some((column, value)) = &pivot.morph {
                    base.insert(column.clone(), Json::String(value.clone()));
                }
                let pivot_query = || {
                    let mut query = QuerySpec::table(pivot.table.clone());
                    for (column, value) in &base {
                        query.filter(Condition::eq(column.clone(), value.clone()));
                    }
                    query.trashed = Trashed::With;
                    query
                };

                let attached: Vec<KeyValue> = context
                    .source()
                    .select(pivot_query())
                    .await?
                    .iter()
                    .filter_map(|row| row.get(&pivot.related_pivot_key).and_then(KeyValue::from_json))
                    .collect();
                let mut attached = attached;

                for (operation, value) in &op.ops {
                    let defs = op_fields(shared, &op, operation);
                    let mut attach_ids: Vec<(Json, Row)> = Vec::new();

                    match operation.as_str() {
                        "create" | "upsert" => {
                            let mode = if operation == "create" {
                                Write::Create
                            } else {
                                Write::Upsert
                            };
                            for item in items(value) {
                                let row =
                                    write(shared, context, &relation.related_type, &defs, item, mode, &Map::new())
                                        .await?;
                                attach_ids
                                    .push((row.get(&relation.foreign).cloned().unwrap_or(Json::Null), Map::new()));
                            }
                        }
                        "update" => {
                            for item in items(value) {
                                write(
                                    shared,
                                    context,
                                    &relation.related_type,
                                    &defs,
                                    item,
                                    Write::Update,
                                    &Map::new(),
                                )
                                .await?;
                            }
                        }
                        "connect" | "sync" | "syncWithoutDetaching" => {
                            for item in items(value) {
                                match item {
                                    Json::Object(mut row) => {
                                        let id = row.remove("id").unwrap_or(Json::Null);
                                        attach_ids.push((id, row));
                                    }
                                    id => attach_ids.push((id, Map::new())),
                                }
                            }

                            if operation == "sync" {
                                let keep: Vec<Json> = attach_ids.iter().map(|(id, _)| id.clone()).collect();
                                let mut query = pivot_query();
                                query.filter(Condition::In {
                                    column: pivot.related_pivot_key.clone(),
                                    values: keep.clone(),
                                    negate: true,
                                });
                                context
                                    .source()
                                    .mutate(vec![Mutation::Delete { query, force: true }])
                                    .await?;
                                attached
                                    .retain(|key| keep.iter().any(|id| KeyValue::from_json(id).as_ref() == Some(key)));
                            }
                        }
                        "disconnect" | "delete" => {
                            let ids = items(value);
                            let mut query = pivot_query();
                            query.filter(Condition::is_in(pivot.related_pivot_key.clone(), ids.clone()));
                            context
                                .source()
                                .mutate(vec![Mutation::Delete { query, force: true }])
                                .await?;
                            attached.retain(|key| !ids.iter().any(|id| KeyValue::from_json(id).as_ref() == Some(key)));

                            if operation == "delete" {
                                let mut query = QuerySpec::table(related.table.clone());
                                query.filter(Condition::is_in(relation.foreign.clone(), ids));
                                context
                                    .source()
                                    .mutate(vec![Mutation::Delete { query, force: false }])
                                    .await?;
                            }
                        }
                        other => {
                            return Err(Error::client(format!(
                                "The nested operation {other} is not supported on {type_name}.{}.",
                                op.relation
                            )));
                        }
                    }

                    for (id, extra) in attach_ids {
                        let Some(key) = KeyValue::from_json(&id) else { continue };
                        if attached.contains(&key) {
                            continue;
                        }
                        let mut values = base.clone();
                        values.insert(pivot.related_pivot_key.clone(), id);
                        values.extend(extra);
                        context
                            .source()
                            .mutate(vec![Mutation::Insert {
                                table: pivot.table.clone(),
                                values,
                            }])
                            .await?;
                        attached.push(key);
                    }
                }
            }
            RelationKind::BelongsTo => {}
            RelationKind::HasOneThrough | RelationKind::HasManyThrough => {
                return Err(Error::client(format!(
                    "Nested mutations are not supported on the through relation {type_name}.{}.",
                    op.relation
                )));
            }
        }
    }

    Ok(())
}
