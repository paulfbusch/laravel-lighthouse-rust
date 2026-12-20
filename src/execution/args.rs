//! The argument pipeline: enum values, sanitizing, `@rules`, `@hash`, `@inject`, `@spread`/`@rename`/`@drop`, and the
//! query builder directives on arguments.

use serde_json::{Map, Value as Json};

use super::plan::FieldPlan;
use super::value::Enums;
use crate::datasource::{Context, DataSource, Row};
use crate::error::{Error, Result};
use crate::query::{Condition, DatePart, Operator, Order, TextPosition, Trashed};
use crate::registry::{Lighthouse, ValidatorFn};
use crate::rules::{FieldRules, RuleSpec, ValueKind};
use crate::schema::{Directive, Document, HasDirectives, InputValueDef, Kind, Ty};

/// The input fields of an input object type.
fn input_fields<'a>(document: &'a Document, ty: &Ty) -> Option<&'a [InputValueDef]> {
    let def = document.get(ty.base())?;

    match &def.kind {
        Kind::Input { fields } => Some(fields),
        _ => None,
    }
}

/// A nested mutation starts a separate model selection. Recursive input types
/// only need to be inspected once in each context.
pub(crate) fn has_where_key(document: &Document, defs: &[InputValueDef], parent: Option<&str>) -> bool {
    fn contains<'a>(
        document: &'a Document,
        defs: &'a [InputValueDef],
        parent: Option<&str>,
        visited: &mut std::collections::HashSet<(&'a str, bool)>,
    ) -> bool {
        defs.iter().any(|def| {
            if parent.is_some_and(|ty| super::nested::is_write(document, ty, def)) {
                return false;
            }
            let parent = parent.filter(|_| def.has_directive("spread"));
            def.has_directive("whereKey")
                || input_fields(document, &def.ty).is_some_and(|fields| {
                    visited.insert((def.ty.base(), parent.is_some())) && contains(document, fields, parent, visited)
                })
        })
    }

    contains(document, defs, parent, &mut std::collections::HashSet::new())
}

/// The dynamic schema leaves input field defaults and singleton lists to the resolver.
/// Coerce them before ID conversion, validation and builder directives run.
pub(crate) fn coerce_filters<'a>(
    document: &'a Document,
    defs: &'a [InputValueDef],
    args: &mut Row,
    parent: Option<&str>,
    expanding: &mut Vec<&'a InputValueDef>,
) -> Result<()> {
    for def in defs {
        // A filter default must never start a write or opt out of an existing scope.
        if def.has_directive("withoutGlobalScopes")
            || def.has_directive("trashed")
            || parent.is_some_and(|ty| super::nested::is_write(document, ty, def))
        {
            if !expanding.is_empty() {
                args.remove(&def.name);
            }
            continue;
        }
        let (value, defaulted) = if let Some(value) = args.get_mut(&def.name) {
            (value, false)
        } else {
            let Some(default) = &def.default else { continue };
            if expanding.contains(&def) {
                return Err(Error::internal("Cyclic input field default."));
            }
            expanding.push(def);
            let value = args
                .entry(&def.name)
                .or_insert_with(|| super::value::to_json(default.clone()));
            (value, true)
        };

        let parent = parent.filter(|_| def.has_directive("spread"));
        coerce_filter_value(document, &def.ty, value, parent, expanding)?;
        if defaulted {
            expanding.pop();
        }
    }

    Ok(())
}

fn coerce_filter_value<'a>(
    document: &'a Document,
    ty: &Ty,
    value: &mut Json,
    parent: Option<&str>,
    expanding: &mut Vec<&'a InputValueDef>,
) -> Result<()> {
    if value.is_null() {
        return Ok(());
    }
    if let Some(item) = ty.item() {
        if !value.is_array() {
            *value = Json::Array(vec![value.take()]);
        }
        if let Json::Array(items) = value {
            for value in items {
                coerce_filter_value(document, item, value, parent, expanding)?;
            }
        }
    } else if let Json::Object(row) = value
        && let Some(fields) = input_fields(document, ty)
    {
        coerce_filters(document, fields, row, parent, expanding)?;
    }
    Ok(())
}

/// Map enum names to internal values, trim strings and turn empty strings into null.
pub(crate) fn prepare(
    document: &Document,
    enums: &Enums,
    defs: &[InputValueDef],
    args: &mut Row,
    trim: bool,
    empty: bool,
) {
    for def in defs {
        if let Some(value) = args.get_mut(&def.name) {
            if let Some(directive) = def.directive("globalId") {
                decode_global_ids(value, directive.string("decode").unwrap_or("ARRAY"));
                continue;
            }
            let trim = trim || def.has_directive("trim");
            let empty = empty || def.has_directive("convertEmptyStringsToNull");
            prepare_value(document, enums, &def.ty, value, trim, empty);
        }
    }
}

fn decode_global_ids(value: &mut Json, mode: &str) {
    match value {
        Json::Array(items) => {
            for item in items {
                decode_global_ids(item, mode);
            }
        }
        Json::String(text) => {
            if let Some((type_name, id)) = super::resolve::decode_global_id(text) {
                let id = id.parse::<i64>().map_or_else(|_| Json::String(id.clone()), Json::from);
                *value = match mode {
                    "TYPE" => Json::String(type_name),
                    "ID" => id,
                    _ => Json::Array(vec![Json::String(type_name), id]),
                };
            }
        }
        _ => {}
    }
}

fn prepare_value(document: &Document, enums: &Enums, ty: &Ty, value: &mut Json, trim: bool, empty: bool) {
    match ty.nullable() {
        Ty::List(item) => {
            if let Json::Array(items) = value {
                for item_value in items {
                    prepare_value(document, enums, item, item_value, trim, empty);
                }
            }
        }
        Ty::Named(name) => match document.get(name).map(|def| &def.kind) {
            Some(Kind::Enum { .. }) => {
                if let Some(internal) = value.as_str().and_then(|text| enums.internal(name, text)) {
                    *value = internal;
                }
            }
            Some(Kind::Input { fields }) => {
                if let Json::Object(row) = value {
                    prepare(document, enums, fields, row, trim, empty);
                }
            }
            _ => {
                if let Json::String(text) = value {
                    if trim {
                        let trimmed = text.trim();
                        if trimmed.len() != text.len() {
                            *text = trimmed.to_owned();
                        }
                    }

                    if empty && text.is_empty() {
                        *value = Json::Null;
                        return;
                    }

                    // Integer IDs arrive as strings; compare them as integers so typed databases match them.
                    if name == "ID"
                        && let Ok(int) = text.parse::<i64>()
                        && int.to_string() == *text
                    {
                        *value = Json::from(int);
                    }
                }
            }
        },
        Ty::NonNull(_) => {}
    }
}

fn value_kind(ty: &Ty) -> ValueKind {
    if ty.is_list() {
        return ValueKind::List;
    }

    match ty.base() {
        "Int" | "Float" => ValueKind::Number,
        "String" | "ID" => ValueKind::String,
        _ => ValueKind::Other,
    }
}

/// One `@rules` directive: the rules, the custom attribute and the custom messages.
pub(crate) type RuleSet = (Vec<RuleSpec>, Option<String>, Vec<(String, String)>);

/// Parse the `@rules` of an argument or input field.
///
/// # Errors
///
/// A message for an unknown rule.
pub(crate) fn parse_rules(def: &InputValueDef) -> std::result::Result<Vec<RuleSet>, String> {
    let mut sets = parse_rules_named(def, "rules")?;
    sets.extend(parse_rules_named(def, "rulesForArray")?);
    Ok(sets)
}

/// Parse the `@rules` or `@rulesForArray` directives of an argument.
pub(crate) fn parse_rules_named(def: &InputValueDef, name: &str) -> std::result::Result<Vec<RuleSet>, String> {
    def.directives_named(name)
        .map(|directive| {
            let rules = directive
                .strings("apply")
                .unwrap_or_default()
                .iter()
                .map(|rule| RuleSpec::parse(rule))
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let attribute = directive.string("attribute").map(str::to_owned);
            let messages = match directive.args.get("messages") {
                Some(async_graphql::Value::List(items)) => items
                    .iter()
                    .filter_map(|item| match item {
                        async_graphql::Value::Object(map) => {
                            let rule = map.get("rule")?;
                            let message = map.get("message")?;
                            match (rule, message) {
                                (async_graphql::Value::String(rule), async_graphql::Value::String(message)) => {
                                    Some((rule.clone(), message.clone()))
                                }
                                _ => None,
                            }
                        }
                        _ => None,
                    })
                    .collect(),
                Some(async_graphql::Value::Object(map)) => map
                    .iter()
                    .filter_map(|(rule, message)| match message {
                        async_graphql::Value::String(message) => Some((rule.to_string(), message.clone())),
                        _ => None,
                    })
                    .collect(),
                _ => Vec::new(),
            };

            Ok((rules, attribute, messages))
        })
        .collect()
}

/// Collect the `@rules` that apply to the given arguments, at concrete paths.
pub(crate) fn collect_rules(
    lighthouse: &Lighthouse,
    document: &Document,
    defs: &[InputValueDef],
    args: &Row,
    prefix: &str,
    nested_lists: bool,
    out: &mut Vec<FieldRules>,
) -> Result<()> {
    for def in defs {
        let path = if prefix.is_empty() {
            def.name.clone()
        } else {
            format!("{prefix}.{}", def.name)
        };
        let value = args.get(&def.name);

        // Rules were checked when the schema was built. `@rules` on a list checks each item, like Lighthouse;
        // `@rulesForArray` checks the list itself.
        let item_type = def.ty.item();
        if let Ok(sets) = parse_rules_named(def, "rules") {
            for (rules, attribute, messages) in sets {
                match (item_type, value) {
                    (Some(item), Some(Json::Array(items))) => {
                        for index in 0..items.len() {
                            out.push(FieldRules {
                                path: format!("{path}.{index}"),
                                rules: rules.clone(),
                                attribute: attribute.clone(),
                                messages: messages.clone(),
                                kind: value_kind(item),
                            });
                        }
                    }
                    (Some(_), _) => {}
                    (None, _) => out.push(FieldRules {
                        path: path.clone(),
                        rules,
                        attribute,
                        messages,
                        kind: value_kind(&def.ty),
                    }),
                }
            }
        }
        if let Ok(sets) = parse_rules_named(def, "rulesForArray") {
            for (rules, attribute, messages) in sets {
                out.push(FieldRules {
                    path: path.clone(),
                    rules,
                    attribute,
                    messages,
                    kind: ValueKind::List,
                });
            }
        }

        let Some(fields) = input_fields(document, &def.ty) else {
            continue;
        };
        let validator = input_validator(lighthouse, document, def.ty.base());

        if let Some(value) = value {
            visit_inputs(value, &path, nested_lists, &mut |row, path| {
                if let Some(validator) = validator {
                    out.extend(validator_rules(validator.as_ref(), row, path)?);
                }
                collect_rules(lighthouse, document, fields, row, path, nested_lists, out)
            })?;
        }
    }
    Ok(())
}

/// Visit the same input objects for validation and filtering. Only validation needs indexed paths.
fn visit_inputs(
    value: &Json,
    path: &str,
    nested_lists: bool,
    visit: &mut impl FnMut(&Row, &str) -> Result<()>,
) -> Result<()> {
    match value {
        Json::Object(row) => visit(row, path)?,
        Json::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                if nested_lists || item.is_object() {
                    let indexed = (!path.is_empty()).then(|| format!("{path}.{index}"));
                    visit_inputs(item, indexed.as_deref().unwrap_or_default(), nested_lists, visit)?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// The validator of an input type with `@validator`.
fn input_validator<'a>(lighthouse: &'a Lighthouse, document: &Document, type_name: &str) -> Option<&'a ValidatorFn> {
    let directive = document.get(type_name)?.directive("validator")?;
    let name = directive
        .string("class")
        .map_or_else(|| format!("{type_name}Validator"), str::to_owned);
    lighthouse.validators.get(&name)
}

/// A registered validator function.
pub(crate) type ValidatorFnRef = dyn Fn(&Row) -> Vec<(String, Vec<String>)> + Send + Sync;

/// The rules a `@validator` returns, at paths under `prefix`.
pub(crate) fn validator_rules(validator: &ValidatorFnRef, input: &Row, prefix: &str) -> Result<Vec<FieldRules>> {
    validator(input)
        .into_iter()
        .map(|(field, rules)| {
            let rules = rules
                .iter()
                .map(|rule| RuleSpec::parse(rule))
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|_| {
                    Error::internal("A registered validator returned an unsupported or malformed validation rule.")
                })?;
            let kind = match input.get(&field) {
                Some(Json::Number(_)) => ValueKind::Number,
                Some(Json::Array(_)) => ValueKind::List,
                Some(Json::String(_)) => ValueKind::String,
                _ => ValueKind::Other,
            };
            Ok(FieldRules {
                path: if prefix.is_empty() {
                    field
                } else {
                    format!("{prefix}.{field}")
                },
                rules,
                attribute: None,
                messages: Vec::new(),
                kind,
            })
        })
        .collect()
}

/// The paths of the values that `@hash` transforms.
fn hash_paths(
    document: &Document,
    defs: &[InputValueDef],
    args: &Row,
    prefix: &mut Vec<PathSeg>,
    out: &mut Vec<Vec<PathSeg>>,
) {
    for def in defs {
        let Some(value) = args.get(&def.name) else { continue };
        prefix.push(PathSeg::Key(def.name.clone()));

        if def.has_directive("hash") {
            match value {
                Json::String(_) => out.push(prefix.clone()),
                Json::Array(items) => {
                    for (index, item) in items.iter().enumerate() {
                        if item.is_string() {
                            let mut path = prefix.clone();
                            path.push(PathSeg::Index(index));
                            out.push(path);
                        }
                    }
                }
                _ => {}
            }
        } else if let Some(fields) = input_fields(document, &def.ty) {
            match value {
                Json::Object(row) => hash_paths(document, fields, row, prefix, out),
                Json::Array(items) => {
                    for (index, item) in items.iter().enumerate() {
                        if let Json::Object(row) = item {
                            prefix.push(PathSeg::Index(index));
                            hash_paths(document, fields, row, prefix, out);
                            prefix.pop();
                        }
                    }
                }
                _ => {}
            }
        }

        prefix.pop();
    }
}

#[derive(Debug, Clone)]
enum PathSeg {
    Key(String),
    Index(usize),
}

fn value_at<'a>(args: &'a mut Row, path: &[PathSeg]) -> Option<&'a mut Json> {
    let (PathSeg::Key(first), rest) = path.split_first()? else {
        return None;
    };
    let mut current = args.get_mut(first)?;

    for segment in rest {
        current = match (segment, current) {
            (PathSeg::Key(key), Json::Object(row)) => row.get_mut(key)?,
            (PathSeg::Index(index), Json::Array(items)) => items.get_mut(*index)?,
            _ => return None,
        };
    }

    Some(current)
}

/// Apply `@hash` through the data source.
pub(crate) async fn transform(
    document: &Document,
    defs: &[InputValueDef],
    args: &mut Row,
    source: &dyn DataSource,
) -> Result<()> {
    let mut paths = Vec::new();
    hash_paths(document, defs, args, &mut Vec::new(), &mut paths);

    for path in paths {
        let Some(Json::String(plain)) = value_at(args, &path).map(|value| value.clone()) else {
            continue;
        };
        let hashed = source.hash(plain).await?;

        if let Some(value) = value_at(args, &path) {
            *value = Json::String(hashed);
        }
    }

    Ok(())
}

/// Read a dotted path such as `user.id` from the request context.
pub(crate) fn context_value(context: &Context, path: &str) -> Option<Json> {
    let mut segments = path.split('.');

    let mut current = match segments.next()? {
        "user" => Json::Object(context.user()?.attributes().clone()),
        "request" => {
            let mut request = Map::new();
            if let Some(ip) = context.ip() {
                request.insert("ip".to_owned(), Json::String(ip.to_owned()));
            }
            Json::Object(request)
        }
        _ => return None,
    };

    for segment in segments {
        current = match current {
            Json::Object(mut row) => row.remove(segment)?,
            _ => return None,
        };
    }

    Some(current)
}

/// Apply `@inject(context: ..., name: ...)` directives.
pub(crate) fn inject(args: &mut Row, injects: &[(String, String)], context: &Context) {
    for (context_path, name) in injects {
        let value = context_value(context, context_path).unwrap_or(Json::Null);
        set_path(args, name, value);
    }
}

fn set_path(args: &mut Row, path: &str, value: Json) {
    let mut segments: Vec<&str> = path.split('.').collect();
    let Some(last) = segments.pop() else { return };
    let mut current = args;

    for segment in segments {
        let entry = current
            .entry(segment.to_owned())
            .or_insert_with(|| Json::Object(Map::new()));

        if !entry.is_object() {
            *entry = Json::Object(Map::new());
        }

        match entry {
            Json::Object(row) => current = row,
            _ => return,
        }
    }

    current.insert(last.to_owned(), value);
}

/// The arguments a resolver sees: `@spread` merged, `@rename` applied and `@drop` removed.
pub(crate) fn finalize(document: &Document, defs: &[InputValueDef], args: Row) -> Row {
    let mut out = Map::new();
    let mut rest = args;

    for def in defs {
        let Some(mut value) = rest.remove(&def.name) else {
            continue;
        };

        if def.has_directive("drop") {
            continue;
        }

        if let Some(fields) = input_fields(document, &def.ty) {
            value = match value {
                Json::Object(row) => Json::Object(finalize(document, fields, row)),
                Json::Array(items) => Json::Array(
                    items
                        .into_iter()
                        .map(|item| match item {
                            Json::Object(row) => Json::Object(finalize(document, fields, row)),
                            other => other,
                        })
                        .collect(),
                ),
                other => other,
            };
        }

        if def.has_directive("spread") {
            if let Json::Object(row) = value {
                out.extend(row);
            }
            continue;
        }

        let key = def
            .directive("rename")
            .and_then(|directive| directive.string("attribute"))
            .unwrap_or(&def.name)
            .to_owned();
        out.insert(key, value);
    }

    // Values that `@inject` added without a matching argument.
    out.extend(rest);
    out
}

/// PHP Lighthouse's default `handler:` value for `@whereConditions` and `@whereHasConditions`.
const PHP_DEFAULT_WHERE_HANDLER: &str = "Nuwave\\Lighthouse\\WhereConditions\\WhereConditionsHandler";

/// The explicit `handler:` of a where-conditions directive, with PHP Lighthouse's default treated as
/// no handler so ported schemas that spell out the default keep the built-in handling.
pub(crate) fn where_handler(handler: Option<&async_graphql::Value>) -> Option<&async_graphql::Value> {
    match handler {
        Some(async_graphql::Value::String(name)) if name.trim_start_matches('\\') == PHP_DEFAULT_WHERE_HANDLER => None,
        other => other,
    }
}

#[derive(Debug, Clone)]
pub(crate) enum WhereConditions {
    BuiltIn { value: Json, relation: Option<String> },
    Handler { value: Json, name: String },
}

/// What the query builder directives on arguments ask for.
#[derive(Debug, Default, Clone)]
pub(crate) struct BuilderArgs {
    pub(crate) conditions: Vec<Condition>,
    pub(crate) orders: Vec<Order>,
    pub(crate) limit: Option<u64>,
    pub(crate) scopes: Vec<(String, Json)>,
    pub(crate) searches: Vec<String>,
    /// One set per supplied `@whereKey`. An empty set matches nothing. An omitted key adds no set.
    pub(crate) key_sets: Vec<Vec<Json>>,
    pub(crate) trashed: Option<Trashed>,
    pub(crate) without_scopes: Vec<String>,
    /// `@whereConditions` values, and `@whereHasConditions` values with their relation.
    pub(crate) where_conditions: Vec<WhereConditions>,
    /// `@builder(method: ...)` calls with the argument value.
    pub(crate) builder_methods: Vec<(String, Json)>,
}

impl BuilderArgs {
    pub(crate) fn where_key(&mut self, value: &Json) {
        self.key_sets.push(match value {
            Json::Array(values) => values.clone(),
            Json::Null => Vec::new(),
            key => vec![key.clone()],
        });
    }

    pub(crate) fn selects_nothing(&self) -> bool {
        self.key_sets.iter().any(Vec::is_empty)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.conditions.is_empty()
            && self.orders.is_empty()
            && self.limit.is_none()
            && self.scopes.is_empty()
            && self.searches.is_empty()
            && self.key_sets.is_empty()
            && self.where_conditions.is_empty()
            && self.builder_methods.is_empty()
    }
}

/// The names of the builder directives on arguments.
pub(crate) const ARG_BUILDERS: [&str; 21] = [
    "eq",
    "neq",
    "in",
    "notIn",
    "where",
    "whereBetween",
    "whereNotBetween",
    "whereNull",
    "whereNotNull",
    "whereKey",
    "whereJsonContains",
    "like",
    "limit",
    "scope",
    "search",
    "orderBy",
    "trashed",
    "withoutGlobalScopes",
    "whereConditions",
    "whereHasConditions",
    "builder",
];

/// Whether any argument (or nested input field) carries a builder directive.
pub(crate) fn has_builder_args(document: &Document, defs: &[InputValueDef]) -> bool {
    defs.iter().any(|def| {
        ARG_BUILDERS.iter().any(|name| def.has_directive(name))
            || input_fields(document, &def.ty)
                .is_some_and(|fields| def.has_directive("spread") && has_builder_args(document, fields))
    })
}

fn column_of(def: &InputValueDef, directive: &Directive) -> String {
    directive
        .string("key")
        .or_else(|| def.directive("rename").and_then(|rename| rename.string("attribute")))
        .unwrap_or(&def.name)
        .to_owned()
}

/// Escape and place a value for a `@like` template.
pub(crate) fn like_condition(column: String, template: Option<&str>, value: &Json) -> Option<Condition> {
    let text = match value {
        Json::String(text) => text.clone(),
        Json::Null => return None,
        other => other.to_string(),
    };

    let Some(template) = template else {
        return Some(Condition::compare(column, Operator::Like, Json::String(text)));
    };

    let position = match template {
        "%{}%" => TextPosition::Contains,
        "{}%" => TextPosition::StartsWith,
        "%{}" => TextPosition::EndsWith,
        "{}" => TextPosition::Exact,
        other => {
            let escaped = text.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
            return Some(Condition::compare(
                column,
                Operator::Like,
                Json::String(other.replace("{}", &escaped)),
            ));
        }
    };

    Some(Condition::Text {
        column,
        position,
        value: text,
    })
}

/// A `@where` condition, for arguments and fields.
pub(crate) fn where_condition(column: String, directive: &Directive, value: Json) -> Result<Condition> {
    let operator_text = directive.string("operator").unwrap_or("=");
    let operator = Operator::parse(operator_text)
        .ok_or_else(|| Error::internal(format!("unsupported @where operator [{operator_text}]")))?;

    let part = match directive.string("clause") {
        None | Some("where") => None,
        Some("whereDate") => Some(DatePart::Date),
        Some("whereYear") => Some(DatePart::Year),
        Some("whereMonth") => Some(DatePart::Month),
        Some("whereDay") => Some(DatePart::Day),
        Some("whereTime") => Some(DatePart::Time),
        Some(other) => return Err(Error::internal(format!("unsupported @where clause [{other}]"))),
    };

    Ok(Condition::Compare {
        column,
        operator,
        value,
        part,
    })
}

fn pair(document: &Document, def: &InputValueDef, value: &Json) -> Option<(Json, Json)> {
    match value {
        Json::Array(items) if items.len() == 2 => Some((items[0].clone(), items[1].clone())),
        Json::Object(row) => {
            let mut values = match input_fields(document, &def.ty) {
                Some(fields) => fields
                    .iter()
                    .filter_map(|field| row.get(&field.name).cloned())
                    .collect::<Vec<_>>(),
                None => row.values().cloned().collect(),
            };
            if values.len() == 2 {
                let high = values.pop()?;
                let low = values.pop()?;
                Some((low, high))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Collect the builder directives of the given (prepared) arguments.
pub(crate) fn builder_args(document: &Document, plan: &FieldPlan, args: &Row) -> Result<BuilderArgs> {
    let mut out = BuilderArgs::default();
    collect_builder_args(document, plan, &plan.field.args, args, true, &mut out)?;
    // Resolvers such as @update only use these keys for authorization. Preserve
    // the original set of subjects when the resolver does not use a model query.
    if !plan.has_where_key && !out.key_sets.is_empty() {
        let keys: Vec<_> = std::mem::take(&mut out.key_sets).into_iter().flatten().collect();
        if !keys.is_empty() {
            out.key_sets.push(keys);
        }
    }
    Ok(out)
}

fn collect_builder_args(
    document: &Document,
    plan: &FieldPlan,
    defs: &[InputValueDef],
    args: &Row,
    flat: bool,
    out: &mut BuilderArgs,
) -> Result<()> {
    let controls = flat || has_where_key(document, defs, None);
    for def in defs {
        let Some(value) = args.get(&def.name) else { continue };
        if flat && plan.is_keyed_mutation() && super::nested::is_write(document, &plan.model_type, def) {
            continue;
        }

        for directive in def.directives() {
            let column = column_of(def, directive);

            match directive.name.as_str() {
                "eq" => out.conditions.push(Condition::eq(column, value.clone())),
                "neq" => out
                    .conditions
                    .push(Condition::compare(column, Operator::Ne, value.clone())),
                "in" | "notIn" => {
                    if let Json::Array(values) = value {
                        out.conditions.push(Condition::In {
                            column,
                            values: values.clone(),
                            negate: directive.name == "notIn",
                        });
                    }
                }
                "where" => {
                    if value.is_null() && directive.bool("ignoreNull").unwrap_or(false) {
                        continue;
                    }
                    out.conditions.push(where_condition(column, directive, value.clone())?);
                }
                "whereBetween" | "whereNotBetween" => {
                    if let Some((low, high)) = pair(document, def, value) {
                        out.conditions.push(Condition::Between {
                            column,
                            low,
                            high,
                            negate: directive.name == "whereNotBetween",
                        });
                    }
                }
                "whereNull" | "whereNotNull" => {
                    if let Json::Bool(flag) = value {
                        let null = if directive.name == "whereNull" { *flag } else { !*flag };
                        out.conditions.push(Condition::Null { column, negate: !null });
                    }
                }
                "whereKey" => out.where_key(value),
                "whereJsonContains" => {
                    if !value.is_null() {
                        out.conditions.push(Condition::JsonContains {
                            column,
                            value: value.clone(),
                        });
                    }
                }
                "like" => {
                    if let Some(condition) = like_condition(column, directive.string("template"), value) {
                        out.conditions.push(condition);
                    }
                }
                "trashed" if flat => {
                    out.trashed = match value.as_str() {
                        Some("ONLY" | "only") => Some(Trashed::Only),
                        Some("WITH" | "with") => Some(Trashed::With),
                        Some("WITHOUT" | "without") => Some(Trashed::Without),
                        _ => out.trashed,
                    };
                }
                "withoutGlobalScopes" if flat => {
                    if value.as_bool() == Some(true) {
                        out.without_scopes
                            .extend(directive.strings("names").unwrap_or_default());
                    }
                }
                "whereConditions" => {
                    if !value.is_null() {
                        out.where_conditions
                            .push(match where_handler(directive.args.get("handler")) {
                                Some(async_graphql::Value::String(name)) => WhereConditions::Handler {
                                    value: value.clone(),
                                    name: name.clone(),
                                },
                                _ => WhereConditions::BuiltIn {
                                    value: value.clone(),
                                    relation: None,
                                },
                            });
                    }
                }
                "whereHasConditions" => {
                    if !value.is_null() {
                        let relation = directive.string("relation").map_or_else(
                            || {
                                let name = def.name.split_once("has").map_or(def.name.as_str(), |(_, name)| name);
                                let mut relation = name.to_owned();
                                if let Some(first) = relation.get_mut(..1) {
                                    first.make_ascii_lowercase();
                                }
                                relation
                            },
                            str::to_owned,
                        );
                        out.where_conditions.push(WhereConditions::BuiltIn {
                            value: value.clone(),
                            relation: Some(relation),
                        });
                    }
                }
                "builder" if controls => {
                    if let Some(method) = directive.string("method") {
                        out.builder_methods.push((method.to_owned(), value.clone()));
                    }
                }
                "limit" if controls => {
                    if let Some(limit) = value.as_u64() {
                        out.limit = Some(limit);
                    }
                }
                "scope" if controls => {
                    let name = directive.string("name").unwrap_or(&def.name).to_owned();
                    out.scopes.push((name, value.clone()));
                }
                "search" if controls => {
                    if let Some(terms) = value.as_str() {
                        out.searches.push(terms.to_owned());
                    }
                }
                "orderBy" if controls => {
                    if let Json::Array(clauses) = value {
                        for clause in clauses {
                            let Some(column) = clause.get("column").and_then(Json::as_str) else {
                                continue;
                            };
                            let descending = clause
                                .get("order")
                                .and_then(Json::as_str)
                                .is_some_and(|order| order.eq_ignore_ascii_case("DESC"));
                            out.orders.push(Order {
                                column: column.to_owned(),
                                descending,
                            });
                        }
                    }
                }
                _ => {}
            }
        }

        // Keep sibling predicates with the key. Only the original flat and
        // `@spread` paths may change global and soft-delete scopes.
        let spread = flat && def.has_directive("spread");
        if (plan.has_where_key || spread)
            && let Some(fields) = input_fields(document, &def.ty)
        {
            match value {
                Json::Object(row) => collect_builder_args(document, plan, fields, row, spread, out)?,
                Json::Array(_) if plan.has_where_key => visit_inputs(value, "", true, &mut |row, _| {
                    collect_builder_args(document, plan, fields, row, false, out)
                })?,
                _ => {}
            }
        }
    }

    Ok(())
}
