//! Building the executable schema and running requests.

mod analysis;
mod args;
mod cache;
mod conditions;
mod eager;
#[cfg(feature = "laravel")]
pub(crate) mod enhancement;
mod loader;
mod nested;
mod plan;
mod resolve;
mod uploads;
mod value;

use std::sync::Arc;

use async_graphql::dataloader::DataLoader;
use async_graphql::dynamic::{
    Enum, EnumItem, Field, FieldFuture, InputObject, InputValue, Interface, InterfaceField, Object, Scalar, Schema,
    Union,
};
use async_graphql::{Request, Response, SDLExportOptions};

use self::loader::BatchLoader;
use self::plan::{FieldPlan, plan_field};
use self::resolve::{Call, Shared, run};
pub use self::value::Record;
use self::value::{Enums, date_scalar, to_field_value, to_json, valid_date_input};
use crate::datasource::{Context, Row};
use crate::error::{Error, SchemaError};
use crate::registry::{Lighthouse, SchemaSource};
use crate::schema::{Document, HasDirectives, InputValueDef, Kind, TypeDef, directives, load_schema_file, manipulate};

/// An executable GraphQL schema built from SDL and a [`Lighthouse`] configuration; the counterpart of
/// `Nuwave\Lighthouse\GraphQL`.
#[derive(Clone)]
pub struct GraphQL {
    schema: Schema,
    shared: Arc<Shared>,
}

impl std::fmt::Debug for GraphQL {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GraphQL").finish_non_exhaustive()
    }
}

fn deprecation(def: &impl HasDirectives) -> Option<Option<String>> {
    def.directive("deprecated")
        .map(|directive| directive.string("reason").map(str::to_owned))
}

fn input_value(def: &InputValueDef) -> InputValue {
    let mut value = InputValue::new(def.name.clone(), def.ty.to_dynamic());

    if let Some(description) = &def.description {
        value = value.description(description.clone());
    }
    if let Some(default) = &def.default {
        value = value.default_value(default.clone());
    }
    if let Some(reason) = deprecation(def) {
        value = value.deprecation(reason.as_deref());
    }

    value
}

fn row_from_args(args: &async_graphql::dynamic::ObjectAccessor<'_>) -> Row {
    args.as_index_map()
        .iter()
        .map(|(name, value)| (name.to_string(), to_json(value.clone())))
        .collect()
}

// async-graphql resolves an omitted nullable variable to null. For a key filter that
// would turn a missing constraint into an empty selection and suppress any default.
fn omit_undefined(ctx: &async_graphql::Context<'_>, args: &mut Row) {
    use std::collections::HashSet;

    use async_graphql_value::{Name, Value};
    use serde_json::Value as Json;

    fn supplied(literal: Option<&Value>, value: &mut Json, missing: &HashSet<&Name>) -> bool {
        match (literal, value) {
            (Some(Value::Variable(name)), Json::Null) => return !missing.contains(name),
            (Some(Value::Object(fields)), Json::Object(row)) => {
                row.retain(|name, value| supplied(fields.get(name.as_str()), value, missing));
            }
            (Some(Value::List(items)), Json::Array(values)) => {
                // Only omit fields within list items. Never remove an item.
                for (item, value) in items.iter().zip(values) {
                    supplied(Some(item), value, missing);
                }
            }
            _ => {}
        }
        true
    }

    let env = ctx.query_env;
    let missing: HashSet<_> = env
        .operation
        .node
        .variable_definitions
        .iter()
        .map(|variable| &variable.node)
        .filter(|def| def.default_value.is_none() && !env.variables.contains_key(&def.name.node))
        .map(|def| &def.name.node)
        .collect();
    if !missing.is_empty() {
        args.retain(|name, value| supplied(ctx.item.node.get_argument(name).map(|arg| &arg.node), value, &missing));
    }
}

fn graphql_error(shared: &Shared, error: Error, path: Option<String>) -> async_graphql::Error {
    let error = match error {
        Error::Validation { field, messages } if field.is_empty() => Error::Validation {
            field: path.unwrap_or_default(),
            messages,
        },
        other => other,
    };

    if let Error::Internal(message) = &error {
        tracing::error!(error = %message, "lighthouse: resolver failed");
    }

    error.to_graphql(shared.lighthouse.settings.debug)
}

fn object_field(shared: &Arc<Shared>, plan: FieldPlan) -> Field {
    let field_def = plan.field.clone();
    let plan = Arc::new(plan);
    let resolver_shared = Arc::clone(shared);

    let mut field = Field::new(field_def.name.clone(), field_def.ty.to_dynamic(), move |ctx| {
        let plan = Arc::clone(&plan);
        let shared = Arc::clone(&resolver_shared);

        FieldFuture::new(async move {
            let context = ctx
                .data::<Context>()
                .map_err(|_| async_graphql::Error::new("Internal server error"))?;
            let loader = ctx.data::<DataLoader<BatchLoader>>().ok();
            let root = ctx.parent_value.downcast_ref::<Record>().map(|record| &record.0);
            let mut args = row_from_args(&ctx.args);
            if plan.has_where_key {
                omit_undefined(ctx.ctx, &mut args);
            }
            let call = Call {
                context,
                loader,
                root,
                args,
            };

            let path = ctx.path_node.map(|node| node.to_string_vec().join("."));

            let result = match run(&shared, &plan, call).await {
                Ok(json) => to_field_value(&shared, &plan.field.ty, json, Some(&plan.model.name)),
                Err(error) => Err(error),
            };

            match result {
                Ok(value) => Ok(value),
                // A nullable field becomes null with an error that names its path, as in Lighthouse.
                Err(error) if !plan.field.ty.is_non_null() => {
                    let error = graphql_error(&shared, error, path).into_server_error(ctx.item.pos);
                    ctx.add_error(ctx.set_error_path(error));
                    Ok(None)
                }
                Err(error) => Err(graphql_error(&shared, error, path)),
            }
        })
    });

    if let Some(description) = &field_def.description {
        field = field.description(description.clone());
    }
    if let Some(reason) = deprecation(&field_def) {
        field = field.deprecation(reason.as_deref());
    }
    for arg in &field_def.args {
        field = field.argument(input_value(arg));
    }

    field
}

impl GraphQL {
    /// Load, check and build the schema.
    ///
    /// # Errors
    ///
    /// [`SchemaError`] when the schema cannot be read, does not parse, uses an unknown directive or references
    /// something that is not registered (a resolver, scope, gate or search).
    pub fn build(mut lighthouse: Lighthouse) -> Result<Self, SchemaError> {
        let sdl = match &lighthouse.source {
            Some(SchemaSource::Path(path)) => load_schema_file(path)?,
            Some(SchemaSource::Sdl(sdl)) => sdl.clone(),
            None => return Err(SchemaError::definition("No schema was configured.")),
        };

        let mut document = if lighthouse.directives.is_empty() {
            Document::parse(&sdl)?
        } else {
            Document::parse_for_extensions(&sdl)?
        };
        crate::schema::extensions::prepare(&mut document, &mut lighthouse)?;
        if lighthouse.ast_hooks.is_empty() {
            directives::validate_admission(&document)?;
            check_type_hooks(&document, &lighthouse)?;
        } else {
            directives::validate_reserved_source(&document)?;
        }
        let generated = manipulate::transform(&mut document, &lighthouse.settings)?;
        crate::schema::operators::prepare(&mut document, &mut lighthouse)?;
        for hook in &lighthouse.ast_hooks {
            hook(crate::lifecycle::ManipulateAST {
                document: &mut document,
            })?;
            // Hooks may replace the entire document; registration identity belongs to the configured registry.
            document.registered_directives = lighthouse.directive_map.keys().cloned().collect();
        }
        manipulate::check_references(&document)?;
        if !lighthouse.ast_hooks.is_empty() {
            directives::validate_manipulated(&document, &generated)?;
        }
        crate::schema::extensions::validate(&document, &lighthouse)?;
        directives::validate_constants(&document)?;
        directives::validate_discarded_constants(&document, &generated.discarded_fields)?;
        check_type_hooks(&document, &lighthouse)?;
        crate::schema::operators::validate(&document, &lighthouse)?;

        if document.types.contains_key("Subscription") {
            return Err(SchemaError::definition(
                "Subscriptions are not supported by laravel-lighthouse yet.",
            ));
        }

        let mut plans = Vec::new();
        for ty in document.types.values() {
            if matches!(ty.kind, Kind::Object { .. }) {
                for field in ty.fields() {
                    plans.push(plan_field(&document, &lighthouse, ty, field)?);
                }
            }
        }

        let mut relations = std::collections::HashMap::new();
        for ty in document.types.values() {
            if matches!(ty.kind, Kind::Object { .. } | Kind::Interface { .. }) {
                for field in ty.fields() {
                    if let Some(relation) = plan::relation_of_field(&document, &lighthouse, ty, field) {
                        relations.insert((ty.name.clone(), field.name.clone()), relation?);
                    }
                }
            }
        }

        #[cfg(feature = "laravel")]
        let enhancement = {
            for plan in &mut plans {
                plan.enhancement = enhancement::supported(&document, &lighthouse, plan);
            }
            Arc::new(enhancement::State::new(&document, &lighthouse))
        };
        let enums = Enums::from_document(&document);
        let shared = Arc::new(Shared {
            #[cfg(feature = "laravel")]
            enhancement,
            document,
            enums,
            lighthouse,
            relations,
        });

        let document = &shared.document;
        let mutation = document.types.contains_key("Mutation").then_some("Mutation");
        let mut builder = Schema::build("Query", mutation, None);
        let mut plans = plans.into_iter().peekable();

        for ty in document.types.values() {
            builder = match &ty.kind {
                Kind::Object { implements, .. } => {
                    let mut object = Object::new(ty.name.clone());
                    if let Some(description) = &ty.description {
                        object = object.description(description.clone());
                    }
                    for interface in implements {
                        object = object.implement(interface.clone());
                    }
                    while plans.peek().is_some_and(|plan| plan.parent == ty.name) {
                        if let Some(plan) = plans.next() {
                            object = object.field(object_field(&shared, plan));
                        }
                    }
                    builder.register(object)
                }
                Kind::Interface { implements, fields } => {
                    let mut interface = Interface::new(ty.name.clone());
                    if let Some(description) = &ty.description {
                        interface = interface.description(description.clone());
                    }
                    for parent in implements {
                        interface = interface.implement(parent.clone());
                    }
                    for field in fields {
                        let mut interface_field = InterfaceField::new(field.name.clone(), field.ty.to_dynamic());
                        if let Some(description) = &field.description {
                            interface_field = interface_field.description(description.clone());
                        }
                        for arg in &field.args {
                            interface_field = interface_field.argument(input_value(arg));
                        }
                        interface = interface.field(interface_field);
                    }
                    builder.register(interface)
                }
                Kind::Union { members } => {
                    let mut union = Union::new(ty.name.clone());
                    if let Some(description) = &ty.description {
                        union = union.description(description.clone());
                    }
                    for member in members {
                        union = union.possible_type(member.clone());
                    }
                    builder.register(union)
                }
                Kind::Enum { values } => {
                    let mut enumeration = Enum::new(ty.name.clone());
                    if let Some(description) = &ty.description {
                        enumeration = enumeration.description(description.clone());
                    }
                    for value in values {
                        let mut item = EnumItem::new(value.name.clone());
                        if let Some(description) = &value.description {
                            item = item.description(description.clone());
                        }
                        if let Some(reason) = deprecation(value) {
                            item = item.deprecation(reason.as_deref());
                        }
                        enumeration = enumeration.item(item);
                    }
                    builder.register(enumeration)
                }
                Kind::Input { fields } => {
                    let mut input = InputObject::new(ty.name.clone());
                    if let Some(description) = &ty.description {
                        input = input.description(description.clone());
                    }
                    for field in fields {
                        input = input.field(input_value(field));
                    }
                    builder.register(input)
                }
                Kind::Scalar => builder.register(scalar(&shared, ty)?),
            };
        }

        let settings = &shared.lighthouse.settings;
        if let Some(depth) = settings.max_query_depth {
            builder = builder.limit_depth(depth);
        }
        if settings.disable_introspection {
            builder = builder.disable_introspection();
        }

        let schema = builder
            .finish()
            .map_err(|error| SchemaError::definition(format!("The schema is invalid: {error}")))?;

        Ok(Self { schema, shared })
    }

    /// Run a request with a per-request [`Context`].
    pub async fn execute(&self, request: impl Into<Request>, context: Context) -> Response {
        let mut request = request.into();
        if !self.shared.lighthouse.lifecycle.is_empty()
            && let Err(error) = request.parsed_query()
        {
            return Response::from_errors(vec![error]);
        }
        let mut hooks = crate::lifecycle::OperationHooks::new(&self.shared.lighthouse.lifecycle);
        let started = hooks
            .start(crate::lifecycle::StartExecution {
                document: &self.shared.document,
                request: &request,
                context: &context,
            })
            .await;
        let response = if started.is_ok() {
            self.execute_operation(request, context.clone()).await
        } else {
            Response::default()
        };
        hooks
            .finish(response, &context, self.shared.lighthouse.settings.debug, started)
            .await
    }

    async fn execute_operation(&self, mut request: Request, context: Context) -> Response {
        // The engine reports parse failures; a supplied AST is authoritative even when source differs.
        if let Some(max) = self.shared.lighthouse.settings.max_query_complexity
            && let Ok(document) = request.parsed_query().cloned()
        {
            let complexity = analysis::complexity(
                &self.shared,
                &document,
                request.operation_name.as_deref(),
                &request.variables,
            );
            if complexity > max {
                return Response::from_errors(vec![async_graphql::ServerError::new(
                    format!("Max query complexity should be {max} but got {complexity}."),
                    None,
                )]);
            }
        }

        let loader = loader_for(&context);
        self.schema.execute(request.data(context).data(loader)).await
    }

    /// The `Cache-Control` header value for a request, from the `@cacheControl` directives of the fields it selects:
    /// `max-age=N, public` or `no-cache, private` and so on, as Lighthouse sends it.
    #[must_use]
    pub fn cache_control(&self, query: &str, operation_name: Option<&str>) -> Option<String> {
        let document = async_graphql::parser::parse_query(query).ok()?;
        Some(analysis::cache_control(&self.shared, &document, operation_name))
    }

    /// Whether any field of the schema uses `@cacheControl`.
    #[must_use]
    pub fn uses_cache_control(&self) -> bool {
        self.shared.document.types.values().any(|ty| {
            ty.has_directive("cacheControl") || ty.fields().iter().any(|field| field.has_directive("cacheControl"))
        })
    }

    /// The tables the schema reads and writes: model tables, pivot tables and intermediate tables.
    #[must_use]
    pub fn tables(&self) -> Vec<String> {
        let mut tables: Vec<String> = Vec::new();
        let lighthouse = &self.shared.lighthouse;
        for ty in self.shared.document.types.values() {
            if matches!(ty.kind, Kind::Object { .. }) && !matches!(ty.name.as_str(), "Query" | "Mutation") {
                tables.push(plan::model_for_type(&self.shared.document, lighthouse, &ty.name).table);
            }
        }
        for relation in self.shared.relations.values() {
            tables.push(relation.related.table.clone());
            if let Some(pivot) = &relation.pivot {
                tables.push(pivot.table.clone());
            }
        }
        tables.sort();
        tables.dedup();
        tables
    }

    /// Run a request and return the JSON response body.
    pub async fn execute_json(&self, request: impl Into<Request>, context: Context) -> serde_json::Value {
        let response = self.execute(request, context).await;
        serde_json::to_value(&response)
            .unwrap_or_else(|_| serde_json::json!({ "errors": [{ "message": "Internal server error" }] }))
    }

    /// The client schema as SDL, with the generated types and without server directives.
    #[must_use]
    pub fn sdl(&self) -> String {
        self.schema.sdl()
    }

    /// The client schema as SDL with fields, arguments and enum values sorted.
    #[must_use]
    pub fn sdl_sorted(&self) -> String {
        self.schema.sdl_with_options(
            SDLExportOptions::new()
                .sorted_fields()
                .sorted_arguments()
                .sorted_enum_items(),
        )
    }

    /// The schema document after manipulation.
    #[must_use]
    pub fn document(&self) -> &Document {
        &self.shared.document
    }

    /// The configuration the schema was built from.
    #[must_use]
    pub fn lighthouse(&self) -> &Lighthouse {
        &self.shared.lighthouse
    }
}

/// Check the hooks that type directives name: type resolvers and input validators.
fn check_type_hooks(document: &Document, lighthouse: &Lighthouse) -> Result<(), SchemaError> {
    for ty in document.types.values() {
        if let Some(name) = ty
            .directive("interface")
            .or_else(|| ty.directive("union"))
            .and_then(|directive| directive.string("resolveType"))
            && !lighthouse.type_resolvers.contains_key(name)
        {
            return Err(SchemaError::definition(format!(
                "No type resolver [{name}] is registered for [{}].",
                ty.name
            )));
        }

        if let Some(directive) = ty
            .directive("validator")
            .filter(|_| matches!(ty.kind, Kind::Input { .. }))
        {
            let name = directive
                .string("class")
                .map_or_else(|| format!("{}Validator", ty.name), str::to_owned);
            if !lighthouse.validators.contains_key(&name) {
                return Err(SchemaError::definition(format!(
                    "No validator [{name}] is registered for [{}].",
                    ty.name
                )));
            }
        }
    }

    Ok(())
}

/// A batch loader that spawns through the context's spawner.
pub(crate) fn loader_for(context: &Context) -> DataLoader<BatchLoader> {
    let source = BatchLoader {
        source: Arc::clone(context.source()),
    };

    match context.spawner.clone() {
        Some(spawner) => DataLoader::new(source, move |future| spawner(future)),
        None => DataLoader::new(source, tokio::spawn),
    }
}

fn scalar(shared: &Arc<Shared>, ty: &TypeDef) -> Result<Scalar, SchemaError> {
    let mut scalar = Scalar::new(ty.name.clone());
    if let Some(description) = &ty.description {
        scalar = scalar.description(description.clone());
    }

    if let Some(kind) = date_scalar(&shared.document, &ty.name) {
        return Ok(scalar.validator(move |value| valid_date_input(kind, value)));
    }

    let class_name = ty
        .directive("scalar")
        .and_then(|directive| directive.string("class"))
        .map(|class| class.rsplit(['\\', '/', ':']).next().unwrap_or(class).to_owned());
    if ty.name == "Upload" || class_name.as_deref() == Some("Upload") {
        return Ok(scalar.validator(
            |value| matches!(value, async_graphql::Value::Object(map) if map.contains_key(uploads::UPLOAD_KEY)),
        ));
    }
    if ty.name == "Mixed" && !shared.lighthouse.scalars.contains_key("Mixed") {
        return Ok(scalar);
    }

    if let Some(class) = ty.directive("scalar").and_then(|directive| directive.string("class")) {
        let validate = shared
            .lighthouse
            .scalars
            .get(class)
            .or_else(|| {
                shared
                    .lighthouse
                    .scalars
                    .get(class.rsplit(['\\', '/', ':']).next().unwrap_or(class))
            })
            .cloned()
            .ok_or_else(|| SchemaError::definition(format!("No scalar [{class}] is registered for [{}].", ty.name)))?;
        return Ok(scalar.validator(move |value| validate(&to_json(value.clone()))));
    }

    if let Some(validate) = shared.lighthouse.scalars.get(&ty.name).cloned() {
        return Ok(scalar.validator(move |value| validate(&to_json(value.clone()))));
    }

    Ok(scalar)
}
