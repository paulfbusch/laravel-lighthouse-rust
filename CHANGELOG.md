# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project follows
[Semantic Versioning](https://semver.org/) (0.x releases may change the API between minor versions).

## [Unreleased]

### Added

- `@paginate(resolver:)` calls a registered resolver returning ready pagination JSON. The callback owns scoped
  data and metadata; native limits and zero-size normalization apply without automatic query enhancement.
- Laravel-feature `ResolveInfo::enhance_builder` adds supported `@eq` filters, registered scopes and soft-delete
  exclusion to canonical caller-owned model queries without executing or replacing them.

### Changed

- Share prepared enhancement inputs with eligible resolver callbacks instead of cloning an additional snapshot.

### Fixed

- `@with` and `@withCount` validate and apply each declaration's scopes to the related model before field
  resolution, including methods that return scalars.
- Fail the GraphQL field on unsupported `@validator` callback rules or missing required rule parameters instead
  of silently dropping validation.
- Each supplied `@whereKey` filter must now match, including filters in input objects. An empty list or explicit
  `null` matches no rows. Omitting a key leaves other filters in effect. `@delete`, `@forceDelete` and `@restore`
  with `@whereKey` reject unfiltered writes and respect the authorized selection. These mutations reject
  `@canResolved` and `@can(resolved: true)` at schema build time. Use `@canFind` or `@canQuery` instead.

## [0.9.0] - 2026-12-19

### Added

- `Lighthouse::where_operator` registers a custom operator for `@whereConditions` and `@whereHasConditions`. The
  callback turns the column and the value into a `Condition` or returns an error. A custom operator cannot be the
  operator of a `HAS` count.

## [0.8.0] - 2026-12-19

### Added

- Opt in to Laravel model hooks and events for create, update, upsert and delete mutations with
  `LighthouseServiceProvider::model_with_hooks` ([#18](https://github.com/ozkanozcan/laravel-lighthouse-rust/issues/18)).

### Changed

- Breaking: a dotted `@rename` attribute on an output field is now a path into nested objects, as in PHP
  Lighthouse: `@rename(attribute: "meta.value")` reads `value` inside `meta`. Before, it looked for one key named
  `meta.value`. A schema that relied on that reads the key with `@method` or a `@field` resolver instead.
  Attributes without a dot and `@rename` on arguments are unchanged. Array indexes and `*` are not supported.

## [0.7.0] - 2026-12-19

### Added

- `@morphMany` accepts `type: PAGINATOR`, `SIMPLE` or `CONNECTION` with `defaultCount` and `maxCount`, like
  `@hasMany`. Before, the argument was ignored and the field stayed a plain list. The page and its totals are
  limited to the parent's key and morph type. Any other `type` value is rejected when the schema is built.
  Without `type` the field is unchanged.

## [0.6.0] - 2026-12-18

### Changed

- Breaking: `@whereHasConditions` without `relation:` now infers the relation from the argument name the way PHP
  Lighthouse does: `hasCompany` selects `company` (the text after the first case-sensitive `has`, with its first
  character lowercased). Before, the argument name was used as it is. A schema that relied on that must set
  `relation:` explicitly, for example `relation: "hasCompany"`. An explicit `relation:` is unchanged.

## [0.5.0] - 2026-12-18

### Changed

- Requires Laravel Rust 0.4 (`laravel-rust = "0.4"`). Laravel Rust 0.4 passes `&mut Request` to
  `RequestGuard::user`, so `LighthouseServer::context` now takes `&mut Request`. Applications on Laravel Rust 0.3
  stay on laravel-lighthouse 0.4.

## [0.4.0] - 2026-12-18

### Added

- `@whereConditions(handler:)` through exact-name `Lighthouse::builder_method` registrations, replacing
  built-in condition handling on the current query for prepared non-null input. Unknown handlers fail schema construction.
- Typed schema AST hooks through `Lighthouse::manipulate_ast`, after built-in transforms and before final
  validation and field planning; generated pagination and Relay node fields remain visible to hooks.
- Operation-owned lifecycle callbacks for start, extension contributions, response mutation and end through
  `Lighthouse::lifecycle`. Ordinary errors preserve primary failures and attempt every end callback;
  cancellation drops state without asynchronous finalization or rollback guarantees.
- Native executable directive registrations (`DirectiveExtension::resolver` and `middleware`), explicit
  metadata-only annotations, global field middleware, and a consuming `Next` continuation. Directive callbacks
  receive the annotation as a shared `Arc<Directive>` with defaults applied.
- Retained directive definitions/descriptions/arguments/defaults/locations in the `#[non_exhaustive]`
  `DirectiveDefinition`, with build-time validation and fail-closed rejection of inert executable annotations. Registering a `DirectiveExtension`
  opts into strict parsing of duplicate arguments/declarations and unsupported schema annotations; applications
  without registrations retain the previous parsing behavior. Only explicit `@field` resolver replacement is supported
  for builtin overrides. Repeatability enforcement is deferred until the released parser preserves the keyword;
  `tests/upstream/` contains the failing 7.2.1 parser contract reproducer, without a handwritten SDL lexer.
- Registered directives validate final constants, defaults, locations and retained hidden usages after AST hooks,
  preserving registration authority even when hooks replace the document. Executable interface-field annotations
  fail closed; explicit metadata remains supported. Duplicate registration names are build errors, including identical SDL.
- Middleware runs after native guards/input processing/pre-authorization and preserves processed arguments.
  Changing terminal arguments returns a client-safe error before native continuation effects. Root/context forwarding
  remains trusted. Empty chains retain the borrowed native path; native CRUD and transaction ownership is unchanged.
  Errors/cancellation do not roll back completed input-stage, native or callback/external effects.
- Focused PHP-contract adaptations and native middleware, ownership, error, provider HTTP and parser regressions;
  the PHP-to-Rust mapping is recorded in `tests/PORTS.md`.

### Changed

- Breaking: `@whereConditions(handler:)` must name a registered `builder_method`; schemas with an unknown or
  malformed handler no longer build. Previously the handler was silently ignored. PHP Lighthouse's default handler
  name still selects the built-in handling.
- Breaking: `@whereHasConditions(handler:)` is rejected at schema build instead of being silently ignored.
- Breaking: `ResolveInfo::parent_type` and `ResolveInfo::field_name` are no longer public fields. Read them with
  `info.parent_type()` and `info.field_name()`. `ResolveInfo` can no longer be built with a struct literal outside
  the crate, so middleware cannot redirect resolution to another field.

### Fixed

- AST hooks cannot admit source-authored or forged private Relay resolver markers; admission requires
  an unchanged definition recorded by actual builtin generation outside the mutable schema document.
- Visibility transforms validate directives on fields/arguments before discarding them, preserving source
  errors without blocking hook repairs to surviving placeholders or missing references.
- Complexity admission uses the request's authoritative parsed operation and selected-operation variable
  defaults, including requests without lifecycle hooks, before resolver effects.


## [0.3.0] - 2026-12-09

### Changed

- Requires Laravel Rust 0.3 (`laravel-rust = "0.3"`), which replaced sqlx with its own database drivers. The
  integration uses the renamed `laravel::db` types (`Transaction`, `Connection`, `Row`). Applications on Laravel
  Rust 0.2 or older stay on the previous release of this package.

## [0.2.1] - 2026-12-05

### Changed

- The `laravel` feature now accepts Laravel Rust 0.2 as well as 0.1 (`laravel-rust = ">=0.1, <0.3"`). No code
  changes; the package builds and its tests pass on both lines.

## [0.2.0] - 2026-12-04

### Added

- Soft deletes: `@softDeletes` (adds the `trashed: Trashed` argument), `@trashed`, `@forceDelete` and `@restore`.
  `@delete` soft deletes rows of tables with a `deleted_at` column, and every query hides soft-deleted rows.
- Global scopes with `Lighthouse::global_scope` and `@withoutGlobalScopes(names: [...])`, which also turns off the
  soft delete scope (`SoftDeletingScope`).
- Relations: `@hasOneThrough` and `@hasManyThrough` (with the `through` model), `@morphTo`, `@morphOne`,
  `@morphMany`, `@morphToMany` and `@morphedByMany`, all batched. `Lighthouse::morph_map` and registered models set
  the morph type values.
- Eager loading: `@with`, `@withCount` and `@lazyLoad`.
- Condition trees: `@whereConditions` and `@whereHasConditions` with the generated inputs, `SQLOperator` and `Mixed`,
  including `AND`, `OR`, `HAS` with amounts and the JSON operators.
- Nested mutations: `create`, `connect`, `update`, `upsert`, `delete`, `disconnect`, `sync` and
  `syncWithoutDetaching` on `belongsTo`, `hasOne`, `hasMany`, `belongsToMany` and the morph relations, `@nest`, and
  `@create`, `@update`, `@upsert` and `@delete` as argument resolvers. Each mutation field runs in one transaction.
- Abstract types: `@interface(resolveType:)` and `@union(resolveType:)` with `Lighthouse::type_resolver`, and member
  types resolved from the model of a record.
- Relay: `@node`, the `Node` interface, `Query.node(id:)` and `@globalId` on fields and arguments.
- `@event` with `Lighthouse::event`, `@builder` with `Lighthouse::builder_method`, `@rulesForArray`, `@validator`
  with `Lighthouse::validator`, `@namespaced` and `@complexity` with `Lighthouse::complexity`.
- Caching: `@cache`, `@cacheKey` and `@clearCache` on the application cache, and `@cacheControl` for the
  `Cache-Control` header.
- File uploads: the GraphQL multipart request specification, the `Upload` scalar and `@upload`.

### Changed

- `LIGHTHOUSE_SECURITY_MAX_QUERY_COMPLEXITY` uses Lighthouse's complexity (paginated fields count their children
  times `first`) and message: `Max query complexity should be N but got M.`
- `@rules` on a list argument checks each item, as in Lighthouse; use `@rulesForArray` for the list itself.
- The `DataSource` trait gains `transaction`, `prepare`, cache, upload and soft delete support (with defaults), and
  `Mutation` gains `Restore`, `Insert` and `UpdateWhere`.

## [0.1.0] - 2026-12-03

### Added

- SDL-first schemas: `graphql/schema.graphql` (configurable) with `#import` lines and globs, `extend type`, and an
  executable [async-graphql](https://docs.rs/async-graphql) dynamic schema built from it.
- Query directives: `@all`, `@find`, `@first`, `@paginate` (`PAGINATOR`, `SIMPLE`, `CONNECTION` with the generated
  `PaginatorInfo`, `SimplePaginatorInfo`, `PageInfo`, paginator, connection and edge types), `@count`, `@aggregate`.
- Relation directives with N+1 batching: `@belongsTo`, `@hasOne`, `@hasMany`, `@belongsToMany` (the last two also
  paginated).
- Mutation directives: `@create`, `@createMany`, `@update`, `@updateMany`, `@upsert`, `@upsertMany`, `@delete`, each
  in a database transaction.
- Argument directives: `@eq`, `@neq`, `@in`, `@notIn`, `@where` (operators and date clauses), `@whereBetween`,
  `@whereNotBetween`, `@whereNull`, `@whereNotNull`, `@whereKey`, `@whereJsonContains`, `@like`, `@limit`,
  `@orderBy` (with generated column enums and clause inputs), `@scope`, `@search`, `@spread`, `@rename`, `@drop`,
  `@trim`, `@convertEmptyStringsToNull`, `@hash`, `@rules`.
- Field directives: `@field`, `@method`, `@rename`, `@inject`, `@auth`, `@guard`, `@can` and `@canFind`,
  `@canModel`, `@canQuery`, `@canResolved`, `@canRoot`, `@throttle`, `@deprecated`, `@show`, `@hide`.
- Type directives: `@model`, `@enum`, `@scalar`, and the `DateTime`, `Date`, `DateTimeTz` and `DateTimeUtc` scalars.
- Lighthouse error format: validation messages in `extensions.validation`, `Unauthenticated.`,
  `This action is unauthorized.`, rate limit messages, and `Internal server error` with `debugMessage` in debug.
- The `lighthouse` config section, `LighthouseServiceProvider`, the `GET`/`POST` route, batched requests,
  introspection toggle, query complexity and depth limits, `lighthouse:print-schema` and
  `lighthouse:validate-schema`.
- `MakesGraphQLRequests` and `AssertsGraphQL` test helpers.
- The `DataSource` trait, so the framework-independent core can serve a schema from any store.
