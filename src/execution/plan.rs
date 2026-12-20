//! Planning each field once, when the schema is built: which resolver runs, against which model, guarded how.

use serde_json::Value as Json;

use super::args::{has_builder_args, like_condition, parse_rules, where_condition};
use super::value::to_json;
use crate::error::SchemaError;
use crate::naming::{plural, singular, snake, table_for};
use crate::query::{Aggregate, Condition, Order};
use crate::registry::{Lighthouse, ResolverFn};
use crate::schema::{Directive, Document, FieldDef, HasDirectives, InputValueDef, Kind, Pagination, TypeDef};

/// The model a type maps to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModelRef {
    /// The model (class) name, such as `User`.
    pub(crate) name: String,
    /// The table.
    pub(crate) table: String,
    /// The key column.
    pub(crate) key: String,
}

fn class_basename(class: &str) -> &str {
    class.rsplit(['\\', '/', ':']).next().unwrap_or(class)
}

pub(crate) fn model_by_class(lighthouse: &Lighthouse, class: &str) -> ModelRef {
    let base = class_basename(class);
    let info = lighthouse.models.get(class).or_else(|| lighthouse.models.get(base));

    ModelRef {
        name: base.to_owned(),
        table: info.map_or_else(|| table_for(base), |info| info.table.clone()),
        key: info.map_or_else(|| "id".to_owned(), |info| info.key.clone()),
    }
}

pub(crate) fn model_for_type(document: &Document, lighthouse: &Lighthouse, type_name: &str) -> ModelRef {
    let directive = document.get(type_name).and_then(|ty| ty.directive("model"));
    let class = directive
        .and_then(|directive| directive.string("class"))
        .unwrap_or(type_name);
    let mut model = model_by_class(lighthouse, class);

    if let Some(table) = directive.and_then(|directive| directive.string("table")) {
        table.clone_into(&mut model.table);
    }

    model
}

/// The kinds of relation directives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RelationKind {
    BelongsTo,
    HasOne,
    HasMany,
    BelongsToMany,
    HasOneThrough,
    HasManyThrough,
    MorphOne,
    MorphMany,
    MorphToMany,
    MorphedByMany,
}

impl RelationKind {
    /// Whether the relation returns a list.
    pub(crate) fn is_many(self) -> bool {
        matches!(
            self,
            Self::HasMany
                | Self::BelongsToMany
                | Self::HasManyThrough
                | Self::MorphMany
                | Self::MorphToMany
                | Self::MorphedByMany
        )
    }

    pub(crate) fn from_directive(name: &str) -> Option<Self> {
        Some(match name {
            "belongsTo" => Self::BelongsTo,
            "hasOne" => Self::HasOne,
            "hasMany" => Self::HasMany,
            "belongsToMany" => Self::BelongsToMany,
            "hasOneThrough" => Self::HasOneThrough,
            "hasManyThrough" => Self::HasManyThrough,
            "morphOne" => Self::MorphOne,
            "morphMany" => Self::MorphMany,
            "morphToMany" => Self::MorphToMany,
            "morphedByMany" => Self::MorphedByMany,
            _ => return None,
        })
    }
}

/// The intermediate table of a many-to-many or through relation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Pivot {
    pub(crate) table: String,
    /// The pivot column that holds the parent's key.
    pub(crate) foreign_pivot_key: String,
    /// The pivot column whose values the related rows match (the related key, or the through model's key).
    pub(crate) related_pivot_key: String,
    /// A polymorphic type column of the pivot and the value it must hold.
    pub(crate) morph: Option<(String, String)>,
}

/// How a relation field finds its rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Relation {
    pub(crate) kind: RelationKind,
    pub(crate) related: ModelRef,
    /// The GraphQL type of the related rows.
    pub(crate) related_type: String,
    /// The parent column whose value identifies the related rows.
    pub(crate) parent_key: String,
    /// The related column matched against the parent value, or against the pivot's `related_pivot_key`.
    pub(crate) foreign: String,
    pub(crate) pivot: Option<Pivot>,
    /// A polymorphic type column of the related rows and the value it must hold (`morphOne`, `morphMany`).
    pub(crate) morph: Option<(String, String)>,
}

/// One possible target of a `@morphTo` relation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MorphTarget {
    pub(crate) type_name: String,
    pub(crate) model: ModelRef,
    /// The type column values that select this target.
    pub(crate) values: Vec<String>,
}

/// A `@morphTo` relation: the parent holds the related key and type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MorphTo {
    pub(crate) id_column: String,
    pub(crate) type_column: String,
    pub(crate) targets: Vec<MorphTarget>,
}

impl MorphTo {
    pub(crate) fn target(&self, value: &str) -> Option<&MorphTarget> {
        self.targets
            .iter()
            .find(|target| target.values.iter().any(|candidate| candidate == value))
    }
}

/// The value a model's rows hold in polymorphic type columns.
pub(crate) fn morph_value(lighthouse: &Lighthouse, model: &ModelRef, type_name: &str) -> String {
    lighthouse
        .morphs
        .get(type_name)
        .or_else(|| lighthouse.morphs.get(&model.name))
        .cloned()
        .unwrap_or_else(|| snake(&model.name))
}

/// What resolves a field.
#[derive(Clone)]
pub(crate) enum Resolver {
    Attribute(String),
    Method(String),
    Custom(ResolverFn),
    All,
    Find,
    First,
    Paginate(Pagination),
    CustomPaginate(Pagination, ResolverFn),
    Count {
        relation: Option<Relation>,
        column: String,
        distinct: bool,
    },
    Aggregate {
        relation: Option<Relation>,
        column: String,
        function: Aggregate,
    },
    Relation(Relation, Option<Pagination>),
    MorphTo(MorphTo),
    Create,
    CreateMany,
    Update,
    UpdateMany,
    Upsert(Vec<String>),
    UpsertMany(Vec<String>),
    Delete,
    ForceDelete,
    Restore,
    Auth,
    Namespaced,
    Node,
}

/// `@cache` settings of a field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CacheSpec {
    pub(crate) max_age: Option<u64>,
    pub(crate) private: bool,
}

/// One relation or count to load before resolving a field.
#[derive(Clone)]
pub(crate) struct EagerLoadSpec {
    pub(crate) relation: String,
    pub(crate) count: bool,
    pub(crate) scopes: Vec<String>,
}

/// Everything a field needs at run time.
#[derive(Clone)]
pub(crate) struct FieldPlan {
    #[cfg(feature = "laravel")]
    pub(crate) enhancement: bool,
    pub(crate) parent: String,
    pub(crate) field: FieldDef,
    pub(crate) resolver: Resolver,
    /// The model that query and mutation resolvers work on.
    pub(crate) model: ModelRef,
    pub(crate) guards: Option<Vec<String>>,
    pub(crate) cans: Vec<Directive>,
    pub(crate) throttle: Option<Directive>,
    pub(crate) injects: Vec<(String, String)>,
    pub(crate) trim: bool,
    pub(crate) empty_to_null: bool,
    pub(crate) field_conditions: Vec<Condition>,
    pub(crate) field_orders: Vec<Order>,
    pub(crate) scopes: Vec<String>,
    pub(crate) builder: Option<String>,
    pub(crate) has_rules: bool,
    pub(crate) has_hash: bool,
    pub(crate) has_where_key: bool,
    /// The GraphQL type of the rows the field queries.
    pub(crate) model_type: String,
    /// `@builder(method: ..., value: ...)` on the field.
    pub(crate) field_builders: Vec<(String, Json)>,
    /// `@globalId` on the field: encode the value as a Relay global ID.
    pub(crate) global_id: bool,
    /// `@with` and `@withCount` entries, in declaration order.
    pub(crate) withs: Vec<EagerLoadSpec>,
    /// `@lazyLoad(relations: [...])` on the field.
    pub(crate) lazy_loads: Vec<String>,
    /// `@event(dispatch: ...)` on the field.
    pub(crate) events: Vec<String>,
    /// `@cache` on the field.
    pub(crate) cache: Option<CacheSpec>,
    /// `@clearCache` directives on the field.
    pub(crate) clear_caches: Vec<Directive>,
    /// `@validator` on the field.
    pub(crate) validator: Option<String>,
    /// Whether the field only reads an attribute of its parent, with nothing else to do.
    pub(crate) simple: bool,
    pub(crate) middleware: Vec<crate::schema::extensions::Middleware>,
    /// `@whereAuth(relation: ...)`: only rows related to the signed-in user.
    pub(crate) where_auth: Option<String>,
}

impl FieldPlan {
    /// Delete, force-delete or restore through a primary key filter.
    pub(crate) fn is_keyed_mutation(&self) -> bool {
        self.has_where_key && self.is_mutation()
    }

    /// Whether the field writes models (and runs in a transaction).
    pub(crate) fn is_mutation(&self) -> bool {
        matches!(
            self.resolver,
            Resolver::Create
                | Resolver::CreateMany
                | Resolver::Update
                | Resolver::UpdateMany
                | Resolver::Upsert(_)
                | Resolver::UpsertMany(_)
                | Resolver::Delete
                | Resolver::ForceDelete
                | Resolver::Restore
        )
    }

    pub(crate) fn reference(&self) -> String {
        format!("{}.{}", self.parent, self.field.name)
    }
}

fn error(ty: &TypeDef, field: &FieldDef, message: impl std::fmt::Display) -> SchemaError {
    SchemaError::definition(format!("[{}.{}]: {message}", ty.name, field.name))
}

/// The relation a relation directive on a field describes.
pub(crate) fn relation(
    document: &Document,
    lighthouse: &Lighthouse,
    parent: &TypeDef,
    field: &FieldDef,
    directive: &Directive,
    kind: RelationKind,
    related_type: &str,
) -> Result<Relation, SchemaError> {
    let parent_model = model_for_type(document, lighthouse, &parent.name);
    let related = model_for_type(document, lighthouse, related_type);
    let relation_name = directive.string("relation").unwrap_or(&field.name);
    let parent_snake = snake(&parent_model.name);
    let related_snake = snake(&related.name);
    let string = |name: &str, default: String| directive.string(name).map_or(default, str::to_owned);
    let base = Relation {
        kind,
        related: related.clone(),
        related_type: related_type.to_owned(),
        parent_key: parent_model.key.clone(),
        foreign: related.key.clone(),
        pivot: None,
        morph: None,
    };

    Ok(match kind {
        RelationKind::BelongsTo => Relation {
            parent_key: string("foreignKey", format!("{}_id", snake(relation_name))),
            foreign: string("ownerKey", related.key.clone()),
            ..base
        },
        RelationKind::HasOne | RelationKind::HasMany => Relation {
            parent_key: string("localKey", parent_model.key.clone()),
            foreign: string("foreignKey", format!("{parent_snake}_id")),
            ..base
        },
        RelationKind::BelongsToMany => {
            let mut names = [singular(&parent_snake), singular(&related_snake)];
            names.sort();

            Relation {
                parent_key: string("parentKey", parent_model.key.clone()),
                foreign: string("relatedKey", related.key.clone()),
                pivot: Some(Pivot {
                    table: string("table", names.join("_")),
                    foreign_pivot_key: string("foreignPivotKey", format!("{parent_snake}_id")),
                    related_pivot_key: string("relatedPivotKey", format!("{related_snake}_id")),
                    morph: None,
                }),
                ..base
            }
        }
        RelationKind::HasOneThrough | RelationKind::HasManyThrough => {
            let Some(through_name) = directive.string("through") else {
                return Err(error(
                    parent,
                    field,
                    format!(
                        "@{} needs the `through` model, such as through: \"User\".",
                        directive.name
                    ),
                ));
            };
            let through = model_by_class(lighthouse, through_name);

            Relation {
                parent_key: string("localKey", parent_model.key.clone()),
                foreign: string("secondKey", format!("{}_id", snake(&through.name))),
                pivot: Some(Pivot {
                    table: through.table.clone(),
                    foreign_pivot_key: string("firstKey", format!("{parent_snake}_id")),
                    related_pivot_key: string("secondLocalKey", through.key.clone()),
                    morph: None,
                }),
                ..base
            }
        }
        RelationKind::MorphOne | RelationKind::MorphMany => {
            let morph_name = string("morphName", format!("{}able", singular(&snake(relation_name))));
            Relation {
                parent_key: string("localKey", parent_model.key.clone()),
                foreign: string("foreignKey", format!("{morph_name}_id")),
                morph: Some((
                    string("morphType", format!("{morph_name}_type")),
                    morph_value(lighthouse, &parent_model, &parent.name),
                )),
                ..base
            }
        }
        RelationKind::MorphToMany => {
            let morph_name = string("morphName", format!("{}able", singular(&snake(relation_name))));
            Relation {
                parent_key: string("parentKey", parent_model.key.clone()),
                foreign: string("relatedKey", related.key.clone()),
                pivot: Some(Pivot {
                    table: string("table", plural(&morph_name)),
                    foreign_pivot_key: string("foreignPivotKey", format!("{morph_name}_id")),
                    related_pivot_key: string("relatedPivotKey", format!("{related_snake}_id")),
                    morph: Some((
                        format!("{morph_name}_type"),
                        morph_value(lighthouse, &parent_model, &parent.name),
                    )),
                }),
                ..base
            }
        }
        RelationKind::MorphedByMany => {
            let morph_name = string("morphName", format!("{}able", singular(&parent_snake)));
            Relation {
                parent_key: string("parentKey", parent_model.key.clone()),
                foreign: string("relatedKey", related.key.clone()),
                pivot: Some(Pivot {
                    table: string("table", plural(&morph_name)),
                    foreign_pivot_key: string("foreignPivotKey", format!("{parent_snake}_id")),
                    related_pivot_key: string("relatedPivotKey", format!("{morph_name}_id")),
                    morph: Some((
                        format!("{morph_name}_type"),
                        morph_value(lighthouse, &related, related_type),
                    )),
                }),
                ..base
            }
        }
    })
}

/// The `@morphTo` relation of a field: its columns and the object types it may return.
pub(crate) fn morph_to(
    document: &Document,
    lighthouse: &Lighthouse,
    parent: &TypeDef,
    field: &FieldDef,
    directive: &Directive,
) -> Result<MorphTo, SchemaError> {
    let name = snake(directive.string("relation").unwrap_or(&field.name));
    let return_type = field.ty.base();
    let members: Vec<String> = match document.get(return_type).map(|ty| &ty.kind) {
        Some(Kind::Union { members }) => members.clone(),
        Some(Kind::Interface { .. }) => document
            .types
            .values()
            .filter(
                |ty| matches!(&ty.kind, Kind::Object { implements, .. } if implements.iter().any(|i| i == return_type)),
            )
            .map(|ty| ty.name.clone())
            .collect(),
        Some(Kind::Object { .. }) => vec![return_type.to_owned()],
        _ => {
            return Err(error(
                parent,
                field,
                "@morphTo needs an object, interface or union type.",
            ));
        }
    };

    let targets = members
        .into_iter()
        .map(|type_name| {
            let model = model_for_type(document, lighthouse, &type_name);
            let morph = morph_value(lighthouse, &model, &type_name);
            let mut values = vec![morph.clone(), type_name.clone(), model.name.clone()];
            values.extend(
                lighthouse
                    .morphs
                    .iter()
                    .filter(|(_, value)| **value == morph)
                    .map(|(name, _)| name.clone()),
            );
            MorphTarget {
                type_name,
                model,
                values,
            }
        })
        .collect();

    Ok(MorphTo {
        id_column: directive
            .string("id")
            .map_or_else(|| format!("{name}_id"), str::to_owned),
        type_column: directive
            .string("type")
            .map_or_else(|| format!("{name}_type"), str::to_owned),
        targets,
    })
}

/// The relation behind a field with a relation directive (not `@morphTo`).
pub(crate) fn relation_of_field(
    document: &Document,
    lighthouse: &Lighthouse,
    parent: &TypeDef,
    field: &FieldDef,
) -> Option<Result<Relation, SchemaError>> {
    let directive = field
        .directives()
        .iter()
        .find(|directive| RelationKind::from_directive(&directive.name).is_some())?;
    let kind = RelationKind::from_directive(&directive.name)?;
    let related_type = document
        .paginated
        .get(&(parent.name.clone(), field.name.clone()))
        .map_or_else(|| field.ty.base().to_owned(), |pagination| pagination.node.clone());

    Some(relation(
        document,
        lighthouse,
        parent,
        field,
        directive,
        kind,
        &related_type,
    ))
}

fn check_args(
    document: &Document,
    lighthouse: &Lighthouse,
    model: &ModelRef,
    defs: &[InputValueDef],
    place: &str,
    visited: &mut std::collections::HashSet<String>,
) -> Result<(bool, bool), SchemaError> {
    let mut rules = false;
    let mut hash = false;

    for def in defs {
        let sets = parse_rules(def)
            .map_err(|message| SchemaError::definition(format!("{place}({}:): {message}", def.name)))?;
        rules |= !sets.is_empty();
        hash |= def.has_directive("hash");

        for directive in def.directives_named("scope") {
            let name = directive.string("name").unwrap_or(&def.name);
            if !lighthouse.scopes.contains_key(&(model.name.clone(), name.to_owned())) {
                return Err(SchemaError::definition(format!(
                    "{place}({}:): no scope [{name}] is registered for the model [{}].",
                    def.name, model.name
                )));
            }
        }

        if def.has_directive("search") && !lighthouse.searches.contains_key(&model.name) {
            return Err(SchemaError::definition(format!(
                "{place}({}:): @search needs a search registered for the model [{}].",
                def.name, model.name
            )));
        }

        if let Some(directive) = def.directive("whereConditions")
            && let Some(handler) = super::args::where_handler(directive.args.get("handler"))
        {
            let name = match handler {
                async_graphql::Value::String(name) if !name.is_empty() => name,
                _ => {
                    return Err(SchemaError::definition(format!(
                        "{place}({}:): @whereConditions(handler:) must be a non-empty string.",
                        def.name
                    )));
                }
            };
            if !lighthouse.builder_methods.contains_key(name) {
                return Err(SchemaError::definition(format!(
                    "{place}({}:): no builder method [{name}] is registered for @whereConditions(handler:).",
                    def.name
                )));
            }
        }

        if let Some(directive) = def.directive("whereHasConditions")
            && super::args::where_handler(directive.args.get("handler")).is_some()
        {
            return Err(SchemaError::definition(format!(
                "{place}({}:): @whereHasConditions(handler:) is not supported; remove it or use @whereConditions(handler:).",
                def.name
            )));
        }

        if let Some(directive) = def.directive("where")
            && let Some(operator) = directive.string("operator")
            && crate::query::Operator::parse(operator).is_none()
        {
            return Err(SchemaError::definition(format!(
                "{place}({}:): the @where operator [{operator}] is not supported.",
                def.name
            )));
        }

        if let Some(ty) = document.get(def.ty.base())
            && let crate::schema::Kind::Input { fields } = &ty.kind
            && visited.insert(ty.name.clone())
        {
            rules |= ty.has_directive("validator");
            let (nested_rules, nested_hash) = check_args(document, lighthouse, model, fields, place, visited)?;
            rules |= nested_rules;
            hash |= nested_hash;
        }
    }

    Ok((rules, hash))
}

/// Plan a field of an object type.
pub(crate) fn plan_field(
    document: &Document,
    lighthouse: &Lighthouse,
    ty: &TypeDef,
    field: &FieldDef,
) -> Result<FieldPlan, SchemaError> {
    let pagination = document.paginated.get(&(ty.name.clone(), field.name.clone())).cloned();
    let return_type = pagination
        .as_ref()
        .map_or_else(|| field.ty.base().to_owned(), |pagination| pagination.node.clone());

    let model_directive = field
        .directives()
        .iter()
        .filter(|directive| !lighthouse.directive_map.contains_key(&directive.name))
        .find_map(|directive| directive.string("model").filter(|_| directive.name != "can"));
    let mut model = match model_directive {
        Some(class) => model_by_class(lighthouse, class),
        None => model_for_type(document, lighthouse, &return_type),
    };
    if model_directive.is_none()
        && let Some(table) = document
            .get(&return_type)
            .and_then(|ty| ty.directive("model"))
            .and_then(|directive| directive.string("table"))
    {
        table.clone_into(&mut model.table);
    }

    let mut resolver = None;
    let mut scopes = Vec::new();
    let mut builder = None;

    let mut middleware = lighthouse.field_middleware.clone();
    for directive in field.directives() {
        if let Some(extension) = lighthouse.directive_map.get(&directive.name) {
            let directive = std::sync::Arc::new(crate::schema::extensions::hydrate(document, directive.clone()));
            if let Some(wrapper) = extension.bind(&directive) {
                middleware.push(wrapper);
            }
            if let Some(found) = extension.bind_resolver(&directive) {
                if resolver.is_some() {
                    return Err(error(ty, field, "a field can have only one resolver directive."));
                }
                resolver = Some(Resolver::Custom(found));
            }
            continue;
        }
        let found = match directive.name.as_str() {
            "all" => Some(Resolver::All),
            "find" => Some(Resolver::Find),
            "first" => Some(Resolver::First),
            "paginate" if directive.has("resolver") => {
                if directive.args.get("type").is_some_and(|value| {
                    !matches!(value, async_graphql::Value::Null) && directive.string("type").is_none()
                }) {
                    return Err(error(
                        ty,
                        field,
                        "The pagination type of @paginate resolver must be PAGINATOR, SIMPLE or CONNECTION.",
                    ));
                }
                if directive.has("model") || directive.has("builder") {
                    return Err(error(
                        ty,
                        field,
                        "@paginate resolver, model and builder are mutually exclusive.",
                    ));
                }
                let name = directive.string("resolver").unwrap_or_default();
                let found = lighthouse
                    .resolvers
                    .get(name)
                    .or_else(|| {
                        name.strip_suffix("@__invoke")
                            .and_then(|short| lighthouse.resolvers.get(short))
                    })
                    .ok_or_else(|| error(ty, field, format!("no resolver [{name}] is registered for @paginate.")))?;
                let pagination = pagination
                    .clone()
                    .ok_or_else(|| error(ty, field, "@paginate resolver needs generated pagination metadata."))?;
                Some(Resolver::CustomPaginate(pagination, found.clone()))
            }
            "paginate" => pagination.clone().map(Resolver::Paginate),
            "count" | "aggregate" => {
                let relation_value = match directive.string("relation") {
                    Some(relation_name) => {
                        let relation_value = ty
                            .field(relation_name)
                            .and_then(|relation_field| relation_of_field(document, lighthouse, ty, relation_field))
                            .ok_or_else(|| {
                                error(
                                    ty,
                                    field,
                                    format!(
                                        "@{} needs a relation field [{relation_name}] with a relation directive on the same type.",
                                        directive.name
                                    ),
                                )
                            })??;
                        model = relation_value.related.clone();
                        Some(relation_value)
                    }
                    None => {
                        if let Some(class) = directive.string("model") {
                            model = model_by_class(lighthouse, class);
                        } else {
                            return Err(error(
                                ty,
                                field,
                                format!("@{} needs a `relation` or a `model`.", directive.name),
                            ));
                        }
                        None
                    }
                };

                if directive.name == "count" {
                    let columns = directive.strings("columns").unwrap_or_else(|| vec!["*".to_owned()]);
                    Some(Resolver::Count {
                        relation: relation_value,
                        column: columns.first().cloned().unwrap_or_else(|| "*".to_owned()),
                        distinct: directive.bool("distinct").unwrap_or(false),
                    })
                } else {
                    let function_name = directive.string("function").unwrap_or("COUNT");
                    let function = Aggregate::parse(function_name)
                        .ok_or_else(|| error(ty, field, format!("unknown aggregate function [{function_name}]")))?;
                    Some(Resolver::Aggregate {
                        relation: relation_value,
                        column: directive.string("column").unwrap_or("*").to_owned(),
                        function,
                    })
                }
            }
            name if RelationKind::from_directive(name).is_some() => {
                let kind = RelationKind::from_directive(name).ok_or_else(|| error(ty, field, "unknown relation"))?;
                let relation_value = relation(document, lighthouse, ty, field, directive, kind, &return_type)?;
                model = relation_value.related.clone();
                Some(Resolver::Relation(relation_value, pagination.clone()))
            }
            "morphTo" => Some(Resolver::MorphTo(morph_to(document, lighthouse, ty, field, directive)?)),
            "create" => Some(Resolver::Create),
            "createMany" => Some(Resolver::CreateMany),
            "update" => Some(Resolver::Update),
            "updateMany" => Some(Resolver::UpdateMany),
            "upsert" => Some(Resolver::Upsert(
                directive.strings("identifyingColumns").unwrap_or_default(),
            )),
            "upsertMany" => Some(Resolver::UpsertMany(
                directive.strings("identifyingColumns").unwrap_or_default(),
            )),
            "delete" => Some(Resolver::Delete),
            "forceDelete" => Some(Resolver::ForceDelete),
            "restore" => Some(Resolver::Restore),
            "namespaced" => Some(Resolver::Namespaced),
            "lighthouseNodeField" => Some(Resolver::Node),
            "auth" => Some(Resolver::Auth),
            "field" => {
                let name = directive.string("resolver").unwrap_or_default();
                let found = lighthouse
                    .resolvers
                    .get(name)
                    .or_else(|| {
                        name.strip_suffix("@__invoke")
                            .and_then(|short| lighthouse.resolvers.get(short))
                    })
                    .ok_or_else(|| error(ty, field, format!("no resolver [{name}] is registered for @field.")))?;
                Some(Resolver::Custom(found.clone()))
            }
            "method" => {
                let name = directive.string("name").unwrap_or(&field.name).to_owned();
                let parent_model = model_for_type(document, lighthouse, &ty.name);
                if !lighthouse.methods.contains_key(&(ty.name.clone(), name.clone()))
                    && !lighthouse
                        .methods
                        .contains_key(&(parent_model.name.clone(), name.clone()))
                {
                    return Err(error(
                        ty,
                        field,
                        format!("no method [{name}] is registered for the type [{}].", ty.name),
                    ));
                }
                Some(Resolver::Method(name))
            }
            _ => None,
        };

        if let Some(found) = found {
            if resolver.is_some() {
                return Err(error(ty, field, "a field can have only one resolver directive."));
            }
            resolver = Some(found);
        }

        if !matches!(directive.name.as_str(), "with" | "withCount")
            && let Some(names) = directive.strings("scopes")
        {
            scopes.extend(names);
        }

        if let Some(name) = directive
            .string("builder")
            .filter(|_| matches!(directive.name.as_str(), "all" | "paginate"))
        {
            if !lighthouse.builders.contains_key(name) {
                return Err(error(ty, field, format!("no builder [{name}] is registered.")));
            }
            builder = Some(name.to_owned());
        }
    }

    let resolver = resolver.unwrap_or_else(|| {
        let attribute = field
            .directive("rename")
            .and_then(|directive| directive.string("attribute"))
            .unwrap_or(&field.name);
        Resolver::Attribute(attribute.to_owned())
    });

    for scope in &scopes {
        if !lighthouse.scopes.contains_key(&(model.name.clone(), scope.clone())) {
            return Err(error(
                ty,
                field,
                format!("no scope [{scope}] is registered for the model [{}].", model.name),
            ));
        }
    }

    let (has_rules, has_hash) = check_args(
        document,
        lighthouse,
        &model,
        &field.args,
        &format!("[{}.{}]", ty.name, field.name),
        &mut std::collections::HashSet::new(),
    )?;

    let deletes = matches!(resolver, Resolver::Delete | Resolver::ForceDelete | Resolver::Restore);
    let where_key = super::args::has_where_key(document, &field.args, deletes.then_some(return_type.as_str()));
    let has_query_args = || where_key || has_builder_args(document, &field.args);

    if deletes && field.args.is_empty() {
        return Err(error(
            ty,
            field,
            "@delete needs an argument that identifies the models.",
        ));
    }

    let guards = field
        .directive("guard")
        .or_else(|| ty.directive("guard"))
        .map(|directive| directive.strings("with").unwrap_or_default());

    // `@canFind`, `@canRoot`, `@canResolved`, `@canQuery` and `@canModel` are `@can` with one mode each.
    let cans: Vec<Directive> = field
        .directives()
        .iter()
        .filter_map(|directive| {
            let flag = match directive.name.as_str() {
                "can" | "canFind" | "canModel" => None,
                "canRoot" => Some("root"),
                "canResolved" => Some("resolved"),
                "canQuery" => Some("query"),
                _ => return None,
            };
            let mut can = directive.clone();
            can.name = "can".to_owned();
            if let Some(flag) = flag {
                can = can.arg(flag, true);
            }
            Some(can)
        })
        .collect();

    for can in &cans {
        let can_model = match can.string("model") {
            Some(class) => class_basename(class).to_owned(),
            None if can.bool("root").unwrap_or(false) => model_for_type(document, lighthouse, &ty.name).name,
            None => model.name.clone(),
        };
        for ability in can.strings("ability").unwrap_or_default() {
            if lighthouse.gate_for(Some(&can_model), &ability).is_none() {
                return Err(error(
                    ty,
                    field,
                    format!("no gate or policy is registered for the ability [{ability}]."),
                ));
            }
        }
        if let Some(action) = can.string("action")
            && !matches!(action, "EXCEPTION_PASS" | "EXCEPTION_NOT_AUTHORIZED" | "RETURN_VALUE")
        {
            return Err(error(ty, field, format!("unknown @can action [{action}].")));
        }
    }

    let mut field_conditions = Vec::new();
    let mut field_orders = Vec::new();

    for directive in field.directives() {
        match directive.name.as_str() {
            "eq" | "where" | "like" => {
                let Some(column) = directive.string("key") else {
                    return Err(error(
                        ty,
                        field,
                        format!("@{} on a field needs a `key`.", directive.name),
                    ));
                };
                let value = directive.args.get("value").cloned().map(to_json).unwrap_or(Json::Null);
                let condition = match directive.name.as_str() {
                    "eq" => Some(Condition::eq(column, value)),
                    "like" => like_condition(column.to_owned(), directive.string("template"), &value),
                    _ => Some(where_condition(column.to_owned(), directive, value).map_err(|e| error(ty, field, e))?),
                };
                field_conditions.extend(condition);
            }
            "orderBy" => {
                let Some(column) = directive.string("column") else {
                    return Err(error(ty, field, "@orderBy on a field needs a `column`."));
                };
                field_orders.push(Order {
                    column: column.to_owned(),
                    descending: directive
                        .string("direction")
                        .is_some_and(|d| d.eq_ignore_ascii_case("DESC")),
                });
            }
            _ => {}
        }
    }

    if matches!(resolver, Resolver::Find | Resolver::First)
        && !has_query_args()
        && field_conditions.is_empty()
        && scopes.is_empty()
        && matches!(resolver, Resolver::Find)
    {
        return Err(error(
            ty,
            field,
            "@find needs arguments with query directives such as @eq to find a model.",
        ));
    }

    let model_type = match &resolver {
        Resolver::Relation(relation, _) => relation.related_type.clone(),
        _ => return_type.clone(),
    };
    let field_builders: Vec<(String, Json)> = field
        .directives_named("builder")
        .filter_map(|directive| {
            Some((
                directive.string("method")?.to_owned(),
                directive.args.get("value").cloned().map_or(Json::Null, to_json),
            ))
        })
        .collect();
    for (method, _) in &field_builders {
        if !lighthouse.builder_methods.contains_key(method) {
            return Err(error(ty, field, format!("no builder method [{method}] is registered.")));
        }
    }

    if field
        .directive("paginate")
        .is_some_and(|directive| directive.has("resolver"))
        && (!scopes.is_empty()
            || has_query_args()
            || !field_conditions.is_empty()
            || !field_orders.is_empty()
            || !field_builders.is_empty()
            || field.has_directive("whereAuth"))
    {
        return Err(error(
            ty,
            field,
            "@paginate resolver cannot apply query constraints; resolve scoped data in the callback.",
        ));
    }

    let mut withs = Vec::new();
    for directive in field.directives() {
        let count = match directive.name.as_str() {
            "with" => false,
            "withCount" => true,
            _ => continue,
        };
        let Some(relation_name) = directive.string("relation") else {
            return Err(error(ty, field, format!("@{} needs a `relation`.", directive.name)));
        };
        let relation = ty
            .field(relation_name)
            .and_then(|relation_field| relation_of_field(document, lighthouse, ty, relation_field))
            .ok_or_else(|| {
                error(
                    ty,
                    field,
                    format!(
                        "@{} needs a relation field [{relation_name}] with a relation directive on [{}].",
                        directive.name, ty.name
                    ),
                )
            })??;
        let scopes = directive.strings("scopes").unwrap_or_default();
        for scope in &scopes {
            if !lighthouse
                .scopes
                .contains_key(&(relation.related.name.clone(), scope.clone()))
            {
                return Err(error(
                    ty,
                    field,
                    format!(
                        "no scope [{scope}] is registered for the model [{}].",
                        relation.related.name
                    ),
                ));
            }
        }
        withs.push(EagerLoadSpec {
            relation: relation_name.to_owned(),
            count,
            scopes,
        });
    }

    let lazy_loads: Vec<String> = field
        .directives_named("lazyLoad")
        .flat_map(|directive| directive.strings("relations").unwrap_or_default())
        .collect();
    for relation_name in &lazy_loads {
        let found = document
            .get(&model_type)
            .and_then(|related| Some((related, related.field(relation_name)?)))
            .and_then(|(related, relation_field)| relation_of_field(document, lighthouse, related, relation_field));
        if found.is_none() {
            return Err(error(
                ty,
                field,
                format!(
                    "@lazyLoad needs a relation field [{relation_name}] with a relation directive on [{model_type}]."
                ),
            ));
        }
    }

    let events: Vec<String> = field
        .directives_named("event")
        .filter_map(|directive| directive.string("dispatch").map(str::to_owned))
        .collect();
    for event in &events {
        if !lighthouse.events.contains_key(event) {
            return Err(error(
                ty,
                field,
                format!("no listener is registered for the event [{event}]."),
            ));
        }
    }

    let validator = field.directive("validator").map(|directive| {
        directive.string("class").map_or_else(
            || format!("{}Validator", crate::naming::studly(&field.name)),
            str::to_owned,
        )
    });
    if let Some(name) = &validator
        && !lighthouse.validators.contains_key(name)
    {
        return Err(error(ty, field, format!("no validator [{name}] is registered.")));
    }

    let cache = field.directive("cache").map(|directive| CacheSpec {
        max_age: directive.int("maxAge").and_then(|age| u64::try_from(age).ok()),
        private: directive.bool("private").unwrap_or(false),
    });
    let clear_caches: Vec<Directive> = field.directives_named("clearCache").cloned().collect();
    let global_id = field.has_directive("globalId");
    let throttle = field.directive("throttle").cloned();

    let simple = middleware.is_empty()
        && matches!(resolver, Resolver::Attribute(_))
        && guards.is_none()
        && cans.is_empty()
        && throttle.is_none()
        && !global_id
        && withs.is_empty()
        && events.is_empty()
        && cache.is_none()
        && clear_caches.is_empty();

    let where_auth = field
        .directive("whereAuth")
        .and_then(|directive| directive.string("relation"))
        .map(str::to_owned);
    if let Some(relation_name) = &where_auth {
        let found = document
            .get(&model_type)
            .and_then(|related| Some((related, related.field(relation_name)?)))
            .and_then(|(related, relation_field)| relation_of_field(document, lighthouse, related, relation_field));
        if found.is_none() {
            return Err(error(
                ty,
                field,
                format!(
                    "@whereAuth needs a relation field [{relation_name}] with a relation directive on [{model_type}]."
                ),
            ));
        }
    }

    if deletes && where_key && cans.iter().any(|can| can.bool("resolved") == Some(true)) {
        return Err(error(
            ty,
            field,
            "Cannot authorize after writing models with @whereKey. Use @canFind or @canQuery.",
        ));
    }

    // Only model queries consume key filters. In particular, do not synthesize
    // missing attributes on create/update inputs or change custom resolver arguments.
    let has_where_key = where_key
        && matches!(
            resolver,
            Resolver::All
                | Resolver::Find
                | Resolver::First
                | Resolver::Paginate(_)
                | Resolver::Count { .. }
                | Resolver::Aggregate { .. }
                | Resolver::Relation(..)
                | Resolver::MorphTo(_)
                | Resolver::Delete
                | Resolver::ForceDelete
                | Resolver::Restore
        );

    Ok(FieldPlan {
        #[cfg(feature = "laravel")]
        enhancement: false,
        middleware,
        where_auth,
        model_type,
        field_builders,
        global_id,
        withs,
        lazy_loads,
        events,
        cache,
        clear_caches,
        validator,
        simple,
        parent: ty.name.clone(),
        field: field.clone(),
        resolver,
        model,
        guards,
        cans,
        throttle,
        injects: field
            .directives_named("inject")
            .filter_map(|directive| {
                Some((
                    directive.string("context")?.to_owned(),
                    directive.string("name")?.to_owned(),
                ))
            })
            .collect(),
        trim: field.has_directive("trim") || lighthouse.settings.trim_strings,
        empty_to_null: field.has_directive("convertEmptyStringsToNull")
            || lighthouse.settings.convert_empty_strings_to_null,
        field_conditions,
        field_orders,
        scopes,
        builder,
        has_rules,
        has_hash,
        has_where_key,
    })
}
