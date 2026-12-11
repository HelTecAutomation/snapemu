# SnapEmu Project Constraints

This document defines the project-level rules for the SnapEmu repository. Unless a task explicitly changes the architecture or a public contract, preserve these constraints. "Must" indicates a merge requirement. "Should" indicates the default unless there is a documented reason to deviate.

## Project Baseline

SnapEmu is a Rust workspace that provides an IoT platform backend compatible with LoRaWAN and MQTT. The system has two primary processes:

- `devices_manager` receives and parses device protocol traffic, runs the MQTT broker, LoRaWAN UDP listener, and gRPC `Manager` service, and coordinates PostgreSQL, Redis, and InfluxDB.
- `snap_api` provides the Axum-based `/api/v1` REST API, OpenAPI/Scalar documentation, static asset serving, and authentication. It calls `devices_manager` through gRPC and applies SeaORM migrations during startup.

The primary runtime flow is:

```text
LoRaWAN UDP / MQTT
        -> devices_manager protocol
        -> device service / decoder
        -> PostgreSQL + Redis + InfluxDB
        -> gRPC Manager / Redis event
        -> snap_api service
        -> REST /api/v1
```

The repository currently has no CI workflow or standalone `tests/` directory. Most tests are inline unit tests. This does not remove the requirement to add tests and perform validation for new behavior.

## Crate Responsibilities and Dependency Direction

| Crate | Responsibility | Constraints |
| --- | --- | --- |
| `snap_api` | HTTP/OpenAPI, authentication, user/device/data/integration business logic, gRPC client | Keep `api/restful` focused on transport concerns and place business logic in `service`; continue to use `cache` and `man` for caches and external clients |
| `devices_manager` | MQTT v3/v4/v5, LoRaWAN, device decoding, uplink/downlink, gRPC server | Keep codecs in `protocol`, device workflows in `service`, and connection/storage adapters in `man` or `integration` |
| `common_define` | Shared ID/EUI/time types, events, database entities, cross-process data structures | Must not depend on application crates; public serialization and Redis representations are compatibility contracts |
| `device_info` | Device online state and LoRaWAN/Snap information stored in Redis | Reuse `common_define` types; do not duplicate key or encoding rules |
| `snap_config` | Configuration loading and shared database/Redis/TSDB/log configuration | Remain independent of specific applications; application-specific fields stay in each application's `load.rs` |
| `snap_model` | Device model files and data-name mapping | Do not change model ID bit layout, language fields, or default fallback behavior without tests |
| `migration` | PostgreSQL schema migrations | Append and register migrations; keep them synchronized with SeaORM entities |
| `snap_proto` | `Manager` gRPC contract and protobuf event types | `.proto` is the source of truth for generated code; field numbers and enum values are public contracts |
| `hash_name`, `snap_i18n` | Procedural macros | Validate generated-code changes in consuming crates; avoid application dependencies |
| `utils` | Small utilities without business ownership | Must not become a dumping ground for business logic or cross-layer dependencies |

Dependencies must point from application layers toward shared layers. Shared crates such as `common_define`, `snap_config`, `snap_proto`, and `utils` must not depend on `snap_api` or `devices_manager`. When multiple crates use a new third-party dependency, define its version in the root `[workspace.dependencies]` first, then use `workspace = true` in members. Dependency changes must include the corresponding `Cargo.lock` update.

## Rust and Async Code

- Most workspace crates use Rust 2021 edition, while `snap_proto` uses Rust 2024 edition. The repository does not pin a `rust-toolchain`; the selected toolchain must support the 2024 edition. Do not normalize or downgrade editions without an explicit requirement.
- Use the root `rustfmt.toml` for formatting and `clippy.toml` for lint configuration. The repository has historical formatting differences. Limit formatting to files changed by the task and avoid unrelated repository-wide formatting.
- Do not add synchronous network, disk, or long-running CPU work to Tokio tasks. If blocking is necessary, isolate it explicitly and document its thread and shutdown behavior.
- Background loops must include a wait, backoff, or shutdown condition and must not busy-loop. New `tokio::spawn` calls must make task failures observable rather than silently dropping critical errors.
- Do not add unexplained `unwrap` or `expect` calls for network input, user input, database results, or optional configuration. Startup may fail fast when necessary, but the error must identify the missing component or configuration. Tests and proven invariants are exceptions.
- Continue to use existing `thiserror` and response wrappers for public errors and `tracing` for logs. Never log passwords, JWTs, OSS keys, TSDB tokens, certificates, complete authorization headers, or device keys.
- Keep one-off logic local unless there is a concrete reuse requirement. Avoid introducing cross-crate abstractions for a single call site.

## API and Authentication Contracts

- The public API root is `/api/v1`. When adding or changing an endpoint, update router registration, `#[utoipa::path]`, request and response schemas, status codes, and authentication requirements together.
- Handlers in `crates/snap_api/src/api/restful/` should only perform extraction and validation, read authentication context, orchestrate transaction boundaries, and convert responses. Reusable business rules belong in `crates/snap_api/src/service/`.
- Protected device, data, integration, and decode routes currently use the `service::user::auth` middleware. Admin routes have a separate authentication flow. Every new route must explicitly belong to the public, authenticated-user, or administrator boundary; router reachability is not evidence that a route is safe.
- `api.cors` is an explicit configuration switch. Do not enable it by default or broaden origins, headers, or methods. Authentication, CORS, upload-limit, and error-mapping changes require security regression tests.
- Existing HTTP, gRPC, and JSON field names, types, optionality, and semantics are external contracts. Breaking changes require an explicit migration plan, not an implicit dual implementation.
- User-visible messages should use `crates/snap_api/locales/` and the existing `tt!` mechanism. Each key must provide consistent `en` and `zh` entries with identical `%{placeholder}` sets, or the procedural macro and runtime translation can diverge.

## Device Protocol and Message Contracts

- MQTT v3/v4/v5 and LoRaWAN parsers and encoders are high-risk code. Changes to packet layout, remaining length, QoS, packet IDs, LoRaWAN counters, MIC handling, encryption, or downlink scheduling must include normal, boundary, truncated, and invalid-input tests.
- Validate length and range before indexing or allocating from untrusted bytes. Parsers must not permit panics, arithmetic overflow, or unbounded allocation that could cause denial of service.
- Reuse Redis key, pub/sub topic, and event definitions from `common_define`. Changes to keys, topics, or payloads must be checked across `snap_api`, `devices_manager`, `device_info`, and compatibility with deployed data.
- Never reuse or renumber published field numbers, RPC names, or enum numeric values in `crates/snap_proto/proto/manager.proto`. Reserve removed field numbers. Prefer optional and backward-compatible additions.
- `tonic-build` output belongs in the Cargo build directory and must not be committed or edited manually. When `GwConfig` fields change, also review the serde attributes in `crates/snap_proto/build.rs`.
- `crates/snap_proto/src/event.rs` contains hand-written prost messages rather than output generated from `manager.proto`. Changes to its tags or encoding are also cross-process and persisted-data compatibility changes.

## Database and Storage

- `migration` is the schema source of truth, while `crates/common_define/src/db/entities/` contains the SeaORM mapping. Update both for every table, column, index, constraint, or enum change.
- Do not rewrite a migration that may already have run in an environment. Create a new timestamped migration file, register it in order in `crates/migration/src/lib.rs`, and provide a viable `down`. Explicitly document irreversible operations.
- Use SeaORM transactions for multi-step writes where applicable. Avoid predictable partial completion across PostgreSQL, Redis, and InfluxDB. Cross-store workflows that cannot be atomic must be retryable or idempotent.
- Do not interpolate unvalidated user input directly into SQL or Influx queries. Prefer SeaORM filters and bound values. Dynamic measurements, fields, and ranges must be constrained by types or allowlists.
- Never run migrations or tests against production or shared databases. Validate schema changes with a disposable PostgreSQL instance and an explicit `DATABASE_URL`.
- Redis caches are shared runtime state. Do not treat in-process caches as the only source of truth. TTL, serialization, or deletion changes must cover restart and cache-miss scenarios.

## Configuration and Runtime

Both binaries use a `run` subcommand and read `/etc/snapemu/config.yaml` by default:

```bash
cargo run -p devices_manager -- run --config /path/to/config.yaml
cargo run -p snap_api -- run --config /path/to/config.yaml
```

The shared CLI configuration variable is `SNAPEMU_CONFIG`. Default application configuration prefixes are `SNAPEMU_DEVICE_` and `SNAPEMU_API_`; they can be overridden with `SNAPEMU_DEVICE_ENV_PREFIX`, `SNAPEMU_API_ENV_PREFIX`, or `--env-prefix`. `snap_config` loads the configuration file and then adds the environment source. When adding a configuration field, all of the following are required:

1. Update the relevant serde configuration struct and define safe default or required semantics.
2. Update the API or manager code that consumes the field.
3. Update deployment templates or documentation without embedding real secrets.
4. Add tests or repeatable checks for file-only configuration, environment overrides, and missing fields.

Based on the current startup paths, a complete runtime environment includes at least:

- PostgreSQL: defaults to `localhost:5432/snapemu`.
- Redis: defaults to `localhost:6379/0`.
- InfluxDB: both primary processes read `tsdb` during startup. Current code fails fast when it is absent, so it is not effectively optional.
- gRPC: `devices_manager` listens on `0.0.0.0:5100` by default, and `snap_api` connects to `http://localhost:5100` by default.
- LoRaWAN UDP: defaults to `localhost:1700`; the installation script maps host UDP port 1700.
- API: code defaults to `localhost:8080`, while the `install.sh` template changes it to container address `0.0.0.0:8000`.
- MQTT broker configuration: the `devices_manager` startup path reads and unwraps `mqtt`, so absence causes startup failure.
- `assets/`: the API serves static files from its runtime working directory. The directory is ignored by Git and should be mounted or created by deployment.

`/config` and `/assets` are ignored by `.gitignore`. JWT keys, database and Redis passwords, SMTP credentials, OSS keys and secrets, TSDB tokens, device API tokens, and certificates must come from local configuration or secure environment injection. Never commit, hard-code, snapshot, or log them.

## Deployment and External Repositories

- `install.sh` generates a Compose configuration for PostgreSQL, Redis, API, manager, and web services. Its application configuration currently omits `tsdb` and manager `mqtt`, which startup code reads unconditionally, and Compose defines no InfluxDB service. The script writes `api.web`, while code reads `api.web_url`. Deployment changes must resolve and verify these differences; do not treat the current script as a validated complete development environment.
- `docker/` contains both Debian and Alpine build paths. The Alpine builders pin Rust 1.79/1.81, which cannot build the Rust 2024 edition used by `snap_proto`. Some Dockerfiles also reference a `lorawan_bridge` binary, `snap.sql`, or `snapemu-web/`, none of which exists in the current workspace or repository. Confirm toolchain, target, and build context before modifying these files; do not propagate legacy targets.
- Rust builds require native build tools and `protoc`; the Docker builders install a protobuf compiler. Before running Cargo commands involving `snap_proto` on a host, install `protoc` or set `PROTOC` correctly.
- `SnapEmu-Device/` is an external repository managed by `.gitmodules` and may be uninitialized. Unless a task explicitly requires it, do not initialize it, modify its contents, or update its gitlink. Use standard submodule commands when it is required and report reference changes separately.
- `install.sh` supports Ubuntu/Debian and performs Docker installation, directory creation, and service startup. Automated tests must not run the full script directly. Check syntax first, then validate interaction and generated files in an isolated Linux environment.

## Validation Matrix

Run the smallest relevant validation scope from the repository root. Record why any required command was not run.

| Change scope | Required validation |
| --- | --- |
| Documentation only | Check relative links and commands; run `git diff --check` |
| One Rust crate | Run `cargo check -p <crate> --all-targets` and `cargo test -p <crate>`; run Clippy over the same scope |
| Cross-crate or workspace dependency | Run `cargo check --workspace --all-targets` and `cargo test --workspace` |
| Rust formatting | Run `cargo fmt --all -- --check`; if it reports historical differences, format only touched code and report the baseline instead of rewriting the repository |
| REST/OpenAPI | Test the target handler and service; with `api.openapi` enabled, verify the `/api/scalar` schema |
| MQTT/LoRaWAN | Run relevant crate tests plus success, round-trip, boundary, and malformed-input tests for the packet or payload |
| Protobuf/gRPC | Run `cargo check -p snap_proto`, then check `snap_api` and `devices_manager`; `protoc` is required |
| Migration/entity | Run `cargo test -p migration`, then perform up/down/up and application-query smoke tests against disposable PostgreSQL |
| Configuration | Start or construct API and manager configuration from temporary files, covering environment overrides and missing fields |
| `install.sh` | Run `bash -n install.sh`, then inspect generated YAML and Compose behavior in isolated Ubuntu/Debian |
| Dockerfile | Build the specific modified target; success of another target is not a substitute |

If Clippy or formatting checks fail in untouched historical code, preserve the output and confirm that the current diff introduces no new issue. Do not use broad `cargo fix` or repository-wide formatting to conceal scope.

## Completion Checklist

Before delivery or commit, confirm all of the following:

- The change belongs to the correct crate and does not reverse dependency direction.
- Compatibility impact on public APIs, protobuf, events, Redis, configuration, or schemas is documented and tested.
- Migrations, entities, OpenAPI, locales, deployment templates, and other companion files are synchronized as required by the change.
- The diff contains no secrets, local configuration, `target/`, `assets/`, database data, or submodule contents.
- Existing user changes were not overwritten, and no unrelated reordering, renaming, or repository-wide formatting was introduced.
- The smallest relevant validation scope was run, with successes, failures, and environment prerequisites clearly reported.
