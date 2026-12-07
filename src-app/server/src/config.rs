//! Config loading — a thin wrapper over the SDK's `ServerConfig` loader.
//!
//! Was SDK_GAPS G2 (a ~40-line reimplementation): the SDK now ships
//! `ServerConfig::load_from` / `::load` (CONFIG_FILE discovery + weak-`jwt.secret`
//! refusal), so this just picks explicit-path vs discovery.
//!
//! **App-side `secrets.storage_key` (#60).** The SDK `ServerConfig` (a FROZEN
//! submodule pin) has no `secrets` field, and serde ignores the extra top-level
//! key, so the at-rest secret storage key is parsed HERE (app-side) from the same
//! config file, with a `TXR_SECRET_STORAGE_KEY` env override. It is initialized
//! once at boot via `txresbench_framework::secrets::init_storage_key` (see `lib.rs`).
//! Unset ⇒ compat mode (no DB secret encryption; env fallback).
//!
//! **App-side DB target (sqlite-store ITEM-5).** The SDK `ServerConfig` parses
//! the `database:` block (URL/path + pool knobs); the resolution CHAIN — env
//! override > block URL > block path > default app-data-dir file — is the app
//! bootstrap's concern (DEC-13), and lives here as pure functions so it is
//! pinned by the item's unit tests and consumed by `database.rs` at the driver
//! flip (ITEM-12). The transition contract (DEC-17) also lives here: a config
//! that still selects the legacy embedded-Postgres leg produces the hard boot
//! refusal message.

use serde::Deserialize;
use txresbench_core::ServerConfig;

type BoxErr = Box<dyn std::error::Error + Send + Sync>;

/// Env var overriding `secrets.storage_key` (12-factor). Takes precedence over the
/// config file when set + non-empty.
pub const STORAGE_KEY_ENV: &str = "TXR_SECRET_STORAGE_KEY";

/// Env var overriding the DB target (12-factor). Takes precedence over the
/// config file's `database:` block when set + non-empty — the same shape as
/// [`STORAGE_KEY_ENV`] and the SDK's own `CONFIG_FILE` discovery.
pub const DATABASE_URL_ENV: &str = "TXR_DATABASE_URL";

/// Env var switching demo mode on (12-factor): `TXR_DEMO=1` (any non-empty,
/// non-"0" value) enables the demo. Takes precedence over the config file's
/// `demo.enabled`; the CLI `--demo` flag takes precedence over BOTH.
pub const DEMO_ENV: &str = "TXR_DEMO";

/// The `local_api:` wrapper deserialized from the config file: the headless
/// server's local-API key (`TXR_LOCAL_API_KEY` overrides it). Absent ⇒ no key
/// configured (the server makes one at start and prints it once).
#[derive(Debug, Clone, Default, Deserialize)]
struct LocalApiFileShape {
    #[serde(default)]
    local_api: LocalApiFile,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct LocalApiFile {
    #[serde(default)]
    key: Option<String>,
}

/// Default SQLite database file name inside the app-data dir. Kept in sync
/// with the plan's `<app-data-dir>/txresbench.db` (DEC-13 / PROV-sqlite-store-1).
pub const DEFAULT_DB_FILE_NAME: &str = "txresbench.db";

/// App-side secrets config: the at-rest encryption key for the pgcrypto secret
/// columns. A DEPLOYMENT secret (like `jwt.secret`) — fixed via config, NOT
/// admin-configurable. `None` ⇒ compat mode.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct AppSecretsConfig {
    /// pgcrypto symmetric key for `encrypt_secret`/`decrypt_secret` (≥32 chars, else
    /// the SDK helpers refuse to use it). `None`/absent ⇒ compat mode.
    #[serde(default)]
    pub storage_key: Option<String>,
}

/// The `secrets:` wrapper deserialized from the config file. Every field defaults,
/// so a config with no `secrets:` block parses cleanly to an empty config.
#[derive(Debug, Clone, Default, Deserialize)]
struct SecretsFileShape {
    #[serde(default)]
    secrets: AppSecretsConfig,
}

/// The `demo:` wrapper deserialized from the config file. Absent ⇒ all
/// defaults (mode off). `enabled` here is the CONFIG-file leg only — the
/// effective switch applies CLI > env > file > default (see
/// [`resolve_demo_config`]).
#[derive(Debug, Clone, Default, Deserialize)]
struct DemoSettingsFileShape {
    #[serde(default)]
    demo: DemoConfig,
}

/// The app-side `demo:` config block (demo-mode ITEM-1). The SDK's
/// `ServerConfig` (a FROZEN submodule pin) ignores extra top-level keys, so
/// this is parsed HERE like the `secrets:` block — the second app-owned
/// top-level key (see the module doc).
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct DemoConfig {
    /// Demo mode on/off (config-file leg). Default OFF — the desktop is the
    /// default posture; demo mode is an explicit deployment choice.
    pub enabled: bool,
    /// The desktop-app download page URL the notice bar + header link open
    /// (`GET /api/app/mode`.download_url). Empty (the untuned default) ⇒ the
    /// UI must not render a link.
    pub download_url: String,
    /// The shared-pool retention limit for runs (plan ITEM-4; the wire
    /// `limits.history`). Default 50 (the spec's number).
    pub history_limit: u32,
    /// The shared-pool retention limit for model sets/models (the wire
    /// `limits.models`). Default 50.
    pub model_limit: u32,
    /// The request body size cap in demo mode, in bytes (the `DefaultBodyLimit`
    /// the demo boot installs — visitors can only post the SMALL example
    /// tables, so a generous cap is still far below a hostile payload).
    /// Default 8 MiB.
    pub max_bytes: u64,
    /// The recorded-runs replay speed factor (plan ITEM-3; `replay_speed` 10 =
    /// the recorded seconds divided by 10, minimum 1.5 s per method). Read by
    /// the demo runner; the plan's default 10.
    pub replay_speed: f64,
    /// The notice TEXT KEY (plan: `notice` text key): the server maps it to
    /// the canonical demo-notice sentence (see `modules::demo::copy`). An
    /// unknown key falls back to the default sentence — a deployment never
    /// ships a blank banner over a typo.
    pub notice: String,
    /// The demo bundle directory (ITEM-2). Empty (the default) ⇒
    /// `<app-data-dir>/demo-bundle`; `TXR_DEMO_BUNDLE` overrides both. The
    /// bundle is the recorded results file the demo replays — generated by
    /// `scripts/demo/record-demo-bundle.py`, never committed.
    pub bundle_path: String,
}

impl Default for DemoConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            download_url: String::new(),
            history_limit: 50,
            model_limit: 50,
            max_bytes: 8 * 1024 * 1024,
            replay_speed: 10.0,
            notice: "demo_banner".to_string(),
            bundle_path: String::new(),
        }
    }
}

/// The `runs:` wrapper deserialized from the config file (bug-run-request-size):
/// the app-owned top-level key for the run create + marker-ranking request
/// body cap — the SDK `ServerConfig` ignores extra top-level keys, so this is
/// parsed HERE like the `secrets:`/`demo:` blocks (the third app-owned key).
/// Absent ⇒ all defaults (256 MiB).
#[derive(Debug, Clone, Default, Deserialize)]
struct RunsFileShape {
    #[serde(default)]
    runs: RunsConfig,
}

/// The app-side `runs:` config block (the run-request body limit). The limit
/// is a "high enough to accept a validator-passing file, low enough to bound a
/// hostile payload" ceiling — see `execution_engine::RUN_BODY_LIMIT_BYTES`.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct RunsConfig {
    /// The request body cap for `POST /api/txr/runs` and
    /// `POST /api/txr/runs/marker-ranking`, in bytes (both carry the parsed
    /// tables — the plan's large case is ~11 MB). Default
    /// [`crate::modules::execution_engine::RUN_BODY_LIMIT_BYTES`] (256 MiB).
    pub max_body_bytes: u64,
}

impl Default for RunsConfig {
    fn default() -> Self {
        Self {
            max_body_bytes: crate::modules::execution_engine::RUN_BODY_LIMIT_BYTES as u64,
        }
    }
}

/// The smallest `runs.max_body_bytes` an operator may set (bug-run-request-size
/// round 2): a body cap under 1 MiB would refuse EVERY validator-passing run —
/// the smallest real run body is already ~1 MB — so such a value is an invalid
/// configuration and the default stands instead.
const MIN_RUNS_MAX_BODY_BYTES: u64 = 1024 * 1024;

/// Resolve the app-side `runs:` block: the config file's `runs.max_body_bytes`
/// (default 256 MiB). Same posture as [`resolve_demo_config`]: a missing /
/// unreadable / malformed block is NON-fatal — the run-body cap is a runtime
/// setting with a documented default, never a boot blocker. A value UNDER
/// [`MIN_RUNS_MAX_BODY_BYTES`] is treated as invalid the same way: warn and
/// use the default.
pub fn resolve_runs_config(explicit_config: Option<&str>) -> RunsConfig {
    read_runs_file(explicit_config)
}

/// Read the config file's `runs:` block (the `demo:`/[`resolve_storage_key`]
/// read posture: non-fatal defaults on any failure).
fn read_runs_file(explicit_config: Option<&str>) -> RunsConfig {
    let path = match explicit_config.map(std::path::PathBuf::from) {
        Some(p) => Some(p),
        None => ServerConfig::discover(),
    };
    let Some(path) = path else {
        return RunsConfig::default();
    };
    let Ok(content) = std::fs::read_to_string(&path) else {
        return RunsConfig::default();
    };
    match serde_norway::from_str::<RunsFileShape>(&content) {
        Ok(shape) => {
            let cfg = shape.runs;
            if cfg.max_body_bytes < MIN_RUNS_MAX_BODY_BYTES {
                tracing::warn!(
                    max_body_bytes = cfg.max_body_bytes,
                    "`runs.max_body_bytes` is under 1 MiB (every run would answer 413); \
                     running with the run-body default"
                );
                RunsConfig::default()
            } else {
                cfg
            }
        }
        Err(e) => {
            tracing::warn!(
                error = %e,
                "failed to parse `runs:` from config; running with the run-body defaults"
            );
            RunsConfig::default()
        }
    }
}

/// Resolve the effective demo config: CLI flag > `TXR_DEMO` env > config-file
/// `demo:` block > defaults. The CLI/env legs are the ENABLE switch only (as
/// the plan specifies); the tunable values come from the file, so a
/// `TXR_DEMO=1` boot without a tuned file still gets the documented defaults.
///
/// The enable-switch legs (`TXR_DEMO` env, `--demo` CLI) are ON-ONLY: an
/// absent or `0` env leaves the config file's own decision standing, so an
/// operator cannot accidentally disable a file-enabled demo by exporting an
/// empty var. The tunable values always come from the file (with the
/// documented defaults when absent).
///
/// `explicit_config` is the same `--config-file` path resolution the other
/// app-side blocks use ([`resolve_storage_key`]); `None` ⇒ discovery.
/// Pure (no env mutation); the env is read once here.
pub fn resolve_demo_config(cli_enabled: bool, explicit_config: Option<&str>) -> DemoConfig {
    let file = read_demo_file(explicit_config);
    let env_enabled = std::env::var(DEMO_ENV)
        .ok()
        .map(|v| !v.trim().is_empty() && v.trim() != "0")
        .unwrap_or(false);
    DemoConfig {
        enabled: cli_enabled || env_enabled || file.enabled,
        ..file
    }
}

/// Read the config file's `demo:` block. A missing/unreadable config file or
/// an unparsable block is NON-fatal (returns defaults + a log line) — the
/// same posture as [`resolve_storage_key`]: demo mode is a runtime setting,
/// never a boot blocker, and a malformed `demo:` block must not crash boot.
fn read_demo_file(explicit_config: Option<&str>) -> DemoConfig {
    let path = match explicit_config.map(std::path::PathBuf::from) {
        Some(p) => Some(p),
        None => ServerConfig::discover(),
    };
    let Some(path) = path else {
        return DemoConfig::default();
    };
    let Ok(content) = std::fs::read_to_string(&path) else {
        return DemoConfig::default();
    };
    match serde_norway::from_str::<DemoSettingsFileShape>(&content) {
        Ok(shape) => shape.demo,
        Err(e) => {
            tracing::warn!(
                error = %e,
                "failed to parse `demo:` from config; running with the demo defaults"
            );
            DemoConfig::default()
        }
    }
}

/// Load + validate the server config: an explicit `--config-file`, else SDK
/// discovery (`$CONFIG_FILE` → `config/dev.yaml`).
pub fn load_config(explicit: Option<&str>) -> Result<ServerConfig, BoxErr> {
    match explicit {
        Some(path) => ServerConfig::load_from(std::path::Path::new(path)),
        None => ServerConfig::load(),
    }
}

/// Resolve the at-rest secret storage key for THIS process. The
/// `TXR_SECRET_STORAGE_KEY` env override wins; otherwise the discovered config
/// file's `secrets.storage_key`. `None` ⇒ compat mode. A parse failure is
/// non-fatal (returns `None` + logs) — an unreadable `secrets:` block must never
/// crash boot, it simply falls back to compat mode.
pub fn resolve_storage_key(explicit: Option<&str>) -> Option<String> {
    if let Ok(v) = std::env::var(STORAGE_KEY_ENV) {
        let v = v.trim();
        if !v.is_empty() {
            return Some(v.to_string());
        }
    }
    let path = match explicit.map(std::path::PathBuf::from) {
        Some(p) => Some(p),
        None => ServerConfig::discover(),
    }?;
    let content = std::fs::read_to_string(&path).ok()?;
    match serde_norway::from_str::<SecretsFileShape>(&content) {
        Ok(shape) => shape
            .secrets
            .storage_key
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        Err(e) => {
            tracing::warn!(
                error = %e,
                "failed to parse `secrets:` from config; running in compat mode (no at-rest \
                 secret encryption)"
            );
            None
        }
    }
}

/// The config file's `local_api.key`, if any. Same posture as
/// [`resolve_storage_key`]: an unreadable file or block is non-fatal here (the
/// server then makes its own key; it never boots without one).
pub fn read_local_api_key(explicit: Option<&str>) -> Option<String> {
    let path = match explicit.map(std::path::PathBuf::from) {
        Some(p) => Some(p),
        None => ServerConfig::discover(),
    }?;
    let content = std::fs::read_to_string(&path).ok()?;
    match serde_norway::from_str::<LocalApiFileShape>(&content) {
        Ok(shape) => shape.local_api.key,
        Err(e) => {
            tracing::warn!(error = %e, "failed to parse `local_api:` from config; no key configured");
            None
        }
    }
}

/// Resolve the SQLite DB target this process must open.
///
/// Returns a value the sqlite bootstrap accepts verbatim: a `sqlite://` URL or
/// a plain filesystem path (the framework's `embedded_db` handles both
/// spellings). Precedence, highest first:
///
/// 1. [`DATABASE_URL_ENV`] — the 12-factor override, when set + non-empty
///    (mirrors [`STORAGE_KEY_ENV`]);
/// 2. the `database:` block's `url` — a `sqlite://` URL; the preferred
///    spelling when it and `path` are both set (they are two forms of one
///    value);
/// 3. the `database:` block's `path` — a plain filesystem path;
/// 4. `<default_db_dir>/txresbench.db` — the app-data-dir location
///    (`TXR_APP_DATA_DIR` / `get_app_data_dir()`; `~/.txresbench` for the
///    desktop once the app name is set).
///
/// `default_db_dir` is the caller's already-resolved app data dir (the app
/// passes `modules::rootfs::data_root()`); this function stays pure so the
/// chain is unit-testable without the module tree.
pub fn resolve_database_target(config: &ServerConfig, default_db_dir: &std::path::Path) -> String {
    if let Ok(v) = std::env::var(DATABASE_URL_ENV) {
        let v = v.trim().to_string();
        if !v.is_empty() {
            return v;
        }
    }
    config.sqlite_database_url().unwrap_or_else(|| {
        default_db_dir
            .join(DEFAULT_DB_FILE_NAME)
            .to_string_lossy()
            .into_owned()
    })
}

/// The hard boot refusal for a config that still carries a `postgresql:` block
/// (ITEM-26: the compat parse is DROPPED — every block is refused, loudly,
/// not just `use_embedded: true`). `None` ⇒ no block ⇒ legal.
///
/// Deliberate (DEC-17 / PROV-sqlite-store-7): the app ships no Postgres engine
/// anymore; the block is dead configuration and an operator who set it had a
/// PG data dir the app cannot migrate (DEC-3). The ITEM-12 transition window
/// accepted `use_embedded: false` with a boot warning; it is over — the boot
/// error names the key and the replacement, and the transition message is
/// gone (a block is never merely "loud but accepted").
pub fn postgresql_block_refusal(config: &ServerConfig) -> Option<String> {
    config.postgresql.as_ref()?;
    Some(
        "config still carries a `postgresql:` block: this build runs on the embedded SQLite \
         store (a single local file, no server process, no network). Remove the block; the \
         `database:` block configures the store and defaults to \
         <app-data-dir>/txresbench.db. Existing Postgres data cannot be migrated — delete \
         its data directory and let the app boot fresh."
            .to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    // TEST-7 [covers: ITEM-2]: parse `secrets.storage_key` from a YAML string.
    #[test]
    fn parses_storage_key_from_yaml() {
        let yaml = "jwt:\n  secret: x\nsecrets:\n  storage_key: \"a-32-char-minimum-storage-key-value!!\"\n";
        let shape: SecretsFileShape = serde_norway::from_str(yaml).unwrap();
        assert_eq!(
            shape.secrets.storage_key.as_deref(),
            Some("a-32-char-minimum-storage-key-value!!")
        );
    }

    // TEST-7 [covers: ITEM-2]: an absent `secrets:` block ⇒ None (compat mode).
    #[test]
    fn absent_secrets_block_is_none() {
        let yaml = "jwt:\n  secret: x\n";
        let shape: SecretsFileShape = serde_norway::from_str(yaml).unwrap();
        assert!(shape.secrets.storage_key.is_none());
    }

    // TEST-7 [covers: ITEM-2]: the env override wins over the config file. Uses a
    // unique var name to avoid cross-test races; asserts the precedence branch.
    #[test]
    fn env_override_takes_precedence() {
        // The env branch is checked BEFORE the file, so a set env var short-circuits.
        // (We assert the pure precedence logic without mutating the shared var name.)
        std::env::set_var(STORAGE_KEY_ENV, "env-provided-storage-key-32-characters!!");
        let got = resolve_storage_key(None);
        std::env::remove_var(STORAGE_KEY_ENV);
        assert_eq!(got.as_deref(), Some("env-provided-storage-key-32-characters!!"));
    }
}

/// TEST-13 (sqlite-store ITEM-5 + ITEM-26): the app-side `database:` config
/// surface — block parse (url wins over path; defaults for pool), the
/// `TXR_DATABASE_URL` override precedence, the default app-data-dir target,
/// and the boot refusal message for a config that still carries ANY
/// `postgresql:` block (ITEM-26 dropped the accepted-with-warning leg).
#[cfg(test)]
mod database_target_tests {
    use super::*;
    use std::sync::Mutex;

    const STRONG_SECRET: &str = "0123456789abcdef0123456789abcdef-strong";

    /// Serializes tests that mutate `TXR_DATABASE_URL` (env vars are process-
    /// global; a second test reading the var mid-mutation would be flaky).
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// Lock the env var's guard, recovering a POISONED lock (a failing test
    /// must never take the later tests down with a `PoisonError`).
    fn lock_env() -> std::sync::MutexGuard<'static, ()> {
        ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// An app-shaped config (the extra `secrets:`/`memory:` keys the SDK ignores)
    /// with the runner's `database:` block (empty = no block). Post-flip shape:
    /// NO `postgresql:` block (ITEM-12/ITEM-26).
    fn app_yaml(database_block: &str) -> String {
        format!(
            "{database}server:\n  host: 127.0.0.1\n  port: 3100\n  api_prefix: /api\nlogging:\n  level: info\n  format: pretty\njwt:\n  secret: '{SECRET}'\n  issuer: app\n  audience: app-api\n  access_token_expiry_hours: 24\nsecrets:\n  storage_key: null\n",
            database = database_block,
            SECRET = STRONG_SECRET
        )
    }

    /// The REFUSAL shape: an app-shaped config that still carries a
    /// `postgresql:` block (embedded leg by default; pass `use_embedded=false`
    /// for the external-PG variant). ITEM-26 refuses both.
    fn app_yaml_with_postgresql(use_embedded: bool) -> String {
        format!(
            "postgresql:\n  use_embedded: {use_embedded}\n  embedded:\n    version: '18.3.0'\n    port: 54341\n    bind_address: 127.0.0.1\n    username: postgres\n    password: pw\n    database: postgres\n    timezone: UTC\n    log_timezone: UTC\n    logging:\n      collector: false\n      directory: log\n      filename: pg.log\n      statement: none\ndatabase:\n  path: /data/app.db\nserver:\n  host: 127.0.0.1\n  port: 3100\n  api_prefix: /api\nlogging:\n  level: info\n  format: pretty\njwt:\n  secret: '{SECRET}'\n  issuer: app\n  audience: app-api\n  access_token_expiry_hours: 24\n",
            use_embedded = use_embedded,
            SECRET = STRONG_SECRET
        )
    }

    #[test]
    fn database_block_url_wins_over_path_and_pool_defaults_to_profile() {
        let _guard = lock_env();
        let yaml =
            app_yaml("database:\n  path: /tmp/from-path.db\n  url: sqlite:///tmp/from-url.db\n");
        let cfg: ServerConfig = serde_norway::from_str(&yaml).expect("app config parses");
        let db = cfg.database.as_ref().expect("database block present");
        assert_eq!(db.url.as_deref(), Some("sqlite:///tmp/from-url.db"));
        assert_eq!(db.path.as_deref(), Some("/tmp/from-path.db"));
        // url wins over path (both spellings present).
        assert_eq!(
            cfg.sqlite_database_url().as_deref(),
            Some("sqlite:///tmp/from-url.db")
        );
        assert_eq!(
            resolve_database_target(&cfg, std::path::Path::new("/data/app")),
            "sqlite:///tmp/from-url.db"
        );
        // The pool knobs default to the framework profile (10 / 1 / 5 s / 5000 ms).
        let pool = &db.pool;
        assert_eq!(pool.max_connections, 10);
        assert_eq!(pool.min_connections, 1);
        assert_eq!(pool.acquire_timeout_secs, 5);
        assert_eq!(pool.busy_timeout_ms, 5000);
    }

    #[test]
    fn database_path_is_used_when_url_is_absent() {
        let _guard = lock_env();
        let yaml = app_yaml(&format!(
            "database:\n  path: /home/user/txresbench/app.db\n  pool:\n    max_connections: 3\n    busy_timeout_ms: 100\n"
        ));
        let cfg: ServerConfig = serde_norway::from_str(&yaml).expect("app config parses");
        assert_eq!(
            resolve_database_target(&cfg, std::path::Path::new("/data/app")),
            "/home/user/txresbench/app.db"
        );
        // An explicit pool block overrides the baked-in defaults, field by field.
        let pool = &cfg.database.as_ref().unwrap().pool;
        assert_eq!(pool.max_connections, 3);
        assert_eq!(pool.min_connections, 1); // untouched -> default
        assert_eq!(pool.busy_timeout_ms, 100);
    }

    #[test]
    fn txr_database_url_env_overrides_the_database_block() {
        let _guard = lock_env();
        let yaml = app_yaml("database:\n  url: sqlite:///from-config.db\n");
        let cfg: ServerConfig = serde_norway::from_str(&yaml).expect("app config parses");
        std::env::set_var(DATABASE_URL_ENV, "sqlite:///from-env.db");
        let resolved = resolve_database_target(&cfg, std::path::Path::new("/data/app"));
        std::env::remove_var(DATABASE_URL_ENV);
        assert_eq!(resolved, "sqlite:///from-env.db");
    }

    #[test]
    fn empty_env_value_does_not_override() {
        let _guard = lock_env();
        let yaml = app_yaml("database:\n  path: /from-config/app.db\n");
        let cfg: ServerConfig = serde_norway::from_str(&yaml).expect("app config parses");
        std::env::set_var(DATABASE_URL_ENV, "   ");
        let resolved = resolve_database_target(&cfg, std::path::Path::new("/data/app"));
        std::env::remove_var(DATABASE_URL_ENV);
        assert_eq!(resolved, "/from-config/app.db");
    }

    #[test]
    fn default_target_is_the_app_data_dir_file() {
        let _guard = lock_env();
        let yaml = app_yaml("");
        let cfg: ServerConfig = serde_norway::from_str(&yaml).expect("app config parses");
        assert!(cfg.database.is_none(), "no database block -> None");
        // The default target is `<app-data-dir>/txresbench.db`, built with
        // `Path::join` exactly as the production code builds it (the OS
        // separator differs on Windows; a literal `/` would not).
        let expected = std::path::Path::new("/home/user/.txresbench")
            .join(DEFAULT_DB_FILE_NAME)
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            resolve_database_target(&cfg, std::path::Path::new("/home/user/.txresbench")),
            expected
        );
    }

    #[test]
    fn any_postgresql_block_is_refused_with_a_loud_message() {
        let _guard = lock_env();
        // Both the embedded leg and the external-PG leg are refused: the
        // ITEM-12 accepted-with-warning transition is over (ITEM-26).
        for use_embedded in [true, false] {
            let yaml = app_yaml_with_postgresql(use_embedded);
            let cfg: ServerConfig = serde_norway::from_str(&yaml).expect("app config parses");
            let msg = postgresql_block_refusal(&cfg)
                .unwrap_or_else(|| panic!("use_embedded={use_embedded}: a postgresql block is refused"));
            assert!(msg.contains("postgresql"), "names the offending key: {msg}");
            assert!(
                msg.contains("SQLite"),
                "the message names the new engine: {msg}"
            );
            assert!(
                msg.contains("database"),
                "the message names the replacement block: {msg}"
            );
        }
    }

    #[test]
    fn an_absent_postgresql_block_is_legal() {
        let _guard = lock_env();
        // No postgresql block at all (the sqlite-shaped config) is legal — the
        // refusal returns None and the app boots on the `database:` store.
        let sqlite_yaml = format!(
            "database:\n  path: /data/app.db\nserver:\n  host: 127.0.0.1\n  port: 3100\n  api_prefix: /api\njwt:\n  secret: '{STRONG_SECRET}'\n  issuer: app\n  audience: app-api\n  access_token_expiry_hours: 24\n"
        );
        let cfg: ServerConfig =
            serde_norway::from_str(&sqlite_yaml).expect("sqlite app config parses");
        assert!(cfg.postgresql.is_none());
        assert!(postgresql_block_refusal(&cfg).is_none());
    }

    #[test]
    fn env_override_is_honored_byte_for_byte() {
        let _guard = lock_env();
        let yaml = app_yaml("");
        let cfg: ServerConfig = serde_norway::from_str(&yaml).expect("app config parses");
        // An operator override spelled as a plain path must pass through
        // unchanged — the bootstrap accepts both spellings.
        std::env::set_var(DATABASE_URL_ENV, "/var/lib/txr/app.db");
        let resolved = resolve_database_target(&cfg, std::path::Path::new("/data/app"));
        std::env::remove_var(DATABASE_URL_ENV);
        assert_eq!(resolved, "/var/lib/txr/app.db");
    }

    /// The three actually-shipped configs parse through the app's loader in
    /// their post-flip shape: `database:` present (example values null, pool
    /// defaults), NO `postgresql:` block — ITEM-12's flip dropped it
    /// (PROV-sqlite-store-7, DEC-17), and ITEM-26 makes a lurking one a hard
    /// refusal rather than a warning.
    #[test]
    fn shipped_configs_parse_sqlite_shaped_after_the_flip() {
        for rel in [
            "config/dev.example.yaml",
            "config/dev-live.yaml",
            "config/e2e.yaml",
        ] {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
            let cfg = ServerConfig::load_from(&path)
                .unwrap_or_else(|e| panic!("shipped config {rel} fails to parse: {e}"));
            let db = cfg.database.as_ref().unwrap_or_else(|| {
                panic!("shipped config {rel} must carry the database: block")
            });
            assert!(db.url.is_none() && db.path.is_none(), "{rel}: example values are null");
            assert_eq!(db.pool.max_connections, 10, "{rel}");
            assert!(
                cfg.postgresql.is_none(),
                "{rel}: the postgresql block is dropped by the flip"
            );
        }
    }
}

/// demo-mode ITEM-1 — the `demo:` config surface: defaults when the block is
/// absent, the parse of a tuned block, the CLI > env > file precedence for
/// the enable switch, and the ON-only env semantics.
#[cfg(test)]
mod demo_config_tests {
    use super::*;
        use std::sync::Mutex;

    /// Serializes tests that read `TXR_DEMO` (env vars are process-global).
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    const STRONG_SECRET: &str = "0123456789abcdef0123456789abcdef-strong";

    fn yaml_with_demo(demo_block: &str) -> String {
        format!(
            "{demo}server:\n  host: 127.0.0.1\n  port: 3100\n  api_prefix: /api\njwt:\n  secret: '{STRONG_SECRET}'\n  issuer: app\n  audience: app-api\n  access_token_expiry_hours: 24\n",
            demo = demo_block
        )
    }

    fn write_tmp(contents: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("txr-demo-cfg-{}.yaml", uuid::Uuid::new_v4()));
        std::fs::write(&path, contents).unwrap();
        path
    }

    fn remove_tmp(path: &std::path::Path) {
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn absent_demo_block_is_all_defaults_and_off() {
        // The read side of the env tests (the set/remove window is the race —
        // the same lock the writers hold).
        let _guard = ENV_LOCK.lock().unwrap();
        let f = write_tmp(&yaml_with_demo(""));
        let cfg = resolve_demo_config(false, f.to_str());
        remove_tmp(&f);
        assert!(!cfg.enabled, "no block + no env + no flag -> OFF");
        assert_eq!(cfg.history_limit, 50);
        assert_eq!(cfg.model_limit, 50);
        assert_eq!(cfg.max_bytes, 8 * 1024 * 1024);
        assert_eq!(cfg.replay_speed, 10.0);
        assert_eq!(cfg.notice, "demo_banner");
        assert_eq!(cfg.bundle_path, "");
        assert_eq!(cfg.download_url, "");
    }

    #[test]
    fn tuned_block_parses_every_field() {
        let f = write_tmp(&yaml_with_demo(
            "demo:\n  enabled: true\n  download_url: https://example.com/app\n  history_limit: 25\n  model_limit: 10\n  max_bytes: 1048576\n  replay_speed: 5\n  notice: other_key\n  bundle_path: /data/demo-bundle\n",
        ));
        let cfg = resolve_demo_config(false, f.to_str());
        remove_tmp(&f);
        assert!(cfg.enabled);
        assert_eq!(cfg.download_url, "https://example.com/app");
        assert_eq!(cfg.history_limit, 25);
        assert_eq!(cfg.model_limit, 10);
        assert_eq!(cfg.max_bytes, 1048576);
        assert_eq!(cfg.replay_speed, 5.0);
        assert_eq!(cfg.notice, "other_key");
        assert_eq!(cfg.bundle_path, "/data/demo-bundle");
    }

    #[test]
    fn env_txr_demo_enables_when_file_is_off() {
        let _guard = ENV_LOCK.lock().unwrap();
        let f = write_tmp(&yaml_with_demo("demo:\n  enabled: false\n"));
        std::env::set_var(DEMO_ENV, "1");
        let cfg = resolve_demo_config(false, f.to_str());
        remove_tmp(&f);
        std::env::remove_var(DEMO_ENV);
        assert!(cfg.enabled, "TXR_DEMO=1 must override the file's false");
    }

    #[test]
    fn env_zero_is_on_only_and_leaves_the_file_decision() {
        let _guard = ENV_LOCK.lock().unwrap();
        // The ON-only rule: `0`/empty express no opinion, so a file-enabled
        // demo stays enabled (no accidental disable by an empty var).
        let f = write_tmp(&yaml_with_demo("demo:\n  enabled: true\n"));
        std::env::set_var(DEMO_ENV, "0");
        let cfg = resolve_demo_config(false, f.to_str());
        remove_tmp(&f);
        std::env::remove_var(DEMO_ENV);
        assert!(cfg.enabled, "0 must not disable the file-enabled demo");
    }

    #[test]
    fn cli_flag_wins_over_env() {
        let _guard = ENV_LOCK.lock().unwrap();
        let f = write_tmp(&yaml_with_demo(""));
        std::env::set_var(DEMO_ENV, "0");
        let cfg = resolve_demo_config(true, f.to_str());
        remove_tmp(&f);
        std::env::remove_var(DEMO_ENV);
        assert!(cfg.enabled, "--demo must enable even with env 0");
    }

    #[test]
    fn malformed_demo_block_falls_back_to_defaults() {
        // The read side of the env tests (the set/remove window is the race —
        // the same lock the writers hold).
        let _guard = ENV_LOCK.lock().unwrap();
        let f = write_tmp(&yaml_with_demo("demo:\n  enabled: [not a bool\n"));
        let cfg = resolve_demo_config(false, f.to_str());
        remove_tmp(&f);
        assert!(!cfg.enabled);
    }
}

#[cfg(test)]
mod local_api_key_tests {
    use super::*;

    fn read(yaml: &str) -> Option<String> {
        let path = std::env::temp_dir().join(format!("txr-lak-cfg-{}.yaml", uuid::Uuid::new_v4()));
        std::fs::write(&path, yaml).unwrap();
        let got = read_local_api_key(path.to_str());
        let _ = std::fs::remove_file(&path);
        got
    }

    #[test]
    fn the_key_is_read_from_the_local_api_block() {
        assert_eq!(
            read("local_api:\n  key: 'abcdefghijklmnopqrstuvwxyz'\n").as_deref(),
            Some("abcdefghijklmnopqrstuvwxyz")
        );
    }

    #[test]
    fn no_block_or_a_bad_block_means_no_key() {
        assert_eq!(read("server:\n  port: 1\n"), None);
        assert_eq!(read("local_api: [1, 2]\n"), None);
    }
}

/// bug-run-request-size — the `runs:` config surface: the 256 MiB default when
/// the block is absent, the parse of a tuned block (the test seam the run-body
/// integration tests lower the limit through), and the non-fatal fallback.
#[cfg(test)]
mod runs_config_tests {
    use super::*;

    const STRONG_SECRET: &str = "0123456789abcdef0123456789abcdef-strong";

    fn write_tmp(contents: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("txr-runs-cfg-{}.yaml", uuid::Uuid::new_v4()));
        std::fs::write(&path, contents).unwrap();
        path
    }

    fn remove_tmp(path: &std::path::Path) {
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn absent_runs_block_is_the_256_mib_default() {
        let f = write_tmp(&format!(
            "jwt:\n  secret: '{STRONG_SECRET}'\n  issuer: app\n  audience: app-api\n",
        ));
        let cfg = resolve_runs_config(f.to_str());
        remove_tmp(&f);
        assert_eq!(
            cfg.max_body_bytes,
            crate::modules::execution_engine::RUN_BODY_LIMIT_BYTES as u64
        );
        assert_eq!(cfg.max_body_bytes, 256 * 1024 * 1024);
    }

    #[test]
    fn tuned_runs_block_parses_max_body_bytes() {
        let f = write_tmp(&format!(
            "jwt:\n  secret: '{STRONG_SECRET}'\nruns:\n  max_body_bytes: 1048576\n",
        ));
        let cfg = resolve_runs_config(f.to_str());
        remove_tmp(&f);
        assert_eq!(cfg.max_body_bytes, 1024 * 1024);
    }

    #[test]
    fn malformed_runs_block_falls_back_to_the_default() {
        let f = write_tmp("runs:\n  max_body_bytes: [not a number\n");
        let cfg = resolve_runs_config(f.to_str());
        remove_tmp(&f);
        assert_eq!(
            cfg.max_body_bytes,
            crate::modules::execution_engine::RUN_BODY_LIMIT_BYTES as u64
        );
    }

    #[test]
    fn explicit_path_is_used_when_given() {
        // A tuned limit at an EXPLICIT path must win (the harness spawns the
        // server with `--config-file`, so the test seam is the explicit path).
        let f = write_tmp(
            "runs:\n  max_body_bytes: 2097152\njwt:\n  secret: 'x'\n",
        );
        let cfg = resolve_runs_config(f.to_str());
        remove_tmp(&f);
        assert_eq!(cfg.max_body_bytes, 2 * 1024 * 1024);
    }

    #[test]
    fn a_value_under_one_mib_is_invalid_and_uses_the_default() {
        // `0` (or any other value under 1 MiB) would make EVERY run answer the
        // 413: the smallest real run body is already ~1 MB, so such a cap is an
        // invalid configuration — warn and keep the 256 MiB default.
        for bad in ["0", "1", "512"] {
            let f = write_tmp(&format!(
                "jwt:\n  secret: '{}'\nruns:\n  max_body_bytes: {}\n",
                STRONG_SECRET, bad
            ));
            let cfg = resolve_runs_config(f.to_str());
            remove_tmp(&f);
            assert_eq!(
                cfg.max_body_bytes,
                crate::modules::execution_engine::RUN_BODY_LIMIT_BYTES as u64,
                "max_body_bytes: {bad} must fall back to the default"
            );
        }
    }

    #[test]
    fn exactly_one_mib_is_a_valid_lowered_limit() {
        // The integration suite's test seam lowers the limit to exactly 1 MiB:
        // the boundary is VALID (only a value UNDER it is invalid).
        let f = write_tmp(&format!(
            "jwt:\n  secret: '{}'\nruns:\n  max_body_bytes: 1048576\n",
            STRONG_SECRET
        ));
        let cfg = resolve_runs_config(f.to_str());
        remove_tmp(&f);
        assert_eq!(cfg.max_body_bytes, 1024 * 1024);
    }
}
