//! The run drive loop + lane dispatcher + env orchestration + admission
//! wrapper (PLAN ITEM-8, DEC-3/6/7/12/15/16/17): ONE detached task per run,
//! its own lane gate at `at_a_time`, per-method env ensure with a 500 ms
//! status poll, admission through `jobs::admission` (one global cap),
//! stop/skip on the queue, and the `provenance::verify` finally-close
//! discipline for every admitted `jobs` row.
//!
//! ### The shapes
//!
//! - [`RunRuntime`] (the module-installed per-run SSE + run-stop registry) is
//!   `runtime.rs`; the drive loop broadcasts `TxrRunEvent`s through it.
//! - [`start_run`] is the create half (PROV-EE-2's order): validate the
//!   request (400/404) → validate/canonicalize the in-memory parsed tables →
//!   persist the run row (`preparing`) → write the run dir + input snapshot →
//!   classify every selected method (`cannot_run` rows keep their reason;
//!   queued rows start `waiting`) → spawn the detached drive task → the 202
//!   summary (it already reflects the classification). ITEM-10's route seam.
//! - The drive body: `running` → one task per queued method through the lane
//!   gate (`waiting` → lane) → env ensure (the `downloading` state, row
//!   counters + SSE frames on a 500 ms poll) → admission (`admit_within`,
//!   job_type `"sandbox"`, cancel registered BEFORE the admit so a stop
//!   racing the spawn is not lost) → the per-method [`MethodExecutor`]
//!   (ITEM-9's execution/ingest seam) → terminal patch + frames →
//!   `close_slot` in the finally-shaped tail. When every method is terminal
//!   the run finalizes (`finishing → finished`, counts + `predictions_ready`).
//! - Stop/skip/at-a-time control reaches the live drive through the
//!   [`drive_for`] registry — ITEM-9/10's route seams: `signal_stop_all` /
//!   `signal_stop_method` / `signal_skip_method` / `set_at_a_time`.
//!
//! ### Deliberate readings (recorded in DRIFT-1 ITEM-8)
//!
//! - The method row's download counter tracks BOTH fetched artifacts, in
//!   order: while the shared base is not ready the row shows the base's
//!   bytes against the base's size (`bytes_total = base size`), then the
//!   layer's bytes against the manifest `size_bytes` (bug-download-messages
//!   2 — the old reading, a layer-only counter, left the row "waiting"
//!   through a base download that is often the larger one). One line per env
//!   id within a run: the first plan that polls an env id owns its progress
//!   frames, a later plan of the same env shows the waiting message instead
//!   (the shared counter is never read by two rows).
//! - Env failures pass the provider's typed codes through verbatim when they
//!   are in the typed env set; everything else is the engine's `ENV_UNREADY`;
//!   executor errors keep their own typed codes (one reason vocabulary, the
//!   verbatim rule CONS-EE-10).
//! - Stop-all semantics: waiting/downloading methods turn `skipped`, running
//!   methods turn `stopped` with `ABORTED` (EXAMPLE-EE-3's exact shape); a
//!   per-method stop of a waiting/downloading method turns `stopped`.
//! - The global cap bump/restore of DEC-6 is the [`GlobalCapGuard`]: bump at
//!   create, restore at drive finalize only when no other live drive remains.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use tokio::sync::{watch, Notify};
use uuid::Uuid;

use txresbench_core::AppError;

use super::repository::{MethodPatch, NewMethod, NewRun, RunRow, TxrRepository};
use super::runtime::RunRuntime;
use super::types::{
    CreateRunRequest, EngineReasonCode, RunConfig, TxrCoverage, TxrLimits, TxrLogStream,
    TxrMethodState, TxrPhase, TxrProbSource, TxrRequestError, TxrRunCounts, TxrRunEstimate,
    TxrRunInputSummary, TxrRunMode, TxrRunReason, TxrRunStatus, TxrRunSummary, TxrTask,
};
use crate::modules::file_validator::types::{
    CanonicalBundle, CanonicalPatient, JoinOffer, MarkerMapping, ParsedTable, ValidationMode,
    ValidationRequest, DEFAULT_BASELINE_MAX_DAY,
};
use crate::modules::method_catalogue::eligibility;
use crate::modules::method_catalogue::estimate;
use crate::modules::method_list::MethodList;
use crate::modules::method_catalogue::types::{
    EligibilityRequest, EligibilityStatus, EstimateRequest, Method, TimingQuality,
};
use crate::modules::rootfs;
use crate::modules::sandbox::backend::{MilestoneFrame, ProgressFrame, ProgressSink};
use crate::modules::sandbox::method_env::{
    EnvKind, MethodEnvManager, MethodEnvStatus, ProvidedMount,
};
use crate::modules::sandbox::stack::{
    EnvRef, MethodRunMode, MethodRunRequest, MethodRunResult, ModelMount, TXR_BASE_REGISTRY_PREFIX,
};

use super::bundle;
use super::envmanifest;

/// How often the drive loop polls an in-flight env download (PLAN ITEM-8:
/// 500 ms status poll → `bytes_downloaded`/`progress_pct` → row update +
/// `method` SSE frames).
pub const ENV_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// The env-progress frame word of the plan that owns an env's counter while
/// the shared base downloads (PLAN 2, bug-download-messages 2).
pub const ENV_PROGRESS_BASE_MESSAGE_PREFIX: &str = "downloading the shared base for ";

/// The env-progress frame word of the plan that owns an env's counter while
/// the method's layer downloads (PLAN 2).
pub const ENV_PROGRESS_LAYER_MESSAGE_PREFIX: &str = "downloading ";

/// The env-progress frame word of a plan whose env id another plan of the
/// same run already polls (PLAN 4, bug-download-messages 4): no bytes, the
/// waiting sentence, until the environment is ready.
pub const ENV_PROGRESS_WAITING: &str =
    "waiting: another model of this method is downloading the same environment";

/// The env-progress frame word of a plan that must wait for another METHOD's
/// download of the SHARED base (bug-download-messages 4 audit): the base id
/// (`base-r`/`base-py`) is shared across methods of one language family, so
/// a non-owner of the base is not "another model of this method" — it waits
/// on the shared base.
pub const ENV_PROGRESS_BASE_WAITING: &str = "waiting: the shared base is downloading";

// ─────────────────────────────────────────────────────────────────────────────
// The env-provider seam (PROV-SS-4, the `jobs::seams` idiom): the drive loop
// binds three operations through a trait; production is the sandbox module's
// process-wide `MethodEnvManager`, the unit fixture is scripted.
// ─────────────────────────────────────────────────────────────────────────────

/// The env-fetch seam the drive loop holds (CONS-EE-7).
pub trait EnvProvider: Send + Sync {
    /// Blocking fetch/verify/mount of one artifact (call on `spawn_blocking`).
    /// `stop` is this method's stop signal: once set, the call never starts
    /// a download and returns `ENV_DOWNLOAD_CANCELLED`.
    fn ensure(
        &self,
        r: &EnvRef,
        kind: EnvKind,
        deadline: Duration,
        stop: &Arc<AtomicBool>,
    ) -> Result<ProvidedMount, AppError>;
    /// The env's live state (the 500 ms poll's read side).
    fn status(&self, env_id: &str) -> MethodEnvStatus;
    /// Cancel the env's in-flight download of `digest` (a user stop of the
    /// method): another method's download of another file of the same env
    /// goes on.
    fn cancel(&self, env_id: &str, digest: &str);
}

/// The production provider — a thin wrapper over the sandbox module's
/// process-wide manager (the wrapper owns the `&'static` reference — the seam
/// object the module hands to `start_run`).
pub struct RealEnvProvider(&'static MethodEnvManager);

impl EnvProvider for RealEnvProvider {
    fn ensure(
        &self,
        r: &EnvRef,
        kind: EnvKind,
        deadline: Duration,
        stop: &Arc<AtomicBool>,
    ) -> Result<ProvidedMount, AppError> {
        self.0.ensure_until(r, kind, deadline, stop)
    }

    fn status(&self, env_id: &str) -> MethodEnvStatus {
        self.0.status(env_id)
    }

    fn cancel(&self, env_id: &str, digest: &str) {
        self.0.cancel_digest(env_id, digest);
    }
}

/// The production provider.
pub fn real_env_provider() -> Arc<dyn EnvProvider> {
    Arc::new(RealEnvProvider(
        crate::modules::sandbox::method_env::manager(),
    ))
}

// ─────────────────────────────────────────────────────────────────────────────
// EnvRef construction (CONS-EE-8 + ITEM-2 note (i))
// ─────────────────────────────────────────────────────────────────────────────

/// The method LAYER ref: the manifest's own `oci_ref` (the one layer package)
/// + the byte-verify pin (`layer_sha256` — the squashfs digest PROV-SS-1's
/// `EnvRef.digest` is) + the immutable publish tag
/// `<env_id>-<method_version>-<arch>-<sha12>` (the first 12 hex of
/// `layer_sha256`), keyed by the entry's env id.
pub fn layer_env_ref(entry: &envmanifest::ManifestEntry) -> EnvRef {
    EnvRef {
        env_id: entry.env_id.clone(),
        oci_ref: entry.oci_ref.clone(),
        digest: entry.layer_sha256.clone(),
        tag: Some(entry.tag.clone()),
    }
}

/// The BASE ref. With a base record (the manifest's `bases`), the record's
/// own `oci_ref` (the one base package) + immutable tag
/// `<base_id>-<contract>-<arch>-<sha12>`, verified against the record's
/// `squashfs_sha256` — the hash of the published base file. Without one (a
/// manifest from before the base publisher), the old construction: the base
/// package (`ghcr.io/tinnlab/txresbench-env`), tag
/// `base-<family>-<contract>-<arch>`, pinned by the entry's `base_digest`
/// read as a file hash. That value is a
/// Docker image digest, so a real download of such a base fails
/// `ENV_VERIFY_FAILED` (fails closed); only the qa-hardening dev publisher's
/// manifests put a file hash there. The pin is [`envmanifest::base_pin`] in
/// both cases. The manifest's `base_ref` stays provenance only, and a
/// digest-addressed ref is not used: an OCI manifest digest never equals the
/// payload hash it references.
pub fn base_env_ref(
    entry: &envmanifest::ManifestEntry,
    base: Option<&envmanifest::BaseArtifact>,
) -> EnvRef {
    let digest = envmanifest::base_pin(entry, base).to_string();
    let env_id = base_env_id(entry);
    match base {
        Some(b) => EnvRef {
            env_id,
            oci_ref: b.oci_ref.clone(),
            digest,
            tag: Some(b.tag.clone()),
        },
        None => EnvRef {
            oci_ref: TXR_BASE_REGISTRY_PREFIX.to_string(),
            digest,
            tag: Some(format!("{env_id}-{}-{}", entry.contract, entry.arch.as_str())),
            env_id,
        },
    }
}

/// The base env id the manager keys the base artifact under (`base-py` /
/// `base-r`; the base tag starts with it).
pub fn base_env_id(entry: &envmanifest::ManifestEntry) -> String {
    format!("base-{}", entry.language.base_family())
}

/// The app-log line of an env-failure (bug-download-messages 1 + audit 5):
/// logged ONCE here, from the orchestrator, with the method id, the env id,
/// the source (oci ref) and the provider code — and the RAW machinery error
/// once (in the `error` field; the message itself is a constant, so the raw
/// text is never duplicated). The reason the user sees is the code's plain
/// detail; this line is where the raw text survives. A USER STOP
/// (`ENV_DOWNLOAD_CANCELLED`) is an info, not a warn: stopping is not a
/// failure.
pub(crate) fn log_env_failure(method_id: &str, env_id: &str, oci_ref: &str, e: &AppError) {
    if e.error_code() == crate::modules::sandbox::method_env::ENV_DOWNLOAD_CANCELLED_CODE {
        // A user stop is an info: stopping is not a failure.
        tracing::info!(
            method_id = %method_id,
            env_id = %env_id,
            oci_ref = %oci_ref,
            code = %e.error_code(),
            error = %e,
            "execution engine: method environment download failed"
        );
    } else {
        tracing::warn!(
            method_id = %method_id,
            env_id = %env_id,
            oci_ref = %oci_ref,
            code = %e.error_code(),
            error = %e,
            "execution engine: method environment download failed"
        );
    }
}

/// Which artifact an env-ensure failure came from (the orchestrator logs the
/// failure with the env id + the source ref — the provider's error carries
/// neither).
struct EnvEnsureFailure {
    env: EnvRef,
    error: AppError,
}

/// The typed env-failure reason (INV-2: a download that cannot complete is a
/// method failure with the typed reason — never a silent retry). The
/// provider's own codes pass through verbatim (the reason vocabulary is one
/// list after the reconcile growth — a consumer renderer switches on the
/// code), the VM and WSL runner codes among them
/// ([`crate::modules::sandbox::config::RUNNER_CODES`]); everything else is the engine's `ENV_UNREADY` with the message.
///
/// The DETAIL of a download-failure code is the code's own plain sentence
/// (bug-download-messages 1, FOLLOW-UPS 92/67): the raw machinery text (a
/// failed oras call's stderr, a tool path, a timeout's "last output") never
/// reaches the reason — it goes to the app log at warn where the reason is
/// built. Non-download pass-through codes (the layer/mount/runner family,
/// `ENV_TOOL_MISSING`) keep today's detail: they are not download errors.
pub fn env_failure_reason(err: &AppError) -> TxrRunReason {
    const PASSTHROUGH: &[&str] = &[
        "ENV_LAYER_MANIFEST_INVALID",
        "ENV_LAYER_ENTRY_INVALID",
        "METHOD_ENTRYPOINT_MISSING",
        "SANDBOX_UNAVAILABLE",
        "ENV_TOOL_MISSING",
    ];
    // The download-failure codes with a plain detail (PLAN 1's table).
    const PLAIN_CODES: &[&str] = &[
        "ENV_VERIFY_FAILED",
        "ENV_STAGING_TIMEOUT",
        "ENV_REF_HOST_UNALLOWED",
        "ENV_REPOSITORY_UNKNOWN",
        "ENV_KIND_INVALID",
        "ENV_DOWNLOAD_CANCELLED",
        "ENV_IMAGE_TOOL_MISSING",
    ];
    let code = err.error_code();
    if PASSTHROUGH.contains(&code) || crate::modules::sandbox::config::RUNNER_CODES.contains(&code) {
        TxrRunReason {
            code: code.to_string(),
            detail: err.to_string(),
        }
    } else if PLAIN_CODES.contains(&code) {
        TxrRunReason {
            code: code.to_string(),
            detail: plain_env_detail(code, &err.to_string()),
        }
    } else {
        TxrRunReason::from_engine(
            EngineReasonCode::EnvUnready,
            plain_env_detail(EngineReasonCode::EnvUnready.as_str(), &err.to_string()),
        )
    }
}

/// The plain detail of one env-download failure code (PLAN 1's table —
/// bug-download-messages 1). `raw` is the machinery error text, used ONLY to
/// classify `ENV_REPOSITORY_UNKNOWN` (the registry-unreachable story vs the
/// not-found story vs the catch-all); the classification happens here, in
/// the server, and the raw text itself goes to the app log.
pub(crate) fn plain_env_detail(code: &str, raw: &str) -> String {
    // The words oras's transports print when the registry cannot be reached
    // (a DNS miss, a refused connection, a TCP error, a Go i/o timeout, a
    // TLS handshake failure, an unreachable network). The audit list
    // (bug-download-messages 4) adds the Go/curl timeouts and DNS/route/
    // reset failures.
    const REGISTRY_UNREACHABLE: [&str; 12] = [
        "no such host",
        "connection refused",
        "dial tcp",
        "i/o timeout",
        "network is unreachable",
        "context deadline exceeded",
        "client.timeout exceeded",
        "connection reset",
        "no route to host",
        "server misbehaving",
        "temporary failure in name resolution",
        "tls",
    ];
    // The registry answered, but not with the artifact.
    const NOT_FOUND_PHRASES: [&str; 3] = ["not found", "manifest unknown", "name unknown"];
    let plain = match code {
        "ENV_REPOSITORY_UNKNOWN" => {
            let lower = raw.to_ascii_lowercase();
            // "tls" is a WORD, never a substring of a digest or a longer
            // token; "404" is a standalone token (non-hex, non-digit
            // neighbours) or part of "404 not found" — a sha256 running
            // through "...404..." is no not-found signal.
            let unreachable = REGISTRY_UNREACHABLE.iter().any(|w| {
                if *w == "tls" {
                    contains_ascii_word(&lower, w)
                } else {
                    lower.contains(w)
                }
            });
            if unreachable {
                "The method could not be downloaded: the registry could not be reached. Check the internet connection and run again."
            } else if NOT_FOUND_PHRASES.iter().any(|w| lower.contains(w))
                || contains_standalone_404(&lower)
            {
                "The method could not be downloaded: it was not found in the registry."
            } else {
                "The method could not be downloaded."
            }
        }
        "ENV_STAGING_TIMEOUT" => {
            "The method could not be downloaded: the download did not finish in time. Check the \
             internet connection and run again."
        }
        "ENV_VERIFY_FAILED" => "The downloaded method did not match its record, so it was not used.",
        "ENV_DOWNLOAD_CANCELLED" => "The method download was stopped.",
        "ENV_REF_HOST_UNALLOWED" => {
            "The method could not be downloaded: its address is not one the app downloads from."
        }
        "ENV_KIND_INVALID" => "The method's environment is not in a form the app can use.",
        "ENV_IMAGE_TOOL_MISSING" => {
            "The method could not be downloaded: the app's download tool is missing. Reinstall the app."
        }
        "ENV_UNREADY" => "The method's environment could not be prepared.",
        _ => raw,
    };
    plain.to_string()
}

/// Whether `word` appears in `lower` as a standalone ASCII word (a non-
/// alphanumeric neighbour on both sides): "tls" must read as a word, never
/// as part of a digest or another token (bug-download-messages 4).
fn contains_ascii_word(lower: &str, word: &str) -> bool {
    lower.match_indices(word).any(|(i, _)| {
        let before = lower[..i].chars().next_back();
        let after = lower[i + word.len()..].chars().next();
        !before.is_some_and(|c| c.is_ascii_alphanumeric())
            && !after.is_some_and(|c| c.is_ascii_alphanumeric())
    })
}

/// Whether "404" appears as a standalone token: a neighbour that is a hex
/// digit (a sha256 or URL hex run flows through "404" unchanged) rules it
/// out; a space/slash/colon neighbour counts ("404 Not Found", "…/404").
fn contains_standalone_404(lower: &str) -> bool {
    lower.match_indices("404").any(|(i, _)| {
        let before = lower[..i].chars().next_back();
        let after = lower[i + 3..].chars().next();
        !before.is_some_and(|c| c.is_ascii_hexdigit())
            && !after.is_some_and(|c| c.is_ascii_hexdigit())
    })
}

/// The typed failure reason of an executor error: the error's own code
/// verbatim (the executor's providers emit the closed `BUNDLE_*` /
/// `PREDICTION_INVALID` / `RECALIBRATION_FAILED` / `MODEL_VERIFY_FAILED` /
/// `JOB_TIMEOUT` / `SANDBOX_UNAVAILABLE` set — one vocabulary, CONS-EE-10's
/// verbatim rule).
pub fn execution_failure_reason(err: &AppError) -> TxrRunReason {
    TxrRunReason {
        code: err.error_code().to_string(),
        detail: err.to_string(),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// The lane gate (the board's "run N at a time", DEC-6 + CONS-UI-RUN-11)
// ─────────────────────────────────────────────────────────────────────────────

/// One acquired lane slot; releasing on Drop is what makes "never a third
/// method running" a property of the gate, not of the run loop's arithmetic.
pub struct LanePermit {
    gate: Arc<LaneGate>,
}

impl Drop for LanePermit {
    fn drop(&mut self) {
        self.gate.release();
    }
}

/// The per-run lane gate: a tokio [`Notify`] over a short Mutex critical
/// section (the acquire path never awaits while holding the lock, so the gate
/// cannot serialize the run loop).
pub struct LaneGate {
    lanes: Mutex<usize>,
    active: Mutex<usize>,
    free: Notify,
}

impl LaneGate {
    pub fn new(lanes: usize) -> Arc<Self> {
        Arc::new(Self {
            lanes: Mutex::new(lanes.max(1)),
            active: Mutex::new(0),
            free: Notify::new(),
        })
    }

    /// Try to acquire without waiting (the loop's first attempt — an idle box
    /// pays nothing, the `admit_within` discipline).
    pub fn try_acquire(self: &Arc<Self>) -> Option<LanePermit> {
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        let lanes = *self.lanes.lock().unwrap_or_else(|e| e.into_inner());
        if *active >= lanes {
            return None;
        }
        *active += 1;
        Some(LanePermit { gate: self.clone() })
    }

    /// The wake signal (the lane-waiting loop's select arm; a stale wake —
    /// another waiter consumed the permit — just loops back to the re-check).
    pub async fn when_free(&self) {
        self.free.notified().await;
    }

    /// The current lane count (the F header's "N run at a time").
    pub fn lanes(&self) -> usize {
        *self.lanes.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Held permits (the F header's live "running" count).
    pub fn active(&self) -> usize {
        *self.active.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Mid-run lane change (the F board's lane select): the new count applies
    /// from the next admission; a held permit is never revoked (a running
    /// method is never interrupted — CONS-UI-RUN-11).
    pub fn set_lanes(&self, n: usize) {
        *self.lanes.lock().unwrap_or_else(|e| e.into_inner()) = n.max(1);
        self.free.notify_waiters();
    }

    fn release(&self) {
        *self.active.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
        self.free.notify_one();
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// The per-method execution seam (ITEM-9's half: bundle write +
// run_method_in_stack + predictions ingest + model collection)
// ─────────────────────────────────────────────────────────────────────────────

/// The verified env facts a method runs under (the refs ITEM-9's
/// [`MethodRunRequest`] consumes + the byte digests the method row records —
/// the pins `ensure` verified, so the record is the verification's, not a
/// re-derivation).
#[derive(Debug, Clone)]
pub struct EnvFacts {
    pub base: EnvRef,
    pub layer: EnvRef,
    /// Verified base content digest (64-hex; the row's `env_base_digest`).
    pub base_digest: String,
    /// Verified layer content digest (64-hex; the row's `env_layer_digest`).
    pub layer_digest: String,
    /// The image facts the method row records (the two digests above plus
    /// the version, arch and tags the plan knew).
    pub image: super::types::TxrMethodEnv,
}

/// Everything the per-method executor needs — ITEM-9's context. Owned (the
/// executor runs on its own task; nothing borrows the drive).
pub struct MethodRunContext {
    pub run_id: Uuid,
    pub method_id: String,
    pub label: String,
    pub version: String,
    pub group: String,
    /// The method's `min_draws` (the bundle's per-method draw rule).
    pub min_draws: u32,
    pub env: EnvFacts,
    /// The admitted `jobs` row id (the cancel registration's key).
    pub job_id: Uuid,
    /// The jobs cancel signal (a stop of this method while it executes).
    pub cancel: watch::Receiver<bool>,
    /// The run's config (the bundle settings' source fields).
    pub config: RunConfig,
    /// Detected at run start (DEC-12 — the F header's "on N CPUs").
    pub cpus: u32,
    /// The train-side canonical bundle (train mode, or reuse with a patients
    /// table — its outcomes are then the reuse conversion's training side).
    pub train: Option<Arc<CanonicalBundle>>,
    /// The predict-side canonical bundle (path 2/3).
    pub predict: Option<Arc<CanonicalBundle>>,
    /// The predict-side patients rows (covariates; reuse mode).
    pub predict_patients: Option<Arc<[CanonicalPatient]>>,
    /// The run dir (`analysis-…`; DEC-5) — bundles/output/models live under it.
    pub run_dir: PathBuf,
    /// Whether `/model` outputs are saved (board E's checkbox).
    pub save_models: bool,
    /// What the drive runs (train method vs a resolved reuse asset).
    pub target: RunTarget,
    /// ITEM-9's live channel back into the drive (log lines + progress
    /// frames — the sandbox sink's frames ride this seam).
    pub sink: Arc<dyn MethodSink>,
    /// The method list the run took at its start: the method's facts come
    /// from it, never from a list that replaced it meanwhile.
    pub list: Arc<MethodList>,
    /// The run's ONE marker plan (single-marker-choice round 1a), computed at
    /// run start for learn runs; `None` on reuse/predict runs and the other
    /// callers (exactly today's behaviour).
    pub marker_plan: Option<super::marker_rank::MarkerPlan>,
}

/// The terminal facts the executor learned (the drive loop applies them to
/// the method row in ONE patch + emits the frames — side effects stay in one
/// place).
pub struct MethodOutcome {
    pub state: TxrMethodState,
    /// Present exactly when the state is `failed` (INV-2).
    pub reason: Option<TxrRunReason>,
    pub exit_code: Option<i32>,
    pub duration_ms: Option<u64>,
    pub prob_source: Option<TxrProbSource>,
    pub coverage: Option<TxrCoverage>,
    pub task: Option<TxrTask>,
    /// The produced `/model` facts when the run saves models (X1).
    pub model: Option<ProducedModelFacts>,
    /// The main markers a no-list method of a learn run was given (the run's
    /// marker plan; `None` = not recorded).
    pub markers_used: Option<Vec<String>>,
}

/// The produced-model record the drive loop persists on the method row
/// (PROV-EE-9's fields).
#[derive(Debug, Clone)]
pub struct ProducedModelFacts {
    pub model_out_digest: String,
    pub dir: String,
    pub trained_on_patients: u32,
    pub size_bytes: u64,
    pub own_auc: Option<f64>,
}

/// ITEM-9's seam: one method's execution, from the written bundle to the
/// ingested predictions. `Err` is a machinery failure (the method row fails
/// with the error's typing and the admitted slot closes `failed`); an `Ok`
/// carries the method's verdict (a method that ran and produced bad output is
/// `Ok(state: failed, reason: …)`, never an `Err`).
#[async_trait]
pub trait MethodExecutor: Send + Sync {
    async fn execute(&self, ctx: MethodRunContext) -> Result<MethodOutcome, AppError>;

    /// Why no method can run on this machine at all, if that is known before
    /// a run starts (Windows: WSL 2 is missing or too old; macOS: an Intel
    /// Mac or no VM runtime; Linux: no bubblewrap); `None` = methods can be
    /// tried. "Use example" says it instead of starting a run that cannot
    /// run.
    fn runner_unavailable(&self) -> Option<String> {
        None
    }
}

/// ITEM-9's live channel back into the drive: one method's wrapper log lines
/// + progress frames (the sandbox `ProgressSink`'s frames ride this seam —
/// CONS-EE-5 GAP-1/GAP-2, the log pane streams during the run instead of
/// buffering to completion). The drive's [`RunMethodSink`] appends to
/// `txr_run_logs` + broadcasts `log`/`progress` SSE frames; the method row's
/// `phase` column follows the milestone frames.
pub trait MethodSink: Send + Sync {
    /// One wrapper stdout/stderr line (the sandbox's `log.stdout` /
    /// `log.stderr` frames).
    fn line(&self, stream: TxrLogStream, content: String);
    /// A milestone/progress sample (the sandbox's `fit`/`predict` frames).
    fn progress(&self, phase: TxrPhase, pct: Option<f64>, message: Option<String>);
}

/// The drive-side [`MethodSink`]: an mpsc channel the drain task consumes
/// (the executor's calls never block on a DB write — the sink's frames are
/// enqueued and the drive's drainer appends them, bounded by the module's
/// log cap + the SSE quota).
pub(crate) enum SinkMessage {
    Line {
        stream: TxrLogStream,
        content: String,
    },
    Progress {
        phase: TxrPhase,
        pct: Option<f64>,
        message: Option<String>,
    },
}

#[derive(Clone)]
pub(crate) struct RunMethodSink {
    tx: tokio::sync::mpsc::UnboundedSender<SinkMessage>,
}

impl RunMethodSink {
    /// The pair the drive wires up per method: the sink (handed to the
    /// executor) + the drainer's receiver. When the executor drops its
    /// `Arc` the channel closes and the drain task ends.
    pub(crate) fn channel() -> (Arc<Self>, tokio::sync::mpsc::UnboundedReceiver<SinkMessage>) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        (Arc::new(Self { tx }), rx)
    }
}

impl MethodSink for RunMethodSink {
    fn line(&self, stream: TxrLogStream, content: String) {
        // The line is enqueued and never blocks the executor; the drive's
        // drainer owns the DB write + the SSE broadcast. A closed channel
        // (the run is finalizing) drops the line — logs never fail a method.
        let _ = self.tx.send(SinkMessage::Line { stream, content });
    }

    fn progress(&self, phase: TxrPhase, pct: Option<f64>, message: Option<String>) {
        let _ = self.tx.send(SinkMessage::Progress {
            phase,
            pct,
            message,
        });
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// The run drive + live-drive registry
// ─────────────────────────────────────────────────────────────────────────────

/// A classified selected method (or reuse asset) of the run.
pub struct MethodPlan {
    pub method_id: String,
    pub label: String,
    pub version: String,
    pub group: String,
    pub min_draws: u32,
    /// The environment the method runs in (a train run: the list entry for
    /// this computer; a reuse run: the saved model's own image). `None` only
    /// on a `cannot_run` plan.
    pub env: Option<super::envimage::PlanEnv>,
    pub target: RunTarget,
    /// Whether the row was inserted as `cannot_run` (no task is spawned).
    pub cannot_run: bool,
    /// The cannot-run reason (INV-2 — carried onto the row at persist).
    pub reason: Option<TxrRunReason>,
}

/// What the drive runs (ITEM-9's executor dispatches on this).
pub enum RunTarget {
    /// Train mode: a catalogue method.
    TrainMethod,
    /// Reuse mode: a resolved model asset (DEC-10 — data, not an import).
    ReuseModel { asset: super::types::TxrModelAsset },
}

// ─────────────────────────────────────────────────────────────────────────────
// ITEM-9 — the per-method executor: bundle write + the contract 2.0 call
// orchestration + predictions ingest + model collection (a port of
// `package/core/src/engine.cpp`'s `fit()` + `predict()`; the plan's "bundle
// write per method (ITEM-3/4 output), `run_method_in_stack`, result capture,
// predictions ingest (ITEM-5/6), model-dir collection")
// ─────────────────────────────────────────────────────────────────────────────

/// The displayed (task, outcome, horizon) of a method's column — one
/// deterministic derivation (a response-method task → the response outcome
/// without a horizon; every other runnable method → the run endpoint's
/// survival outcome at the run's look-ahead; TEST-EE-35). See [`run_task`].
pub struct TxrRunOutcomeSpec {
    pub task: TxrTask,
    /// "progression" | "death" | "no_response".
    pub outcome: &'static str,
    /// The survival horizon (None for a response outcome).
    pub horizon: Option<f64>,
}

impl TxrRunOutcomeSpec {
    fn survival(endpoint: super::types::TxrEndpoint, look_ahead: f64) -> Self {
        match endpoint {
            super::types::TxrEndpoint::Pfs => Self {
                task: TxrTask::Pfs,
                outcome: "progression",
                horizon: Some(look_ahead),
            },
            super::types::TxrEndpoint::Os => Self {
                task: TxrTask::Os,
                outcome: "death",
                horizon: Some(look_ahead),
            },
        }
    }

    fn response() -> Self {
        Self {
            task: TxrTask::Response,
            outcome: super::predictions::RESPONSE_OUTCOME,
            horizon: None,
        }
    }
}

/// The task + displayed column of one method (DEC-9's per-method task; the
/// run record and the heatmap column carry it — never the endpoint alone).
fn run_task(
    facts: &Method,
    endpoint: super::types::TxrEndpoint,
    look_ahead: f64,
) -> TxrRunOutcomeSpec {
    if facts
        .tasks
        .iter()
        .any(|t| t.eq_ignore_ascii_case("response"))
    {
        TxrRunOutcomeSpec::response()
    } else {
        TxrRunOutcomeSpec::survival(endpoint, look_ahead)
    }
}

/// The sandbox run seam behind the executor (the injectable boundary): the
/// real seam wraps [`crate::modules::sandbox::service::run_method_in_stack`],
/// the scripted fixtures implement the same contract without bwrap — the
/// ITEM-8 `EnvProvider`/`MethodExecutor` fixture pattern.
#[async_trait]
pub trait StackRunSeam: Send + Sync {
    /// One sandboxed call; `sink` receives the wrapper's live log lines +
    /// milestone frames (the engine's [`MethodSink`] adaptor).
    async fn run(
        &self,
        req: &MethodRunRequest,
        job_id: Uuid,
        sink: Arc<dyn ProgressSink>,
    ) -> Result<MethodRunResult, AppError>;
}

/// The production seam: one `run_method_in_stack` call (PROV-SS-1).
pub struct RealStackSeam {
    pool: sqlx::SqlitePool,
}

impl RealStackSeam {
    pub fn new(pool: sqlx::SqlitePool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl StackRunSeam for RealStackSeam {
    async fn run(
        &self,
        req: &MethodRunRequest,
        job_id: Uuid,
        sink: Arc<dyn ProgressSink>,
    ) -> Result<MethodRunResult, AppError> {
        crate::modules::sandbox::service::run_method_in_stack(
            &self.pool,
            req,
            &[],
            job_id,
            Some(sink),
        )
        .await
    }
}

/// The sandbox `ProgressSink` → engine [`MethodSink`] adaptor: the provider
/// forwards the wrapper's stdout/stderr lines as `log.stdout`/`log.stderr`
/// frames (CONS-EE-5 GAP-2) and the fit/predict milestones as
/// `MilestoneFrame`s (GAP-1).
struct StackSink {
    sink: Arc<dyn MethodSink>,
}

impl ProgressSink for StackSink {
    fn progress(&self, frame: ProgressFrame) {
        let stream = match frame.phase.as_str() {
            crate::modules::sandbox::service::LOG_PHASE_STDOUT => TxrLogStream::Stdout,
            crate::modules::sandbox::service::LOG_PHASE_STDERR => TxrLogStream::Stderr,
            _ => return,
        };
        if let Some(line) = frame.message {
            self.sink.line(stream, line);
        }
    }

    fn milestone(&self, frame: MilestoneFrame) {
        let phase = match frame.id.as_str() {
            "fit" => TxrPhase::Fit,
            "predict" => TxrPhase::Predict,
            _ => return,
        };
        self.sink
            .progress(phase, None, Some(format!("{} {}", frame.id, frame.status)));
    }
}

/// The real [`MethodExecutor`]: one method's full contract-2.0 call sequence
/// (`engine.cpp::fit` + `predict`).
///
/// **Train mode** — the marker selection (ITEM-4) over the run's train side →
/// the train bundle → the calls:
/// - `saves_model` (the 2.0 switch; the whole shipped catalogue declares it):
///   `FitOnly` (writes `/model`) → when the displayed probability needs a
///   conversion, the training-score call (`ReuseModel` over the training
///   cohort; a `fitted` method runs the 3-fold cross-fit instead — fit on the
///   rest, predict the fold, so the map is fitted on out-of-fold risks) →
///   the final `ReuseModel` over the predict surface;
/// - no `saves_model`: the combined `FitPredict` calls (fit + predict in one
///   call with the training files kept alongside — the contract's unset
///   mode);
/// - the final call's output is validated + assembled (ITEM-5) and the
///   missing probability filled by the conversion band (ITEM-6);
///   `prob_source` is native or recalibrated, never mixed (INV-3); the
///   fitted conversion is recorded as `output/<method_id>/conversions.json`
///   (the save flow keeps it with the model, as the package's `save()`
///   does); the produced `/model` tree is collected when the run saves models.
///
/// **Reuse mode** — no fit: one `ReuseModel` call against the verified asset;
/// the probabilities are the model's own native column when it declares one,
/// otherwise the conversion is re-fitted from the reuse run's own outcomes
/// when it carries them (`recalibrated`), otherwise (a predict-only reuse)
/// the saved model's own training conversion for the run's (outcome,
/// horizon) is applied (`converted` — the package's `predict()`). A model
/// without a matching saved conversion reports `prob_source: "none"` + the
/// note naming why, never an invented number (DRIFT-1 ITEM-9 #3).
pub struct StackMethodExecutor {
    pool: sqlx::SqlitePool,
    seam: Arc<dyn StackRunSeam>,
}

impl StackMethodExecutor {
    /// The production executor (the real sandbox seam over the process pool).
    pub fn new(pool: sqlx::SqlitePool) -> Self {
        let seam: Arc<dyn StackRunSeam> = Arc::new(RealStackSeam::new(pool.clone()));
        Self { pool, seam }
    }

    /// The test seam (scripted calls — no bwrap; the ITEM-8 fixture pattern).
    pub fn with_seam(pool: sqlx::SqlitePool, seam: Arc<dyn StackRunSeam>) -> Self {
        Self { pool, seam }
    }
}

/// The terminal arm for a machinery/bundle/prediction refusal — `Ok(state:
/// failed, reason)` (a method that ran and produced bad output is a verdict,
/// never an `Err` — the trait's contract).
fn failed_outcome(reason: TxrRunReason) -> MethodOutcome {
    MethodOutcome {
        state: TxrMethodState::Failed,
        reason: Some(reason),
        exit_code: None,
        duration_ms: None,
        prob_source: None,
        coverage: None,
        task: None,
        model: None,
        markers_used: None,
    }
}

fn aborted_outcome() -> MethodOutcome {
    MethodOutcome {
        state: TxrMethodState::Stopped,
        reason: Some(TxrRunReason::from_engine(
            EngineReasonCode::Aborted,
            "stopped by the user",
        )),
        exit_code: None,
        duration_ms: None,
        prob_source: None,
        coverage: None,
        task: None,
        model: None,
        markers_used: None,
    }
}

/// The engine's typed reason of a bundle refusal (the `BUNDLE_*` code
/// verbatim + the package's message text).
fn bundle_failure(e: &bundle::BundleError) -> TxrRunReason {
    TxrRunReason {
        code: e.code().to_string(),
        detail: e.to_string(),
    }
}

/// The typed failure line of a call result (the package's wording):
/// `JOB_TIMEOUT` for the stopped-by-time arm, `PREDICTION_INVALID` for a
/// non-zero exit (the package's "failed during <mode> (exit code N): last
/// lines"). `None` = the call was healthy.
fn call_failure(method_id: &str, mode: &str, r: &MethodRunResult) -> Option<TxrRunReason> {
    if r.timed_out {
        return Some(TxrRunReason::from_engine(
            EngineReasonCode::JobTimeout,
            format!("method '{method_id}' stopped: the time limit was reached during {mode}"),
        ));
    }
    if r.exit_code != 0 {
        let last: String = r
            .stderr
            .lines()
            .rev()
            .take(20)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("\n");
        return Some(TxrRunReason::from_engine(
            EngineReasonCode::PredictionInvalid,
            format!(
                "method '{method_id}' failed during {mode} (exit code {}):\n{}",
                r.exit_code,
                if last.is_empty() {
                    "(no stderr)"
                } else {
                    &last
                }
            ),
        ));
    }
    None
}

/// The executor-side error shim: an [`AppError`] with the reason's typed code
/// (the drive's `execution_failure_reason` preserves the code verbatim — one
/// reason vocabulary).
fn fail_app(reason: TxrRunReason) -> AppError {
    AppError::new(
        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        reason.code,
        reason.detail,
    )
}

enum CallOutcome {
    Ran(MethodRunResult),
    /// A user stop fired: the method row turns `stopped` + `ABORTED`; the
    /// in-flight sandbox call is NOT killed — the child runs out under the
    /// sandbox's own wall clock (its output is never read), a bounded and
    /// sandboxed tail (DRIFT-1 ITEM-9 #4).
    Aborted,
}

#[async_trait]
impl MethodExecutor for StackMethodExecutor {
    fn runner_unavailable(&self) -> Option<String> {
        #[cfg(target_os = "windows")]
        {
            crate::modules::sandbox::wsl_run::runner_unavailable()
        }
        #[cfg(not(target_os = "windows"))]
        {
            crate::modules::sandbox::config::runner_unavailable()
        }
    }

    async fn execute(&self, ctx: MethodRunContext) -> Result<MethodOutcome, AppError> {
        let method_id = ctx.method_id.clone();
        // `ctx.method_id` is the plan id — for reuse plans that is the MODEL
        // id, not a catalogue method id. start_run validated the asset's
        // catalogue `method_id`; resolve facts from the target, not the plan id.
        // A saved model runs with the facts it was trained with (classify
        // already refused a model whose facts cannot be had).
        let list = ctx.list.clone();
        let facts: std::borrow::Cow<'_, Method> = match &ctx.target {
            RunTarget::TrainMethod => std::borrow::Cow::Borrowed(
                list.method(&method_id).expect("checked at start_run"),
            ),
            RunTarget::ReuseModel { asset } => match envmanifest::reuse_facts_for(
                &list.catalogue,
                &asset.method_id,
                &asset.method_version,
                asset.method_facts.as_ref(),
            ) {
                Ok(facts) => facts,
                Err(refusal) => {
                    return Ok(failed_outcome(TxrRunReason::from_catalogue(
                        crate::modules::method_catalogue::types::ReasonCode::NotRunnable,
                        refusal.detail(),
                    )))
                }
            },
        };
        let facts: &Method = &facts;
        let spec = super::predictions::PredictionSpec::new(facts);
        let settings = method_bundle_settings(&ctx.config, ctx.cpus);
        let limits = crate::modules::sandbox::settings_cache::get(&self.pool).await;
        let timeout_secs = (limits.timeout_secs.max(1) as u64) * 2;

        match &ctx.target {
            RunTarget::TrainMethod => {
                let train = ctx
                    .train
                    .as_deref()
                    .expect("train mode always carries the train side");
                // The per-method covariates flag (bug 2): a train call's
                // settings carry the method's own modes and data verdict.
                let mut settings =
                    train_call_bundle_settings(&ctx.config, ctx.cpus, facts, train, ctx.predict.as_deref());
                // The run's ONE marker plan (computed at run start for learn
                // runs): the no-list methods' marker sets come from it.
                settings.marker_plan = ctx.marker_plan.clone();
                self.execute_train(&ctx, facts, &spec, &settings, timeout_secs)
                    .await
            }
            RunTarget::ReuseModel { asset } => {
                // Reuse runs (saved models) keep their behaviour in this
                // step: the run-wide flag is what they always used.
                self.execute_reuse(&ctx, facts, &spec, &settings, timeout_secs, asset)
                    .await
            }
        }
    }
}

impl StackMethodExecutor {
    /// Train mode (path 1/2): fit + the prediction calls + conversion +
    /// model collection.
    #[allow(clippy::too_many_lines)]
    async fn execute_train(
        &self,
        ctx: &MethodRunContext,
        facts: &Method,
        spec: &super::predictions::PredictionSpec<'_>,
        settings: &bundle::BundleSettings,
        timeout_secs: u64,
    ) -> Result<MethodOutcome, AppError> {
        let method_id = ctx.method_id.clone();
        let train = ctx
            .train
            .clone()
            .expect("train mode always carries the train side");

        // A method whose catalogue covariates requirement is `required` must
        // never be launched without its inputs: the run's Extra inputs switch
        // off leaves its per-method settings with no covariates (bug 2's
        // other half), so this method is refused here — before anything is
        // written — with the typed `BUNDLE_COVARIATES_OFF`, exactly like the
        // other BUNDLE_* refusals (only this method; the run carries on with
        // `none`/`optional` methods, which keep today's rule: switch off →
        // no covariates). The refusal is on the TRAIN path ONLY: a
        // data-carrying reuse run builds its cohort bundles through the
        // shared [`method_bundles`] after its predict call and keeps today's
        // behaviour (the run-wide flag).
        if facts.covariates
            == crate::modules::method_catalogue::types::CovariateMode::Required
            && !ctx.config.covariates
        {
            return Ok(failed_outcome(bundle_failure(
                &bundle::BundleError::CovariatesSwitchedOff,
            )));
        }

        // The marker set, the train bundle and the test bundle over the
        // predict surface ([`method_bundles`]): a refusal is terminal with the
        // typed `BUNDLE_*` code — the method never runs on the wrong markers.
        let MethodBundles {
            selection,
            train: train_bundle,
            test: test_bundle,
        } = match method_bundles(
            &train,
            ctx.predict.as_deref(),
            facts,
            settings,
            ctx.min_draws,
        ) {
            Ok(b) => b,
            Err(e) => return Ok(failed_outcome(bundle_failure(&e))),
        };
        let outcome_spec = run_task(facts, ctx.config.endpoint, settings.look_ahead_day);

        // The too-small-cohort refusal (the user's "refuse the dataset if
        // there is too few patients") comes BEFORE any container call: EVERY
        // method the cross-check concerns ([`needs_crosscheck`]) — a
        // `fitted` method, also when it returns its own probability and
        // would otherwise run no folds at all, AND a fixed-rule method whose
        // shown chances need a conversion band — is refused, with no silent
        // in-sample fallback, when the 3 stratified folds cannot work.
        // [`cohort_folds`] both checks and builds the folds (the one
        // construction the preflight shares), so the cross-fit loop below
        // reuses them; it stratifies on the run's DISPLAYED outcome (fix 1).
        let needs = needs_list(facts, &train_bundle.outcomes, settings);
        let crossfit_folds = if needs_crosscheck(facts, &needs) {
            match cohort_folds(&train_bundle, &needs, &outcome_spec, settings) {
                Ok(folds) => Some(folds),
                Err(e) => return Ok(failed_outcome(bundle_failure(&e))),
            }
        } else {
            None
        };
        // The cohort patient's fold (needed to pick the fold's own
        // cross-checked conversion) in the ONE order the folds were built.
        let fold_of: std::collections::BTreeMap<String, usize> = crossfit_folds
            .as_deref()
            .map(|folds| {
                train_bundle
                    .patient_ids
                    .iter()
                    .zip(folds)
                    .map(|(id, k)| (id.clone(), *k))
                    .collect()
            })
            .unwrap_or_default();

        let bundle_dir = ctx.run_dir.join("bundles").join(&method_id);
        let outputs_dir = ctx.run_dir.join("output").join(&method_id);
        let model_dir = ctx.run_dir.join("models").join(&method_id);
        let mut duration_ms: u64 = 0;
        let mut model_digest: Option<String> = None;

        // ── the fit call (X1's `SIGBENCH_MODE=fit`) ─────────────────────────
        if facts.saves_model {
            if let Err(e) = write_call_input(&bundle_dir, Some(&train_bundle), None) {
                return Ok(failed_outcome(io_failure(&e)));
            }
            ctx.sink
                .progress(TxrPhase::Fit, None, Some(format!("{method_id}: fitting")));
            let req = MethodRunRequest {
                base: ctx.env.base.clone(),
                layer: ctx.env.layer.clone(),
                mode: MethodRunMode::FitOnly,
                bundle_dir: bundle_dir.clone(),
                outputs_dir: outputs_dir.clone(),
                model: None,
                model_out_dir: Some(model_dir.clone()),
                n_cpu: settings.threads,
                timeout_secs: Some(timeout_secs),
            };
            match self.run_one(ctx, &req, &mut duration_ms).await? {
                CallOutcome::Aborted => return Ok(aborted_outcome()),
                CallOutcome::Ran(r) => {
                    if let Some(reason) = call_failure(&method_id, "fit", &r) {
                        return Ok(failed_outcome(reason));
                    }
                    model_digest = match r.model_out_digest {
                        Some(d) => Some(d),
                        None => {
                            // The fit wrote no /model tree — the reuse bind
                            // would verify a digest that does not exist; name
                            // it as the model failure (INV-2's reason).
                            return Ok(failed_outcome(TxrRunReason::from_engine(
                                EngineReasonCode::ModelVerifyFailed,
                                format!(
                                    "method '{method_id}' wrote no /model during fit; nothing can be reused"
                                ),
                            )));
                        }
                    };
                }
            }
        }

        // ── the training scores (the conversion band's input AND the
        //    cross-checked rows of the cohort patients) ──────────────────────
        let mut score_tables: Vec<bundle::CsvTable> = Vec::new();
        // Each fold's FULL `MethodPredictions` (not only `score.table`): the
        // OOF rows + the raw table (the call column) the stitched assembly
        // reads. A fitted method with a need (kind A) already ran these for
        // the conversion; a fitted method with no need (kind B) now runs the
        // SAME per-fold calls — one block, never copied — so its SHOWN native
        // probability and call are out-of-fold too; a fixed-rule method with
        // a need (kind C) keeps the one cohort predict below.
        let mut fold_scores: Vec<super::predictions::MethodPredictions> = Vec::new();
        let mut checked_by_patient: std::collections::BTreeMap<
            String,
            super::predictions::PredictionRow,
        > = std::collections::BTreeMap::new();
        if facts.fitted {
            // The inner 3-fold cross-fit (engine.cpp): the per-fold method
            // runs are the item's v1 calls — fit on the rest, predict the
            // fold, so the SHOWN value is out-of-fold and the map is fitted
            // on out-of-fold risks. The folds come from [`cohort_folds`] —
            // the same construction the preflight checks, one function so
            // the two paths cannot differ — and are STRATIFIED by the
            // displayed outcome, unlike the package's plain inner folds.
            let folds = crossfit_folds
                .as_deref()
                .expect("a fitted method carries its checked folds");
            for k in 0..super::predictions::CROSS_FIT_FOLDS {
                let (sub_bundle, fold_test) = match crossfit_fold_bundles(
                    &train,
                    &train_bundle.patient_ids,
                    &folds,
                    k,
                    settings,
                    ctx.min_draws,
                    &selection,
                ) {
                    Ok(b) => b,
                    Err(e) => return Ok(failed_outcome(bundle_failure(&e))),
                };
                ctx.sink.progress(
                    TxrPhase::Fit,
                    None,
                    Some(format!(
                        "cross-fit {} of {} {}",
                        k + 1,
                        super::predictions::CROSS_FIT_FOLDS,
                        if needs.is_empty() {
                            "to check the chances"
                        } else {
                            "for the probability conversion"
                        }
                    )),
                );
                // The fold's own /model tree (engine.cpp: each fold fits
                // into its OWN work dir — the produced model tree is never
                // overwritten, so the final predict's digest still
                // verifies against the main fit's tree).
                let fold_model_dir = outputs_dir.join(".crossfit").join(k.to_string());
                let fold_digest = if facts.saves_model {
                    if let Err(e) = write_call_input(&bundle_dir, Some(&sub_bundle), None) {
                        return Ok(failed_outcome(io_failure(&e)));
                    }
                    let req = MethodRunRequest {
                        base: ctx.env.base.clone(),
                        layer: ctx.env.layer.clone(),
                        mode: MethodRunMode::FitOnly,
                        bundle_dir: bundle_dir.clone(),
                        outputs_dir: outputs_dir.clone(),
                        model: None,
                        model_out_dir: Some(fold_model_dir.clone()),
                        n_cpu: settings.threads,
                        timeout_secs: Some(timeout_secs),
                    };
                    match self.run_one(ctx, &req, &mut duration_ms).await? {
                        CallOutcome::Aborted => return Ok(aborted_outcome()),
                        CallOutcome::Ran(r) => {
                            if let Some(reason) = call_failure(&method_id, "fit", &r) {
                                return Ok(failed_outcome(reason));
                            }
                            match r.model_out_digest {
                                Some(d) => d,
                                None => {
                                    return Ok(failed_outcome(TxrRunReason::from_engine(
                                            EngineReasonCode::ModelVerifyFailed,
                                            format!(
                                                "method '{method_id}' wrote no /model during cross-fit fold {}",
                                                k + 1
                                            ),
                                        )));
                                }
                            }
                        }
                    }
                } else {
                    String::new()
                };
                let score = self
                    .predict_call(
                        ctx,
                        facts,
                        settings,
                        timeout_secs,
                        &method_id,
                        spec,
                        &outcome_spec,
                        &train_bundle.outcomes,
                        &sub_bundle.params,
                        (!facts.saves_model).then_some(&sub_bundle),
                        &fold_test,
                        facts
                            .saves_model
                            .then_some((fold_digest.as_str(), fold_model_dir.as_path())),
                        (!facts.saves_model).then_some(fold_model_dir.as_path()),
                        &bundle_dir,
                        &outputs_dir,
                        &mut duration_ms,
                    )
                    .await?;
                let Some(score) = score else {
                    return Ok(aborted_outcome());
                };
                // Keep the fold's full assembly: its OOF rows become the
                // cohort patients' shown rows (kind B: native; kind A:
                // the conversion's input), its raw table the stitched
                // call column.
                for row in &score.rows {
                    checked_by_patient.insert(row.patient_id.clone(), row.clone());
                }
                fold_scores.push(score.clone());
                score_tables.push(score.table);
            }
        } else if !needs.is_empty() {
            // One call over the training cohort (engine.cpp's
            // `test_from_train`): the model's scores of the patients it
            // was trained on — the conversion band's training side. A
            // fixed-rule method's shown value IS this score (nothing was
            // learned from it), so the cohort rows are the cross-checked
            // rows, converted by the fold's own conversion.
            let cohort_test = match cohort_test_bundle(&train, settings, ctx.min_draws, &selection)
            {
                Ok(b) => b,
                Err(e) => return Ok(failed_outcome(bundle_failure(&e))),
            };
            let score = self
                .predict_call(
                    ctx,
                    facts,
                    settings,
                    timeout_secs,
                    &method_id,
                    spec,
                    &outcome_spec,
                    &train_bundle.outcomes,
                    &train_bundle.params,
                    (!facts.saves_model).then_some(&train_bundle),
                    &cohort_test,
                    model_digest.as_deref().map(|d| (d, model_dir.as_path())),
                    (!facts.saves_model).then_some(model_dir.as_path()),
                    &bundle_dir,
                    &outputs_dir,
                    &mut duration_ms,
                )
                .await?;
            let Some(score) = score else {
                return Ok(aborted_outcome());
            };
            for row in &score.rows {
                checked_by_patient.insert(row.patient_id.clone(), row.clone());
            }
            fold_scores.push(score.clone());
            score_tables.push(score.table);
        }

        // ── the conversion (ITEM-6's band; one map for the displayed
        //    (outcome, horizon) — INV-3's one-source-per-column rule) ────────
        let outcomes_csv = bundle::parse_csv(
            &train_bundle
                .files
                .iter()
                .find(|f| f.name == "outcomes.csv")
                .map(|f| f.csv.clone())
                .unwrap_or_default(),
        )
        .unwrap_or_else(|_| bundle::CsvTable::empty());
        let conversion = if super::predictions::own_probability(
            &facts.own_outputs,
            outcome_spec.outcome,
            outcome_spec.horizon,
        ) {
            None
        } else {
            let map = score_map_for(&score_tables, spec, &outcome_spec.outcome);
            match super::predictions::fit_recalibration(
                spec,
                &outcomes_csv,
                &map,
                outcome_spec.outcome,
                outcome_spec.horizon,
            ) {
                Ok(c) => Some(c),
                Err(e) => {
                    let reason = TxrRunReason::from_engine(e.engine_code(), e.detail());
                    return Ok(failed_outcome(reason));
                }
            }
        };
        // Every other need the training scores already cover gets its map too
        // (the package's `fit()` keeps one conversion per need in
        // `model.conversions`): the same scores, no extra call. Only the shown
        // map makes this run's column, so a need whose map cannot be learned
        // is left out instead of failing the method.
        let shown_key =
            super::predictions::conversion_key(outcome_spec.outcome, outcome_spec.horizon);
        let mut conversions = super::predictions::Conversions::new();
        if let Some(c) = &conversion {
            conversions.insert(shown_key.clone(), c.clone());
        }
        for (need_outcome, need_horizon) in &needs {
            let key = super::predictions::conversion_key(need_outcome, *need_horizon);
            if key == shown_key {
                continue;
            }
            let map = score_map_for(&score_tables, spec, need_outcome);
            if let Ok(c) = super::predictions::fit_recalibration(
                spec,
                &outcomes_csv,
                &map,
                need_outcome,
                *need_horizon,
            ) {
                conversions.insert(key, c);
            }
        }

        // The shown column's PER-FOLD conversions (the user's cross-checked
        // chances): fold k's patients' chances come from a conversion fitted
        // WITHOUT fold k — on the other folds' cross-checked scores (kind A)
        // or the other folds' cohort scores (kind C, no extra method runs) —
        // so a patient's shown chance never used its own score. The FULL
        // conversion above stays the run's record (conversions.json, the
        // saved model's map) exactly as today.
        let fold_conversions: Vec<super::predictions::Conversion> = if conversion.is_some() {
            let all_scores = score_map_for(&score_tables, spec, outcome_spec.outcome);
            let mut per_fold = Vec::new();
            for k in 0..super::predictions::CROSS_FIT_FOLDS {
                // Fold k's calibration sees the OTHER folds' outcomes ONLY:
                // its IPCW weights' censoring estimate must never include the
                // held-out fold's labels (F4 — a change to fold k's follow-up
                // times moves the full conversion's weights, never
                // conversion_k's).
                let other_ids: std::collections::BTreeSet<String> = fold_of
                    .iter()
                    .filter(|(_, kk)| **kk != k)
                    .map(|(id, _)| id.clone())
                    .collect();
                let fold_outcomes =
                    super::predictions::outcomes_for_patients(&outcomes_csv, &other_ids);
                let other_folds: std::collections::BTreeMap<String, Option<f64>> = all_scores
                    .iter()
                    .filter(|(id, _)| fold_of.get(id.as_str()).copied() != Some(k))
                    .map(|(id, risk)| (id.clone(), *risk))
                    .collect();
                match super::predictions::fit_recalibration(
                    spec,
                    &fold_outcomes,
                    &other_folds,
                    outcome_spec.outcome,
                    outcome_spec.horizon,
                ) {
                    Ok(c) => per_fold.push(c),
                    Err(e) => {
                        let reason = TxrRunReason::from_engine(e.engine_code(), e.detail());
                        return Ok(failed_outcome(reason));
                    }
                }
            }
            per_fold
        } else {
            Vec::new()
        };

        // ── the final predict call over the predict surface ─────────────────
        let score = self
            .predict_call(
                ctx,
                facts,
                settings,
                timeout_secs,
                &method_id,
                spec,
                &outcome_spec,
                &train_bundle.outcomes,
                &train_bundle.params,
                (!facts.saves_model).then_some(&train_bundle),
                &test_bundle,
                model_digest.as_deref().map(|d| (d, model_dir.as_path())),
                (!facts.saves_model).then_some(model_dir.as_path()),
                &bundle_dir,
                &outputs_dir,
                &mut duration_ms,
            )
            .await?;
        let Some(score) = score else {
            return Ok(aborted_outcome());
        };
        // The last call's exit code is 0 here (`call_failure` already refused
        // any non-zero / timed-out result — a healthy last call).
        let exit_code = Some(0);

        // The recorded bundle: the final contract state (params + train +
        // the predict surface) — a rerun reproduces `bundles/<method_id>/`
        // byte-for-byte (ITEM-3's entity rule).
        if let Err(e) = write_recorded_bundle(&bundle_dir, &train_bundle, &test_bundle) {
            return Ok(failed_outcome(io_failure(&e)));
        }

        // The method's own results (its score + yes/no call) — the SHOWN
        // values of a cross-checked method, taken before the rows move into
        // the chance column: the stitched assembly gives the OOF score and
        // call for training-cohort patients (their own fold's row/table) and
        // the full-fit values for predict-surface patients who were never
        // trained on; a method the cross-check does not concern keeps the
        // final call's assembly (kind D).
        let native = if needs_crosscheck(facts, &needs) {
            let checked_tables: Vec<&bundle::CsvTable> =
                fold_scores.iter().map(|s| &s.table).collect();
            let stitched = super::predictions::stitched_predictions(
                &score,
                &checked_by_patient,
                &checked_tables,
            );
            super::predictions::native_column(&stitched)
        } else {
            super::predictions::native_column(&score)
        };
        // The own-data AUC of the run from the SAME stitched numbers: per
        // patient the cross-checked score (the OOF risk, or the OOF native
        // probability when the method gave no risk) — a learning method's
        // own-probability column now has one too (kind B). The map is built
        // from the CHECKED rows FIRST, then the final predict's rows are
        // added only for patients the cross-check never saw: with a separate
        // predict file the cohort is not in `score.rows` at all, so walking
        // the final rows would lose the OOF numbers (F1).
        let auc_scores: std::collections::BTreeMap<String, Option<f64>> =
            if needs_crosscheck(facts, &needs) {
                let mut map: std::collections::BTreeMap<String, Option<f64>> = checked_by_patient
                    .iter()
                    .map(|(id, row)| (id.clone(), row.risk.or(row.probability)))
                    .collect();
                for row in &score.rows {
                    if !map.contains_key(&row.patient_id) {
                        map.insert(row.patient_id.clone(), row.risk.or(row.probability));
                    }
                }
                map
            } else {
                std::collections::BTreeMap::new()
            };
        // The shown rows: the final predict's patient order, with the
        // cohort patients at their cross-checked values (OOF for a learning
        // method, the cohort row for a fixed rule) and the outsiders at the
        // full-fit row — converted by the patient's own fold's conversion
        // (fitted without that fold), or by the full conversion for a
        // patient who was never trained on. A method the cross-check does
        // not concern keeps today's rows exactly (kind D).
        let (prob_source, rows) = if needs_crosscheck(facts, &needs) {
            let stitched = super::predictions::stitch_rows(&score.rows, &checked_by_patient);
            match &conversion {
                Some(c) => (
                    TxrProbSource::Recalibrated,
                    super::predictions::crosschecked_rows(
                        &stitched,
                        &fold_of,
                        &fold_conversions,
                        c,
                    ),
                ),
                None => (TxrProbSource::Native, stitched),
            }
        } else {
            match &conversion {
                Some(c) => (
                    TxrProbSource::Recalibrated,
                    super::predictions::converted_rows(c, &score.rows),
                ),
                None => (TxrProbSource::Native, score.rows),
            }
        };
        let coverage = super::predictions::coverage(&rows);

        // The recorded chance column (ITEM-10's PROV-EE-7 read surface:
        // `output/<method_id>/chance.csv` — the assembled per-patient column
        // the heatmap + CSV download serve; the raw container output stays
        // the provenance). A write failure is a typed method failure — a
        // finished method whose column was never recorded would be a hole in
        // the results surface (INV-2, never a silent skip).
        if let Err(e) = super::predictions::write_chance_column(&ctx.run_dir, &method_id, &rows) {
            return Ok(failed_outcome(io_failure(&e)));
        }
        record_native_column(&ctx.run_dir, &method_id, &native);
        // The fitted conversions (the shown one and every other covered
        // need) are recorded beside the column
        // (`output/<method_id>/conversions.json`, the package's
        // `model.conversions` shape): the save flow copies them into the saved
        // model, so a later reuse on new patients — for the shown outcome or
        // another covered one — applies the training map (the package's
        // `save()` keeps the conversions with the model).
        if !conversions.is_empty() {
            if let Err(e) =
                super::predictions::write_conversions(&ctx.run_dir, &method_id, &conversions)
            {
                return Ok(failed_outcome(io_failure(&e)));
            }
        }

        // The produced model: ONLY a `saves_model` method has a `/model` tree
        // (the fit's `model_out_digest`); a combined method's "model" is its
        // train files — recorded in the bundle, never a TxrProducedModel
        // (engine.cpp's `train_files`, not `model_files`).
        let model = if ctx.save_models && facts.saves_model {
            model_digest.as_ref().map(|digest| ProducedModelFacts {
                model_out_digest: digest.clone(),
                dir: model_dir.display().to_string(),
                trained_on_patients: train_bundle.patient_ids.len() as u32,
                size_bytes: dir_size(&model_dir),
                // Only a method the cross-check concerns gets an own_auc (the
                // honesty rule: the score it is measured against is the
                // cross-checked one). Kind D (own probability, fixed rule,
                // nothing learned) keeps `None` — nothing was cross-checked,
                // so no shown number is measured (F5).
                own_auc: if needs_crosscheck(facts, &needs) {
                    own_auc(
                        &auc_scores,
                        &train_bundle,
                        outcome_spec.outcome,
                        outcome_spec.horizon,
                    )
                } else {
                    None
                },
            })
        } else {
            None
        };

        Ok(MethodOutcome {
            state: TxrMethodState::Finished,
            reason: None,
            exit_code,
            duration_ms: Some(duration_ms),
            prob_source: Some(prob_source),
            coverage: Some(coverage),
            task: Some(outcome_spec.task),
            model,
            // The recorded marker list of a no-list method of a learn run
            // (single-marker-choice round 1a: `markers_used` on the method
            // row); fixed-list methods and plan-less calls record nothing.
            markers_used: if super::marker_rank::is_no_list(
                facts.markers.kind,
                facts.required_markers.as_ref(),
            ) && ctx.marker_plan.is_some()
            {
                Some(selection.mains().to_vec())
            } else {
                None
            },
        })
    }

    /// Reuse mode: one `ReuseModel` call against the verified asset.
    async fn execute_reuse(
        &self,
        ctx: &MethodRunContext,
        facts: &Method,
        spec: &super::predictions::PredictionSpec<'_>,
        settings: &bundle::BundleSettings,
        timeout_secs: u64,
        asset: &super::types::TxrModelAsset,
    ) -> Result<MethodOutcome, AppError> {
        let method_id = ctx.method_id.clone();
        let predict = ctx
            .predict
            .clone()
            .expect("reuse mode always carries the predict side");
        // Marker selection for a saved model: the model's RECORDED features
        // (the marker set it was trained on — PLAN.md section 5), not the
        // count rule — but ONLY for a model whose method has NO fixed marker
        // list (the same gate the saved-model eligibility applies; audit
        // fix 2). A fixed-list model keeps today's selection exactly (its
        // list, resolved in the file); a model with no recorded features
        // (saved before they were kept) keeps today's count rule. Each
        // recorded feature is resolved to the predict file's own marker name
        // with the SAME matcher the saved-model eligibility uses
        // (case-insensitive / id / alias), so "can run" and the run agree; a
        // predict file without one is refused by the test bundle
        // (`BUNDLE_TEST_MARKER_MISSING`).
        let recorded_selection = !asset.features.is_empty() && facts.required_markers.is_none();
        let selection = if asset.features.is_empty() || facts.required_markers.is_some() {
            match bundle::method_marker_set(
                &predict,
                &facts.markers,
                facts.required_markers.as_ref(),
            ) {
                Ok(s) => s,
                Err(e) => return Ok(failed_outcome(bundle_failure(&e))),
            }
        } else {
            bundle::selection_for_features(&ctx.list, &asset.features, &predict)
        };
        let test_bundle = match bundle::test_bundle_with_markers(
            ctx.predict_patients.as_deref(),
            &predict,
            settings,
            ctx.min_draws,
            &selection,
        ) {
            Ok(b) => b,
            Err(e) => return Ok(failed_outcome(bundle_failure(&e))),
        };
        let outcome_spec = run_task(facts, ctx.config.endpoint, settings.look_ahead_day);

        // The reuse run's own outcomes (Files-mode reuse) are the model's
        // predict params' `outcomes`; a predict-only reuse carries the empty
        // list (the schema allows it — the predict call has no training data).
        let reuse_train = ctx.train.clone();
        // A cohort whose own train call cannot fit ANY outcome — the two
        // "cannot fit a conversion" causes, `BUNDLE_NO_LEARNABLE_OUTCOME`
        // (fewer than [`bundle::MIN_TRAINING_PATIENTS`] eligible patients for
        // every outcome) and `BUNDLE_NO_TRAINING_PATIENT` (not one eligible
        // row at all: the outcome columns are present but EMPTY, every event
        // is on or before the decision day, or no patient meets `min_draws`)
        // — is NOT a refusal in a reuse run anymore: it IS condition (a) of
        // the "cannot fit a conversion" fallback, and the run keeps the
        // model's SAVED conversion, exactly like a predict-only reuse.
        // Marked here so the cohort stage below is skipped entirely — no
        // cohort call, no rebuild — and the call's outcomes list stays the
        // predict-only empty one. A NATIVE-probability model is exempt: its
        // shown column is its own (there is no conversion to fit), so such a
        // cohort SUCCEEDS as a native-probability run — the fallback below is
        // only consulted for a non-native shown column, and the model keeps
        // its learned outcomes list.
        let mut cohort_cannot_fit = false;
        let reuse_outcomes: Vec<String> = match &reuse_train {
            Some(t) => {
                match bundle::train_bundle_with_markers(t, settings, ctx.min_draws, &selection) {
                    Ok(b) => b.outcomes,
                    Err(bundle::BundleError::NoLearnableOutcome { .. })
                    | Err(bundle::BundleError::NoTrainingPatient { .. }) => {
                        cohort_cannot_fit = true;
                        Vec::new()
                    }
                    Err(e) => return Ok(failed_outcome(bundle_failure(&e))),
                }
            }
            None => Vec::new(),
        };

        // The data-carrying reuse's cohort side — the run's own patients as
        // a train call's FIRST bundles with no predict file
        // ([`method_bundles`]) — and its cross-check, built HERE, BEFORE any
        // container call. The order chosen (brief 4): the whole cohort stage
        // is bundle-stage, so a data-carrying reuse whose cohort cannot
        // cross-check is decided with ZERO extra calls — the predict-surface
        // call below still runs (the fallback shows it, never a cohort
        // call's rows), and a genuine bundle refusal ends the method before
        // anything reaches the sandbox (the train path's rule).
        //
        // THIS stage is the ONE decision point for the conversion: its result
        // is `Some` (bundles + folds — the conversion is re-fitted on the
        // run's own outcomes, `recalibrated`) or `None` (no cohort
        // conversion — exactly the predict-only arm: the saved model's own
        // conversion, `converted`, or no chances). `None` is the state of a
        // predict-only reuse (no cohort at all) and of a native-probability
        // model (its shown column is its own — there is no conversion to
        // cross-check), and ALSO the state the cohort's "cannot fit a
        // conversion" causes below map to; every other bundling error still
        // fails the method.
        //
        // The cohort causes that DO fall back: the cohort's own train
        // bundle "cannot fit" refusals — condition (a):
        // [`BundleError::NoLearnableOutcome`] /
        // [`BundleError::NoTrainingPatient`], handled at BOTH bundle
        // constructions (the first-stage mark above saves the rebuild when
        // the same selection is used, and the two
        // [`method_bundles`]/[`method_bundles_with_selection`] calls here
        // re-derive the marker set from the train file, so the same cause can
        // surface even when the first stage succeeded) — and the
        // too-small-cohort one `BUNDLE_CROSSCHECK_TOO_SMALL` (condition (b),
        // matched on the variant here: some fold's training part has fewer
        // than [`bundle::MIN_TRAINING_PATIENTS`] known labels or fewer than 2
        // of either class — the all-censored and one-class files land here,
        // as does a cohort with no known label at all). A different bundle
        // refusal (e.g. a test patient with no covariate row) still fails.
        let cohort_crosscheck: Option<(MethodBundles, Vec<usize>)> = match (
            &reuse_train,
            super::predictions::own_probability(
                &facts.own_outputs,
                outcome_spec.outcome,
                outcome_spec.horizon,
            ),
        ) {
            (Some(_), false) if cohort_cannot_fit => None,
            (Some(train), false) => 'cohort_bundles: {
                // The cohort's marker set, train bundle and test bundle over
                // the cohort itself are exactly a train call's first bundles
                // with no predict file ([`method_bundles`]) — and exactly the
                // selection the conversion's cohort refit uses (audit fix 3):
                // the recorded-features selection applies ONLY when the model
                // HAS recorded features and has no fixed list; otherwise this
                // is [`method_bundles`] exactly as before (the count rule over
                // the run's training side), never the predict side's selection.
                // Both variants can still refuse with the "cannot fit" causes
                // condition (a) names — the marker set is re-derived from the
                // TRAIN file here (or the test bundle rebuilt over the
                // cohort), so such a cohort yields `None` for the WHOLE
                // cross-check (the fallback: no cohort call, no refit);
                // every other bundle error still fails the method.
                let bundles = if recorded_selection {
                    match method_bundles_with_selection(
                        train,
                        None,
                        settings,
                        ctx.min_draws,
                        &selection,
                    ) {
                        Ok(b) => b,
                        Err(e) if is_cohort_cannot_fit(&e) => break 'cohort_bundles None,
                        Err(e) => return Ok(failed_outcome(bundle_failure(&e))),
                    }
                } else {
                    match method_bundles(train, None, facts, settings, ctx.min_draws) {
                        Ok(b) => b,
                        Err(e) if is_cohort_cannot_fit(&e) => break 'cohort_bundles None,
                        Err(e) => return Ok(failed_outcome(bundle_failure(&e))),
                    }
                };
                let needs = needs_list(facts, &bundles.train.outcomes, settings);
                match cohort_folds(&bundles.train, &needs, &outcome_spec, settings) {
                    Ok(folds) => Some((bundles, folds)),
                    Err(bundle::BundleError::CrossCheckTooSmall { .. }) => None,
                    Err(e) => return Ok(failed_outcome(bundle_failure(&e))),
                }
            }
            _ => None,
        };

        // The fallback state is the predict-only arm's, including the call's
        // outcomes list: a reuse whose cohort cannot fit a conversion
        // predicts like a reuse without one. A native-probability model is
        // NOT in this arm — its shown column is its own (there is no
        // conversion to fit), so it keeps its learned outcomes list and
        // SUCCEEDS as a native-probability run even when the cohort cannot
        // fit anything; the condition below singles out only the non-native
        // shown column.
        let reuse_outcomes: Vec<String> = if reuse_train.is_some()
            && !super::predictions::own_probability(
                &facts.own_outputs,
                outcome_spec.outcome,
                outcome_spec.horizon,
            )
            && cohort_crosscheck.is_none()
        {
            Vec::new()
        } else {
            reuse_outcomes
        };
        let params = params_value(settings, &reuse_outcomes, &selection.mains());

        let bundle_dir = ctx.run_dir.join("bundles").join(&method_id);
        let outputs_dir = ctx.run_dir.join("output").join(&method_id);
        let mut duration_ms: u64 = 0;

        if let Err(e) = write_call_input_with_params(&bundle_dir, &params, None, Some(&test_bundle))
        {
            return Ok(failed_outcome(io_failure(&e)));
        }
        let req = MethodRunRequest {
            base: ctx.env.base.clone(),
            layer: ctx.env.layer.clone(),
            mode: MethodRunMode::ReuseModel,
            bundle_dir: bundle_dir.clone(),
            outputs_dir: outputs_dir.clone(),
            model: Some(ModelMount {
                host_path: PathBuf::from(&asset.host_dir),
                tree_sha256: asset.tree_sha256.clone(),
            }),
            model_out_dir: None,
            n_cpu: settings.threads,
            timeout_secs: Some(timeout_secs),
        };
        let result = match self.run_one(ctx, &req, &mut duration_ms).await? {
            CallOutcome::Aborted => return Ok(aborted_outcome()),
            CallOutcome::Ran(r) => r,
        };
        if let Some(reason) = call_failure(&method_id, "predict", &result) {
            return Ok(failed_outcome(reason));
        }

        // The assembly's validation outcomes: the model's trained set when
        // known (Files mode), else the displayed one when the method declares
        // a native column for it (so the declared-columns check runs — an
        // all-empty accepted column is never silently served).
        let validation_outcomes: Vec<String> = if reuse_outcomes.is_empty()
            && super::predictions::own_probability(
                &facts.own_outputs,
                outcome_spec.outcome,
                outcome_spec.horizon,
            ) {
            vec![outcome_spec.outcome.to_string()]
        } else {
            reuse_outcomes
        };
        let csv = std::fs::read_to_string(outputs_dir.join("predictions.csv")).unwrap_or_default();
        let has_csv = !csv.is_empty();
        let run_json = std::fs::read_to_string(outputs_dir.join("run.json")).unwrap_or_default();
        let score = match super::predictions::method_predictions(
            if has_csv { Some(&csv) } else { None },
            &run_json,
            spec,
            &test_bundle.scored,
            &test_bundle.skipped,
            &validation_outcomes,
            &[settings.look_ahead_day],
            outcome_spec.outcome,
            outcome_spec.horizon,
        ) {
            Ok(m) => m,
            Err(e) => {
                let reason = TxrRunReason::from_engine(e.engine_code(), e.detail());
                return Ok(failed_outcome(reason));
            }
        };
        // The saved model's own results on these patients (score + call),
        // whatever happens to the chance below — a predict-only reuse with no
        // matching conversion still shows what the model itself returned.
        let native = super::predictions::native_column(&score);

        // The order (the package's `predict()` plus the app's cohort refit):
        // 1. a native probability column is served as it is;
        // 2. a reuse run whose cohort's outcomes CAN fit a conversion refits
        //    the conversion on that cohort (`recalibrated`) — the refit wins
        //    over the saved model's map;
        // 3. a predict-only reuse — and the FALLBACK, a reuse run whose
        //    cohort cannot fit a conversion (the three conditions mapped to
        //    "no cohort conversion" here) — applies the conversion the saved
        //    model carries from its training run for this run's (outcome,
        //    horizon) (`converted`, the package's `probability_source`);
        //    without a matching map the column has no chances and each note
        //    says why.
        let (prob_source, rows, applied) = 'conversion: {
            if score.native_column.is_some() {
                break 'conversion (TxrProbSource::Native, score.rows, None);
            }
            if let Some(crosscheck) = cohort_crosscheck.as_ref() {
                // A data-carrying reuse run whose cohort fits a conversion:
                // re-fitted from the model's scores over the run's own cohort
                // (the honest training-side band). The cohort's marker set,
                // train bundle and test bundle over the cohort itself are
                // exactly a train call's first bundles with no predict file
                // ([`method_bundles`]) — they were built BEFORE the first
                // call, by the cohort cross-check above (the ONE decision
                // point that gates this branch: a non-native shown column is
                // exactly what it checked).
                let MethodBundles {
                    train: train_bundle,
                    test: cohort_test,
                    ..
                } = &crosscheck.0;
                let folds = &crosscheck.1;
                let cohort_score = self
                    .predict_call(
                        ctx,
                        facts,
                        settings,
                        timeout_secs,
                        &method_id,
                        spec,
                        &outcome_spec,
                        &train_bundle.outcomes,
                        &train_bundle.params,
                        (!facts.saves_model).then_some(train_bundle),
                        cohort_test,
                        Some((&asset.tree_sha256, Path::new(&asset.host_dir))),
                        None,
                        &bundle_dir,
                        &outputs_dir,
                        &mut duration_ms,
                    )
                    .await?;
                let Some(cohort_score) = cohort_score else {
                    return Ok(aborted_outcome());
                };
                let map = score_map_for(&[cohort_score.table], spec, &outcome_spec.outcome);
                // The conversion is fitted on the cohort, but APPLIED to the
                // predict-surface rows (`score` above — the patients the board
                // scored); the cohort table was only the map's training side.
                let predict_rows = score.rows;
                // The cohort patient's row is its OWN cohort-predict value (the
                // model's score over the cohort — the number the conversion band
                // was fitted on), stitched over the predict-surface row so the
                // shown chance is conversion_k applied to the score the band
                // actually saw; a patient the cohort never saw keeps the
                // predict-surface row and the full conversion.
                let checked_by_patient: std::collections::BTreeMap<
                    String,
                    super::predictions::PredictionRow,
                > = cohort_score
                    .rows
                    .iter()
                    .map(|row| (row.patient_id.clone(), row.clone()))
                    .collect();
                let fold_of: std::collections::BTreeMap<String, usize> = train_bundle
                    .patient_ids
                    .iter()
                    .zip(folds)
                    .map(|(id, k)| (id.clone(), *k))
                    .collect();
                let outcomes_csv = bundle::parse_csv(
                    &train_bundle
                        .files
                        .iter()
                        .find(|f| f.name == "outcomes.csv")
                        .map(|f| f.csv.clone())
                        .unwrap_or_default(),
                )
                .unwrap_or_else(|_| bundle::CsvTable::empty());
                match super::predictions::fit_recalibration(
                    spec,
                    &outcomes_csv,
                    &map,
                    outcome_spec.outcome,
                    outcome_spec.horizon,
                ) {
                    Ok(c) => {
                        // The shown column's PER-FOLD conversions (brief 3's
                        // fixed-rule cross-fit, no extra method runs): fold k's
                        // conversion is fitted on the OTHER folds' cohort scores
                        // and outcomes ONLY — a cohort patient's shown chance
                        // never used its own score, and a change to fold k's
                        // follow-up times never moves its weights (F4). The FULL
                        // conversion above stays the run's record
                        // (conversions.json) exactly as today.
                        let mut fold_conversions: Vec<super::predictions::Conversion> = Vec::new();
                        for k in 0..super::predictions::CROSS_FIT_FOLDS {
                            let other_ids: std::collections::BTreeSet<String> = fold_of
                                .iter()
                                .filter(|(_, kk)| **kk != k)
                                .map(|(id, _)| id.clone())
                                .collect();
                            let fold_outcomes =
                                super::predictions::outcomes_for_patients(&outcomes_csv, &other_ids);
                            let other_folds: std::collections::BTreeMap<String, Option<f64>> = map
                                .iter()
                                .filter(|(id, _)| fold_of.get(id.as_str()).copied() != Some(k))
                                .map(|(id, risk)| (id.clone(), *risk))
                                .collect();
                            match super::predictions::fit_recalibration(
                                spec,
                                &fold_outcomes,
                                &other_folds,
                                outcome_spec.outcome,
                                outcome_spec.horizon,
                            ) {
                                Ok(cc) => fold_conversions.push(cc),
                                Err(super::predictions::CalibrationError::NoUsableTrainingData { .. }) => {
                                    // Condition (c) on ONE fold's conversion too:
                                    // the run falls back to the saved conversion,
                                    // and the rows stay the predict surface's own
                                    // (never the cohort call's stitched ones).
                                    let saved = super::predictions::saved_conversion_rows(
                                        &asset.conversions,
                                        outcome_spec.outcome,
                                        outcome_spec.horizon,
                                        predict_rows,
                                    );
                                    break 'conversion (saved.prob_source, saved.rows, saved.applied);
                                }
                                Err(e) => {
                                    let reason = TxrRunReason::from_engine(e.engine_code(), e.detail());
                                    return Ok(failed_outcome(reason));
                                }
                            }
                        }
                        let stitched =
                            super::predictions::stitch_rows(&predict_rows, &checked_by_patient);
                        break 'conversion (
                            TxrProbSource::Recalibrated,
                            super::predictions::crosschecked_rows(
                                &stitched,
                                &fold_of,
                                &fold_conversions,
                                &c,
                            ),
                            Some((
                                super::predictions::conversion_key(
                                    outcome_spec.outcome,
                                    outcome_spec.horizon,
                                ),
                                c,
                            )),
                        );
                    }
                    Err(super::predictions::CalibrationError::NoUsableTrainingData { .. }) => {
                        // Condition (c): the cohort's own conversion cannot be
                        // fitted (the full fit has no usable (score, label)
                        // pair). The cohort call HAS run, but the shown rows are
                        // NEVER replaced by its rows (no stitch): the predict
                        // surface's own rows get the model's SAVED conversion,
                        // exactly the predict-only arm.
                        let saved = super::predictions::saved_conversion_rows(
                            &asset.conversions,
                            outcome_spec.outcome,
                            outcome_spec.horizon,
                            predict_rows,
                        );
                        break 'conversion (saved.prob_source, saved.rows, saved.applied);
                    }
                    Err(e) => {
                        let reason = TxrRunReason::from_engine(e.engine_code(), e.detail());
                        return Ok(failed_outcome(reason));
                    }
                }
            }
            // A predict-only reuse — and the fallback arm (the cohort's
            // outcomes cannot fit a conversion): the saved model's own
            // conversion (never an invented number — the training fit the
            // package keeps with the model), or no chances with the reason
            // on each row.
            let saved = super::predictions::saved_conversion_rows(
                &asset.conversions,
                outcome_spec.outcome,
                outcome_spec.horizon,
                score.rows,
            );
            break 'conversion (saved.prob_source, saved.rows, saved.applied);
        };
        let coverage = super::predictions::coverage(&rows);

        // The recorded chance column (ITEM-10's read surface — same as the
        // train arm; the reuse column is this run's own) + the conversion it
        // was made with.
        if let Err(e) = super::predictions::write_chance_column(&ctx.run_dir, &method_id, &rows) {
            return Ok(failed_outcome(io_failure(&e)));
        }
        record_native_column(&ctx.run_dir, &method_id, &native);
        if let Some((key, c)) = applied {
            let map = super::predictions::Conversions::from([(key, c)]);
            if let Err(e) = super::predictions::write_conversions(&ctx.run_dir, &method_id, &map) {
                return Ok(failed_outcome(io_failure(&e)));
            }
        }

        Ok(MethodOutcome {
            state: TxrMethodState::Finished,
            reason: None,
            exit_code: Some(result.exit_code),
            duration_ms: Some(duration_ms),
            prob_source: Some(prob_source),
            coverage: Some(coverage),
            task: Some(outcome_spec.task),
            model: None,
            markers_used: None,
        })
    }

    /// One sandboxed call (the seam) + the cancel select: the call runs on
    /// its own task while the cancel channel is watched, so a user stop
    /// mid-call returns `Aborted` promptly (the child itself is bounded by
    /// the sandbox wall clock).
    async fn run_one(
        &self,
        ctx: &MethodRunContext,
        req: &MethodRunRequest,
        duration_ms: &mut u64,
    ) -> Result<CallOutcome, AppError> {
        if *ctx.cancel.borrow() {
            return Ok(CallOutcome::Aborted);
        }
        let seam = self.seam.clone();
        let sink: Arc<dyn ProgressSink> = Arc::new(StackSink {
            sink: ctx.sink.clone(),
        });
        let req = req.clone();
        let job_id = ctx.job_id;
        let mut cancel = ctx.cancel.clone();
        let call = tokio::spawn(async move { seam.run(&req, job_id, sink).await });
        let result = tokio::select! {
            r = call => r.map_err(|e| AppError::internal_error(format!("method call task join: {e}")))??,
            _ = cancel.changed() => return Ok(CallOutcome::Aborted),
        };
        if *ctx.cancel.borrow() {
            return Ok(CallOutcome::Aborted);
        }
        *duration_ms += result.duration_ms;
        Ok(CallOutcome::Ran(result))
    }

    /// One predict-side call (the training-scores or the final surface call):
    /// writes the call's `/input` (params + the test surface, with the
    /// training files when the method cannot save a model), runs it
    /// (`ReuseModel`, or the combined `FitPredict` for a `saves_model: false`
    /// method), validates + assembles the output (ITEM-5). `Ok(None)` = the
    /// method was stopped.
    ///
    /// `params` is the call's `params.json` (the trained side's
    /// `make_params` shape); `train_bundle` is the combined call's training
    /// files (a `saves_model` method's predict never sees `/input/train` —
    /// X1: only `/model` + `/input/test`); `model_mount` is the verified
    /// `/model` tree of the reuse call (digest + host path); `model_out` is
    /// the combined call's `model_out_dir` (the sandbox's fit-mode rule — a
    /// scratch write; the method's produced model is its train files).
    #[allow(clippy::too_many_arguments)]
    async fn predict_call(
        &self,
        ctx: &MethodRunContext,
        facts: &Method,
        settings: &bundle::BundleSettings,
        timeout_secs: u64,
        method_id: &str,
        spec: &super::predictions::PredictionSpec<'_>,
        outcome_spec: &TxrRunOutcomeSpec,
        validation_outcomes: &[String],
        params: &serde_json::Value,
        train_bundle: Option<&bundle::TrainBundle>,
        test_bundle: &bundle::TestBundle,
        model_mount: Option<(&str, &Path)>,
        model_out: Option<&Path>,
        bundle_dir: &Path,
        outputs_dir: &Path,
        duration_ms: &mut u64,
    ) -> Result<Option<super::predictions::MethodPredictions>, AppError> {
        if *ctx.cancel.borrow() {
            return Ok(None);
        }
        let combined = !facts.saves_model;
        if let Err(e) =
            write_call_input_with_params(bundle_dir, params, train_bundle, Some(test_bundle))
        {
            return Err(fail_app(io_failure(&e)));
        }
        let req = MethodRunRequest {
            base: ctx.env.base.clone(),
            layer: ctx.env.layer.clone(),
            mode: if combined {
                MethodRunMode::FitPredict
            } else {
                MethodRunMode::ReuseModel
            },
            bundle_dir: bundle_dir.to_path_buf(),
            outputs_dir: outputs_dir.to_path_buf(),
            model: model_mount.map(|(digest, dir)| ModelMount {
                host_path: dir.to_path_buf(),
                tree_sha256: digest.to_string(),
            }),
            model_out_dir: model_out.map(|p| p.to_path_buf()),
            n_cpu: settings.threads,
            timeout_secs: Some(timeout_secs),
        };
        let result = match self.run_one(ctx, &req, duration_ms).await? {
            CallOutcome::Aborted => return Ok(None),
            CallOutcome::Ran(r) => r,
        };
        if let Some(reason) = call_failure(method_id, "predict", &result) {
            return Err(fail_app(reason));
        }
        let csv = std::fs::read_to_string(outputs_dir.join("predictions.csv")).unwrap_or_default();
        let run_json = std::fs::read_to_string(outputs_dir.join("run.json")).unwrap_or_default();
        match super::predictions::method_predictions(
            Some(&csv),
            &run_json,
            spec,
            &test_bundle.scored,
            &test_bundle.skipped,
            validation_outcomes,
            &[settings.look_ahead_day],
            outcome_spec.outcome,
            outcome_spec.horizon,
        ) {
            Ok(m) => Ok(Some(m)),
            Err(e) => Err(fail_app(TxrRunReason::from_engine(
                e.engine_code(),
                e.detail(),
            ))),
        }
    }
}

/// The bundle settings of one method call of a run (the ONE derivation the
/// executor, the example pick and the tests share): the run config's
/// fields, with `threads` = the per-method lane CPU count over the run's
/// detected `cpus` (DEC-12; it only reaches `params.json`).
pub(crate) fn method_bundle_settings(config: &RunConfig, cpus: u32) -> bundle::BundleSettings {
    bundle::BundleSettings::for_run(config, per_method_cpus(cpus, config.at_a_time))
}

/// The per-method covariates flag (bug 2: the covariates requirement is per
/// method, not per run — the package's `prepare.cpp` reads `st.covariates`
/// per method). The one rule, in one place:
/// - the run's checkbox is off → off (for every method); a method that
///   REQUIRES the inputs is then refused on the TRAIN path
///   (`BUNDLE_COVARIATES_OFF`, [`execute_train`] /
///   [`train_bundle_preflight`]) instead of being launched without them —
///   a data-carrying reuse / predict-only run keeps today's behaviour
///   exactly (the run-wide flag is what it always used);
/// - the method's catalogue `covariates` mode is `none` → off (the method
///   takes no covariates — the train and test bundles are both built without
///   them and the method runs);
/// - `optional` → on ONLY when the train patients table carries a cov_*
///   column AND the call's predict surface has a patients table (a separate
///   predict measurements file has none, so it is off there — train and test
///   then both run without covariates, the package's "this model uses
///   covariates: pass patients …" only ever trips for a method that REQUIRES
///   them);
/// - `required` → on; a missing table is then THIS method's typed refusal
///   (`BUNDLE_COVARIATES_MISSING` / `BUNDLE_TEST_COVARIATES_MISSING`), never
///   a refusal of the whole run.
pub(crate) fn method_covariates(
    run_covariates: bool,
    mode: crate::modules::method_catalogue::types::CovariateMode,
    train_has_covariates: bool,
    predict_has_patients: bool,
) -> bool {
    if !run_covariates {
        return false;
    }
    match mode {
        crate::modules::method_catalogue::types::CovariateMode::None => false,
        crate::modules::method_catalogue::types::CovariateMode::Optional => {
            train_has_covariates && predict_has_patients
        }
        crate::modules::method_catalogue::types::CovariateMode::Required => true,
    }
}

/// The bundle settings of ONE TRAIN-CALL method (the [`method_bundle_settings`]
/// of a train call, with the per-method covariates flag applied): every train
/// path — the executor's `execute` and `call_bundle_preflight` — derives its
/// settings here, so the preflight and the execution never disagree about
/// whether a method's bundles carry covariates. A call without a separate
/// predict file predicts the training cohort itself, whose patients table IS
/// the predict surface ([`method_bundles`]'s `None` arm); a separate predict
/// measurements file carries no patients table.
pub(crate) fn train_call_bundle_settings(
    config: &RunConfig,
    cpus: u32,
    facts: &Method,
    train: &CanonicalBundle,
    predict: Option<&CanonicalBundle>,
) -> bundle::BundleSettings {
    let mut settings = method_bundle_settings(config, cpus);
    settings.covariates = method_covariates(
        config.covariates,
        facts.covariates,
        !train.patients.iter().all(|p| p.covariates.is_empty()),
        predict.is_none(),
    );
    settings
}

/// [`train_bundle_preflight`] over a train call's own context: its canonical
/// sides, its `min_draws` and the settings `execute` builds from it
/// ([`method_bundle_settings`]). The outer `Err` is a context that is not a
/// train call (no train side — an internal error, not a bundle verdict);
/// `Ok(Ok(()))` means the call is not refused with a `BUNDLE_*` code, and
/// `Ok(Err(_))` is the refusal.
pub fn call_bundle_preflight(
    ctx: &MethodRunContext,
    facts: &Method,
) -> Result<Result<(), bundle::BundleError>, AppError> {
    let train = ctx.train.as_deref().ok_or_else(|| {
        AppError::internal_error(format!(
            "method {}: the bundle preflight needs a train call's context (no train side)",
            ctx.method_id
        ))
    })?;
    let mut settings =
        train_call_bundle_settings(&ctx.config, ctx.cpus, facts, train, ctx.predict.as_deref());
    // The run's marker plan (computed at run start for learn runs): the
    // preflight's marker verdicts must be the executor's — a no-list method
    // is not refused/selected by one rule at preflight and another at run.
    settings.marker_plan = ctx.marker_plan.clone();
    Ok(train_bundle_preflight(
        train,
        ctx.predict.as_deref(),
        facts,
        ctx.config.endpoint,
        &settings,
        ctx.min_draws,
    ))
}

/// The bundles a train-mode call builds before its first method call: the
/// per-method marker set (ITEM-4), the train bundle and the test bundle over
/// the predict surface.
pub(crate) struct MethodBundles {
    pub selection: bundle::MarkerSelection,
    pub train: bundle::TrainBundle,
    pub test: bundle::TestBundle,
}

/// Build a train-mode call's [`MethodBundles`] (the `execute_train` stage;
/// pure). The predict surface is the separate predict file when given, else
/// the training cohort (path 2's heatmap rows are the uploaded patients —
/// the prediction surface is the cohort when no predict file is mounted;
/// DRIFT-1 ITEM-9 #1).
pub(crate) fn method_bundles(
    train: &CanonicalBundle,
    predict: Option<&CanonicalBundle>,
    facts: &Method,
    settings: &bundle::BundleSettings,
    min_draws: u32,
) -> Result<MethodBundles, bundle::BundleError> {
    let selection = bundle::method_marker_set_with_plan(
        train,
        &facts.markers,
        facts.required_markers.as_ref(),
        settings.marker_plan.as_ref(),
    )?;
    method_bundles_with_selection(train, predict, settings, min_draws, &selection)
}

/// [`method_bundles`] over an ALREADY-CHOSEN marker selection (the reuse
/// cohort refit's arm: a saved model's recorded markers, not the count rule).
pub(crate) fn method_bundles_with_selection(
    train: &CanonicalBundle,
    predict: Option<&CanonicalBundle>,
    settings: &bundle::BundleSettings,
    min_draws: u32,
    selection: &bundle::MarkerSelection,
) -> Result<MethodBundles, bundle::BundleError> {
    let train_bundle = bundle::train_bundle_with_markers(train, settings, min_draws, selection)?;
    let (predict_bundle, predict_patients): (&CanonicalBundle, Option<&[CanonicalPatient]>) =
        match predict {
            Some(p) => (p, None),
            None => (train, Some(&train.patients)),
        };
    let test_bundle = bundle::test_bundle_with_markers(
        predict_patients,
        predict_bundle,
        settings,
        min_draws,
        selection,
    )?;
    Ok(MethodBundles {
        selection: selection.clone(),
        train: train_bundle,
        test: test_bundle,
    })
}

/// One cross-fit fold's bundles (engine.cpp): the train bundle over the
/// cohort minus fold `k` and the test bundle over fold `k`.
fn crossfit_fold_bundles(
    train: &CanonicalBundle,
    cohort_ids: &[String],
    folds: &[usize],
    k: usize,
    settings: &bundle::BundleSettings,
    min_draws: u32,
    selection: &bundle::MarkerSelection,
) -> Result<(bundle::TrainBundle, bundle::TestBundle), bundle::BundleError> {
    let (rest, fold) = split_folds(train, cohort_ids, folds, k);
    let sub_bundle = bundle::train_bundle_with_markers(&rest, settings, min_draws, selection)?;
    let fold_test = bundle::test_bundle_with_markers(
        Some(&fold.patients),
        &fold,
        settings,
        min_draws,
        selection,
    )?;
    Ok((sub_bundle, fold_test))
}

/// The non-fitted conversion input (engine.cpp's `test_from_train`): the
/// test bundle over the training cohort itself.
fn cohort_test_bundle(
    train: &CanonicalBundle,
    settings: &bundle::BundleSettings,
    min_draws: u32,
    selection: &bundle::MarkerSelection,
) -> Result<bundle::TestBundle, bundle::BundleError> {
    bundle::test_bundle_with_markers(Some(&train.patients), train, settings, min_draws, selection)
}

/// The ONE cross-fit fold construction of the train path — [`execute_train`]
/// and [`train_bundle_preflight`] both take their folds from here, so the two
/// paths cannot differ. The strata come from the outcome the cross-check
/// stratifies on (the run's DISPLAYED outcome when the method learns it,
/// else the first need, else the first trained outcome — the user's fix 1:
/// a fitted method with no need used to stratify on `outcomes[0]`, normally
/// progression, even when the run shows death or a response), the labels are
/// the written `train/outcomes.csv` rows (the sorted cohort — the same
/// order `patient_ids` carries, so `folds[i]` is fold of `patient_ids[i]`),
/// and the folds are [`predictions::crossfit_folds_stratified`] at the run's
/// seed and `K`.
///
/// The user's "refuse the dataset if there is too few patients" rule is
/// enforced HERE: after the strata and the folds are built, every fold's
/// training part is checked — its known-label count against
/// [`bundle::MIN_TRAINING_PATIENTS`] and its per-class counts against
/// [`bundle::CROSSCHECK_FOLD_MIN_PER_CLASS`], in ONE pass — and the first
/// fold that cannot support the stratified fit refuses the method with
/// [`bundle::BundleError::CrossCheckTooSmall`]. A missing or unparsable
/// `outcomes.csv` means no label is known at all: that is the same refusal
/// (never empty folds, never a silent unfit run).
fn cohort_folds(
    train: &bundle::TrainBundle,
    needs: &[(String, Option<f64>)],
    displayed: &TxrRunOutcomeSpec,
    settings: &bundle::BundleSettings,
) -> Result<Vec<usize>, bundle::BundleError> {
    // The strata outcome: the DISPLAYED outcome when the method learns it
    // (the fold strata must match the shown column — a death run never
    // stratifies on progression), else the first need, else the first
    // trained outcome. The horizon is irrelevant here: [`fold_strata`] reads
    // the run's `look_ahead_day` itself (a response outcome needs none).
    let strata_outcome = if train.outcomes.iter().any(|o| o == displayed.outcome) {
        displayed.outcome.to_string()
    } else if let Some((outcome, _)) = needs.first() {
        outcome.clone()
    } else if let Some(outcome) = train.outcomes.first() {
        outcome.clone()
    } else {
        return Err(crosscheck_too_small());
    };
    let outcomes_csv = train
        .files
        .iter()
        .find(|f| f.name == "outcomes.csv")
        .map(|f| f.csv.clone())
        .unwrap_or_default();
    // The bundle wrote this table itself, so the parse always succeeds; the
    // empty-table fallback follows the executor's own reading of the file.
    let table = bundle::parse_csv(&outcomes_csv).unwrap_or_else(|_| bundle::CsvTable::empty());
    let labels = super::predictions::training_labels(&table);
    let strata = super::predictions::fold_strata(&labels, &strata_outcome, settings.look_ahead_day);
    if strata.len() != train.patient_ids.len() {
        // The outcome file is absent or does not parse (its label table is
        // then empty — or otherwise not the sorted cohort, so the strata
        // cannot index the patients). No label is known, so no fold's
        // training part meets the cross-check minimum: refuse (never empty
        // folds — a refusal is what the caller acts on now).
        return Err(crosscheck_too_small());
    }
    debug_assert_eq!(
        strata.len(),
        train.patient_ids.len(),
        "the strata index the cohort one-to-one"
    );
    let folds = super::predictions::crossfit_folds_stratified(
        &strata,
        TxrLimits::SEED as u64,
        super::predictions::CROSS_FIT_FOLDS,
    );
    for k in 0..super::predictions::CROSS_FIT_FOLDS {
        // ONE pass over the training part: the known-label count and both
        // class counts (the same labels [`crossfit_fold_problem`] reports,
        // counted together with the known total).
        let (mut known, mut stratum1, mut stratum2) = (0usize, 0usize, 0usize);
        for (s, f) in strata.iter().zip(&folds) {
            if *f == k {
                continue;
            }
            match *s {
                1 => {
                    known += 1;
                    stratum1 += 1;
                }
                2 => {
                    known += 1;
                    stratum2 += 1;
                }
                _ => {}
            }
        }
        if known < bundle::MIN_TRAINING_PATIENTS
            || stratum1 < bundle::CROSSCHECK_FOLD_MIN_PER_CLASS
            || stratum2 < bundle::CROSSCHECK_FOLD_MIN_PER_CLASS
        {
            return Err(crosscheck_too_small());
        }
    }
    Ok(folds)
}

/// The too-small-cohort refusal with the engine's own thresholds (one
/// construction for the check and its detail).
fn crosscheck_too_small() -> bundle::BundleError {
    bundle::BundleError::CrossCheckTooSmall {
        needed_patients: bundle::MIN_TRAINING_PATIENTS,
        needed_per_class: bundle::CROSSCHECK_FOLD_MIN_PER_CLASS,
    }
}

/// Whether a bundle refusal is one of the two "cannot fit" causes condition
/// (a) names — [`BundleError::NoLearnableOutcome`] (no outcome reaches
/// [`bundle::MIN_TRAINING_PATIENTS`] eligible patients) and
/// [`BundleError::NoTrainingPatient`] (no eligible row at all: the outcome
/// columns are present but empty, every event is on or before the decision
/// day, or no patient meets `min_draws`) — which a reuse run's cohort maps
/// to the saved-conversion FALLBACK (`None` for the whole cohort
/// cross-check), never to a method failure. Every other `BundleError` still
/// fails the method.
fn is_cohort_cannot_fit(e: &bundle::BundleError) -> bool {
    matches!(
        e,
        bundle::BundleError::NoLearnableOutcome { .. }
            | bundle::BundleError::NoTrainingPatient { .. }
    )
}

/// Every bundle a train-mode call builds, built without running anything —
/// [`method_bundles`], then (when the conversion band needs scores) the
/// cross-fit folds' bundles for a fitted method or the cohort test bundle
/// otherwise, through the same helpers `execute_train` calls. `Ok` means the
/// call cannot be refused with a `BUNDLE_*` code on these inputs; the method
/// itself can still fail when it runs. `endpoint` is the run's endpoint —
/// the one input [`run_task`] needs — so the cross-check stratifies on the
/// SAME displayed outcome the executor will (the preflight and the execution
/// cannot disagree, fix 1).
pub(crate) fn train_bundle_preflight(
    train: &CanonicalBundle,
    predict: Option<&CanonicalBundle>,
    facts: &Method,
    endpoint: super::types::TxrEndpoint,
    settings: &bundle::BundleSettings,
    min_draws: u32,
) -> Result<(), bundle::BundleError> {
    // The train-path half of the required-covariates rule, before any bundle
    // is built: a method that REQUIRES the inputs with the run's Extra inputs
    // switch off is refused `BUNDLE_COVARIATES_OFF` (the settings the train
    // executor derives — [`train_call_bundle_settings`] — carry the per-method
    // flag, and for a `required` method it IS the run's switch). Only this
    // method; `none`/`optional` keep the silent no-covariates path. The
    // shared [`method_bundles`] does NOT refuse: the data-carrying reuse
    // run's cohort refit calls it with the run-wide settings and keeps
    // today's behaviour.
    if facts.covariates
        == crate::modules::method_catalogue::types::CovariateMode::Required
        && !settings.covariates
    {
        return Err(bundle::BundleError::CovariatesSwitchedOff);
    }
    let bundles = method_bundles(train, predict, facts, settings, min_draws)?;
    let needs = needs_list(facts, &bundles.train.outcomes, settings);
    let outcome_spec = run_task(facts, endpoint, settings.look_ahead_day);
    // The small-cohort refusal is part of the bundle stage for EVERY method
    // the cross-check concerns ([`needs_crosscheck`]): a `fitted` method
    // (also when `needs` is empty — it returns its own probability and would
    // otherwise run no folds at all), AND a fixed-rule method with a
    // conversion need (its shown chances are cross-checked too, so a
    // conversion fitted on a few patients is refused before any call).
    // [`cohort_folds`] checks and returns the folds in one pass, so the
    // per-fold loop below shares the checked construction ([`execute_train`]
    // does the same).
    let folds = if needs_crosscheck(facts, &needs) {
        Some(cohort_folds(
            &bundles.train,
            &needs,
            &outcome_spec,
            settings,
        )?)
    } else {
        None
    };
    // Kind D (no cross-check at all) is done; every method the cross-check
    // concerns keeps going — INCLUDING kind B (fitted, no needs): the
    // executor runs the SAME per-fold calls for a native learner, so the
    // preflight must check the fold bundles for it too, or a fold-level
    // bundle error would hit the executor between calls but never the pick
    // (F3).
    if needs.is_empty() && !facts.fitted {
        return Ok(());
    }
    // The bundles the executor itself builds, in its own branch: the
    // per-fold bundles for a `fitted` method (kinds A and B — the
    // cross-check's calls) and the one cohort test bundle for a fixed-rule
    // method with a conversion need (kind C). The two paths MUST mirror
    // [`execute_train`]'s, so preflight and executor agree.
    if let Some(folds) = folds {
        if facts.fitted {
            for k in 0..super::predictions::CROSS_FIT_FOLDS {
                crossfit_fold_bundles(
                    train,
                    &bundles.train.patient_ids,
                    &folds,
                    k,
                    settings,
                    min_draws,
                    &bundles.selection,
                )?;
            }
        } else {
            cohort_test_bundle(train, settings, min_draws, &bundles.selection)?;
        }
    }
    Ok(())
}

/// Whether the method's SHOWN numbers need the cross-check (the user's
/// decision, brief 3): every learning method (`facts.fitted` — it learned
/// from the cohort, so a shown chance that included its own training is
/// optimistic), and every method whose displayed column needs a conversion
/// at all (`!needs.is_empty()` — a fixed-rule method with a conversion band;
/// a conversion fitted on a few patients is not honest either). A fixed-rule
/// method that returns its own probability (no needs) is never refused.
fn needs_crosscheck(facts: &Method, needs: &[(String, Option<f64>)]) -> bool {
    facts.fitted || !needs.is_empty()
}

/// The `needs` list (engine.cpp): every learned (outcome, horizon) the method
/// does not declare a native probability for — the conversion band's inputs.
fn needs_list(
    facts: &Method,
    outcomes: &[String],
    settings: &bundle::BundleSettings,
) -> Vec<(String, Option<f64>)> {
    let mut needs = Vec::new();
    for o in outcomes {
        let h = if super::predictions::is_survival(o) {
            Some(settings.look_ahead_day)
        } else {
            None
        };
        if !super::predictions::own_probability(&facts.own_outputs, o, h) {
            needs.push((o.clone(), h));
        }
    }
    needs
}

/// Write one call's `/input`: `params.json` + the side's files (`train/` from
/// the train bundle, `test/` from the test bundle). The combined call gets
/// both.
fn write_call_input(
    dir: &Path,
    train: Option<&bundle::TrainBundle>,
    test: Option<&bundle::TestBundle>,
) -> std::io::Result<()> {
    let params = train
        .map(|t| t.params.clone())
        .unwrap_or_else(|| serde_json::json!({}));
    write_call_input_with_params(dir, &params, train, test)
}

fn write_call_input_with_params(
    dir: &Path,
    params: &serde_json::Value,
    train: Option<&bundle::TrainBundle>,
    test: Option<&bundle::TestBundle>,
) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::write(
        dir.join("params.json"),
        serde_json::to_vec_pretty(params).unwrap_or_default(),
    )?;
    // One call's `/input` is the previous call's dir (the sandbox binds the
    // WHOLE bundle dir at `/input`): a side the current call does not write
    // must not survive from an earlier call — a reuse predict never sees
    // `train/`, a fit never sees `test/` (engine.cpp's per-call input shape;
    // the recorded bundle is written after the calls with both sides).
    let clear = |sub: &str| -> std::io::Result<()> {
        let p = dir.join(sub);
        if p.exists() {
            std::fs::remove_dir_all(p)?;
        }
        Ok(())
    };
    if let Some(t) = train {
        let tdir = dir.join("train");
        std::fs::create_dir_all(&tdir)?;
        for f in &t.files {
            std::fs::write(tdir.join(f.name), &f.csv)?;
        }
    } else {
        clear("train")?;
    }
    if let Some(t) = test {
        let tdir = dir.join("test");
        std::fs::create_dir_all(&tdir)?;
        for f in &t.files {
            std::fs::write(tdir.join(f.name), &f.csv)?;
        }
    } else {
        clear("test")?;
    }
    Ok(())
}

/// The recorded bundle (`bundles/<method_id>/`): params + `train/` + `test/`
/// — the run's contract state (TEST-EE-18; a rerun reproduces it).
fn write_recorded_bundle(
    dir: &Path,
    train: &bundle::TrainBundle,
    test: &bundle::TestBundle,
) -> std::io::Result<()> {
    write_call_input(dir, Some(train), Some(test))
}

/// The params.json value of a reuse call (train mode's calls carry the train
/// bundle's own params — `make_params`' single shape).
fn params_value(
    settings: &bundle::BundleSettings,
    outcomes: &[String],
    markers: &[String],
) -> serde_json::Value {
    serde_json::json!({
        "landmark_day": settings.decision_day,
        "horizons": [settings.look_ahead_day],
        "outcomes": outcomes,
        "markers": markers,
        "baseline_max_day": settings.baseline_max_day,
        "covariates": settings.covariates,
        "method_params": {},
        "seed": settings.seed,
        "threads": settings.threads,
    })
}

/// Record a finished method's own results (`output/<method_id>/native.csv`).
/// The chance column is the run's result, so a failed write never fails the
/// method: it is logged, and the results screens say the method's own results
/// were not recorded (the same reading a run from before the file had).
fn record_native_column(
    run_dir: &Path,
    method_id: &str,
    native: &super::predictions::NativeColumn,
) {
    if let Err(e) = super::predictions::write_native_column(run_dir, method_id, native) {
        tracing::warn!(
            method_id = %method_id,
            error = %e,
            "execution engine: the method's own results could not be recorded"
        );
    }
}

/// The engine's reason for an I/O failure of the bundle/staging writes.
fn io_failure(e: &std::io::Error) -> TxrRunReason {
    TxrRunReason::from_engine(
        EngineReasonCode::PredictionInvalid,
        format!("bundle staging failed: {e}"),
    )
}

/// The score map of one outcome: the calls' per-patient risk of the outcome's
/// `risk_col` (the package's `take_scores`), unioned across the cross-fit
/// folds (a later fold's score wins — the map is the union of the out-of-fold
/// risks).
fn score_map_for(
    tables: &[bundle::CsvTable],
    spec: &super::predictions::PredictionSpec<'_>,
    outcome: &str,
) -> std::collections::BTreeMap<String, Option<f64>> {
    let mut map = std::collections::BTreeMap::new();
    for table in tables {
        let ids: Vec<String> = table
            .col("patient_id")
            .map(|c| c.to_vec())
            .unwrap_or_default();
        let risks = super::predictions::outcome_risks(spec, table, &ids, outcome);
        for (id, r) in ids.iter().zip(risks) {
            if r.is_some() || !map.contains_key(id) {
                map.insert(id.clone(), r);
            }
        }
    }
    map
}

/// The own-data AUC (Mann–Whitney with half-counted ties) of the method's
/// SHOWN score vs the training outcome: `scores` is the per-patient
/// cross-checked score of the run (per patient: the out-of-fold risk — or
/// the out-of-fold native probability when the method gave no risk — else
/// the full-fit value for a patient outside the training cohort), against the
/// horizon label (event by h = 1; follow-up beyond h = 0; censored before h =
/// dropped) for survival, the plain label for response. Null when no scores
/// or no usable pair (GAP-C's "null when the outcome/the data does not allow
/// it"; the `< 2 pairs -> None` rule).
fn own_auc(
    scores: &std::collections::BTreeMap<String, Option<f64>>,
    train_bundle: &bundle::TrainBundle,
    outcome: &str,
    horizon: Option<f64>,
) -> Option<f64> {
    if scores.is_empty() {
        return None;
    }
    let outcomes_csv = train_bundle
        .files
        .iter()
        .find(|f| f.name == "outcomes.csv")
        .map(|f| f.csv.clone())?;
    let table = bundle::parse_csv(&outcomes_csv).ok()?;
    let labels = super::predictions::training_labels(&table);
    let mut pairs: Vec<(f64, f64)> = Vec::new();
    for lbl in &labels {
        let Some(risk) = scores.get(&lbl.patient_id).copied().flatten() else {
            continue;
        };
        let (time, event) = match outcome {
            "progression" => (lbl.pfs_time, lbl.pfs_event),
            "death" => (lbl.os_time, lbl.os_event),
            _ => (None, None),
        };
        let label = if outcome == super::predictions::RESPONSE_OUTCOME {
            lbl.no_response?
        } else {
            let (Some(t), Some(e)) = (time, event) else {
                continue;
            };
            if t <= horizon? {
                if e == 1.0 {
                    1.0
                } else {
                    continue; // censored before the horizon
                }
            } else {
                0.0
            }
        };
        pairs.push((risk, label));
    }
    if pairs.len() < 2 {
        return None;
    }
    let mut wins = 0.0;
    let mut ties = 0.0;
    let mut cmps = 0.0;
    for i in 0..pairs.len() {
        for j in 0..pairs.len() {
            if i == j || pairs[i].1 == pairs[j].1 {
                continue;
            }
            let (a, b) = (pairs[i].0, pairs[j].0);
            let hi = if pairs[i].1 > pairs[j].1 {
                a > b
            } else {
                a < b
            };
            cmps += 1.0;
            if hi {
                wins += 1.0;
            } else if a == b {
                ties += 1.0;
            }
        }
    }
    if cmps == 0.0 {
        return None;
    }
    Some((wins + ties * 0.5) / cmps)
}

/// The recursive byte size of a tree (the produced model's `size_bytes`).
fn dir_size(dir: &Path) -> u64 {
    let mut total = 0u64;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            total += dir_size(&p);
        } else if let Ok(md) = entry.metadata() {
            total += md.len();
        }
    }
    total
}

/// The cross-fit fold split (engine.cpp): `rest` = the cohort minus fold k,
/// `fold` = the cohort of fold k — canonical subsets (values too, so each
/// bundle counts the method's own draws per subset).
fn split_folds(
    train: &CanonicalBundle,
    cohort_ids: &[String],
    folds: &[usize],
    k: usize,
) -> (CanonicalBundle, CanonicalBundle) {
    use std::collections::HashSet;
    let rest: HashSet<&str> = cohort_ids
        .iter()
        .zip(folds)
        .filter(|(_, f)| **f != k)
        .map(|(id, _)| id.as_str())
        .collect();
    let fold: HashSet<&str> = cohort_ids
        .iter()
        .zip(folds)
        .filter(|(_, f)| **f == k)
        .map(|(id, _)| id.as_str())
        .collect();
    (
        subset_canonical(train, &rest),
        subset_canonical(train, &fold),
    )
}

fn subset_canonical(
    bundle: &CanonicalBundle,
    keep: &std::collections::HashSet<&str>,
) -> CanonicalBundle {
    CanonicalBundle {
        patients: bundle
            .patients
            .iter()
            .filter(|p| keep.contains(p.patient_id.as_str()))
            .cloned()
            .collect(),
        values: bundle
            .values
            .iter()
            .filter(|v| keep.contains(v.patient_id.as_str()))
            .cloned()
            .collect(),
        features: bundle.features.clone(),
    }
}

/// One queued method's stop/skip channels.
#[derive(Clone)]
struct MethodControl {
    stop: Arc<watch::Sender<bool>>,
    skip: Arc<watch::Sender<bool>>,
}

/// One artifact's env-progress claim (bug-download-messages 4, audit round):
/// the owning method id + the set of plans that polled the artifact and are
/// therefore still "watching" it (the owner is one of them). The claim is
/// dropped only when the last watcher's env phase ends.
struct EnvProgressClaim {
    owner: String,
    watchers: std::collections::HashSet<String>,
}

impl MethodControl {
    fn new() -> Self {
        Self {
            stop: Arc::new(watch::channel(false).0),
            skip: Arc::new(watch::channel(false).0),
        }
    }
}

/// The run's drive state — the detached loop's handle AND the stop/skip/
/// at-a-time control (ITEM-9/10's routes reach it through [`drive_for`]).
pub struct RunDrive {
    pool: sqlx::SqlitePool,
    runtime: Arc<RunRuntime>,
    /// The method list the run took at its start (its plans, facts and
    /// images all come from it; a newer list never mixes into a running run).
    list: Arc<MethodList>,
    repo: TxrRepository,
    env: Arc<dyn EnvProvider>,
    executor: Arc<dyn MethodExecutor>,
    owner: Uuid,
    run_id: Uuid,
    config: RunConfig,
    cpus: u32,
    memory_total_bytes: Option<u64>,
    dir: PathBuf,
    lanes: Arc<LaneGate>,
    /// The run-level stop (the runtime's registered channel — the stop route
    /// signals the SAME sender via `RunRuntime::signal_cancel`).
    run_stop: watch::Receiver<bool>,
    /// Per-method control channels (created at plan time, so a stop racing
    /// the spawn is never lost — the run-stop registration precedent).
    methods: Mutex<std::collections::HashMap<String, MethodControl>>,
    /// The admitted `jobs` row ids (the executing methods' cancel targets).
    job_ids: Mutex<std::collections::HashMap<String, Uuid>>,
    /// The global-cap bump guard (DEC-6).
    cap_guard: Mutex<Option<GlobalCapGuard>>,
    /// The one-line-per-env ownership (bug-download-messages 4, audit
    /// round): keyed on (env_id, digest) — the artifact, not the env id alone
    /// — because the SHARED BASE id (`base-r`/`base-py`) is shared by
    /// DIFFERENT methods, and two saved models of one method at two layer
    /// versions are different downloads. The owning method's plan holds the
    /// artifact's progress frames; every other plan that polled the artifact
    /// shows the waiting sentence and reads no bytes (the shared counter is
    /// never read by two rows). The claim is the SET of plans that polled:
    /// ownership is released only when the last poller of the artifact leaves
    /// its env phase, so a departing owner can never hand the counter to a
    /// plan that has been waiting (deterministic — no race on who owns).
    env_progress_owner: Mutex<
        std::collections::HashMap<(String, String), EnvProgressClaim>,
    >,
    /// The run's ONE marker plan (single-marker-choice round 1a): computed at
    /// run start for learn runs, passed to every method's context (the
    /// no-list methods' marker sets + the records).
    marker_plan: Option<super::marker_rank::MarkerPlan>,
}

impl RunDrive {
    fn method_control(&self, method_id: &str) -> MethodControl {
        let mut map = self.methods.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(method_id.to_string())
            .or_insert_with(MethodControl::new)
            .clone()
    }

    /// Stop the whole run (PROV-EE-6's stop-all): the run-level signal + every
    /// queued method's flag. An executing method is also signalled through its
    /// admitted `jobs` row's cancel channel.
    pub fn signal_stop_all(&self) {
        self.runtime.signal_cancel(self.run_id);
        let map = self.methods.lock().unwrap_or_else(|e| e.into_inner());
        for ctl in map.values() {
            let _ = ctl.stop.send(true);
        }
        let ids: Vec<Uuid> = self
            .job_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .copied()
            .collect();
        for job in ids {
            crate::modules::jobs::runtime::runtime().signal_cancel(job);
        }
    }

    /// Stop one method: waiting/downloading → its stop flag; executing → the
    /// admitted job's cancel. Returns whether the method is known to this
    /// drive (the route's 404/409 answer comes from the row state).
    pub fn signal_stop_method(&self, method_id: &str) -> bool {
        let known = {
            let map = self.methods.lock().unwrap_or_else(|e| e.into_inner());
            map.get(method_id)
                .map(|c| c.stop.send(true).is_ok())
                .unwrap_or(false)
        };
        if let Some(job_id) = self.job_for(method_id) {
            crate::modules::jobs::runtime::runtime().signal_cancel(job_id);
        }
        known
    }

    /// Skip one method (waiting/downloading only — a method that is already
    /// executing is never skippable, 409 at the route).
    pub fn signal_skip_method(&self, method_id: &str) -> bool {
        let map = self.methods.lock().unwrap_or_else(|e| e.into_inner());
        map.get(method_id)
            .map(|c| c.skip.send(true).is_ok())
            .unwrap_or(false)
    }

    /// Mid-run lane change (CONS-UI-RUN-11): the new admission count applies
    /// from the next method; a running method is never interrupted.
    pub fn set_at_a_time(&self, n: u32) {
        self.lanes
            .set_lanes(n.max(TxrLimits::AT_A_TIME_MIN) as usize);
    }

    /// The run's current lane count.
    pub fn at_a_time(&self) -> usize {
        self.lanes.lanes()
    }

    pub fn run_id(&self) -> Uuid {
        self.run_id
    }

    pub fn cpus(&self) -> u32 {
        self.cpus
    }

    pub fn memory_total_bytes(&self) -> Option<u64> {
        self.memory_total_bytes
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The `jobs` row this drive admitted for `method_id` (the stop route's
    /// signal target; `None` before admission / after close).
    pub fn job_for(&self, method_id: &str) -> Option<Uuid> {
        self.job_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(method_id)
            .copied()
    }

    fn record_job(&self, method_id: &str, job_id: Uuid) {
        self.job_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(method_id.to_string(), job_id);
    }

    /// Claim the one-line-per-env ownership of `(env_id, digest)` for
    /// `method_id` (bug-download-messages 4, audit round): the FIRST plan of
    /// this run that polls the artifact in its env phase owns its progress;
    /// `true` when the caller is the owner (or just claimed it), `false`
    /// when another plan owns it (the caller shows the waiting sentence,
    /// never the shared counter). Idempotent per plan: every poll repeats
    /// the claim, and a plan that is already watching is never added twice
    /// (the watcher set is what makes release order-independent — a departing
    /// owner never hands the counter to a waiting plan).
    fn claim_env_progress(&self, env_id: &str, digest: &str, method_id: &str) -> bool {
        let mut owners = self
            .env_progress_owner
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        use std::collections::hash_map::Entry;
        match owners.entry((env_id.to_string(), digest.to_string())) {
            Entry::Vacant(v) => {
                let mut watchers = std::collections::HashSet::new();
                watchers.insert(method_id.to_string());
                v.insert(EnvProgressClaim {
                    owner: method_id.to_string(),
                    watchers,
                });
                true
            }
            Entry::Occupied(mut o) => {
                let claim = o.get_mut();
                if !claim.watchers.insert(method_id.to_string()) {
                    // Already watching (an idempotent re-poll): the owner's
                    // answer, or false for a plan that was watching before.
                    return claim.owner == method_id;
                }
                false
            }
        }
    }

    /// This plan's env phase ended: it stops watching `(env_id, digest)`.
    /// The claim survives while another plan still watches it — a waiting
    /// plan never becomes the owner mid-download (deterministic), and the
    /// artifact's next attempt in this run is claimed fresh once the last
    /// watcher is gone.
    fn release_env_progress(&self, env_id: &str, digest: &str, method_id: &str) {
        let mut owners = self
            .env_progress_owner
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let key = (env_id.to_string(), digest.to_string());
        if let Some(claim) = owners.get_mut(&key) {
            claim.watchers.remove(method_id);
            if claim.watchers.is_empty() {
                owners.remove(&key);
            }
        }
    }

    /// One state-machine step: patch the row, broadcast its `method` frame and
    /// refresh the run's counts JSON (the F header reads the stored JSON — one
    /// aggregate query per transition, the SAME statement the read path uses).
    async fn patch(
        &self,
        method_id: &str,
        patch: MethodPatch,
    ) -> Result<super::repository::MethodRow, AppError> {
        let row = self
            .repo
            .patch_method(self.run_id, method_id, &patch)
            .await?;
        self.runtime.broadcast(
            self.run_id,
            super::types::TxrRunEvent::Method(method_frame(&row)).into(),
        );
        self.refresh_counts().await;
        Ok(row)
    }

    async fn refresh_counts(&self) {
        match self.repo.method_counts(self.run_id).await {
            Ok(counts) => {
                if let Err(e) = self.repo.update_run_counts(self.run_id, &counts).await {
                    tracing::warn!(run_id = %self.run_id, error = %e, "execution engine: counts refresh failed");
                }
            }
            Err(e) => {
                tracing::warn!(run_id = %self.run_id, error = %e, "execution engine: counts query failed")
            }
        }
    }

    async fn append_log(&self, method_id: Option<&str>, content: &str) {
        self.append_log_as(method_id, TxrLogStream::Engine, content)
            .await
    }

    /// The stream-typed append (the wrapper's stdout/stderr lines from
    /// ITEM-9's sink; engine lines are the [`TxrLogStream::Engine`] default
    /// above). One line per broadcast frame — the pane's "All methods" view
    /// and "Copy the log" both read `txr_run_logs`.
    async fn append_log_as(&self, method_id: Option<&str>, stream: TxrLogStream, content: &str) {
        if let Err(e) = self
            .repo
            .append_log(self.run_id, method_id, stream, content)
            .await
        {
            tracing::warn!(run_id = %self.run_id, error = %e, "execution engine: log append failed");
            return;
        }
        let line = super::types::TxrRunLogLine {
            seq: 0,
            method_id: method_id.map(|s| s.to_string()),
            stream,
            content: content.to_string(),
            created_at: Utc::now(),
        };
        self.runtime
            .broadcast(self.run_id, super::types::TxrRunEvent::Log(line).into());
    }

    async fn broadcast_status(&self, status: TxrRunStatus) {
        let event = super::types::TxrRunEvent::Status(super::types::TxrRunStatusFrame {
            status: status.as_str().to_string(),
        });
        self.runtime.broadcast(self.run_id, event.into());
    }

    async fn broadcast_progress(
        &self,
        method_id: &str,
        phase: Option<TxrPhase>,
        pct: Option<f64>,
        message: Option<String>,
    ) {
        let frame = super::types::TxrRunProgressFrame {
            method_id: method_id.to_string(),
            phase: phase.map(|p| p.as_str().to_string()),
            pct,
            message,
        };
        self.runtime.broadcast(
            self.run_id,
            super::types::TxrRunEvent::Progress(frame).into(),
        );
    }
}

fn method_frame(row: &super::repository::MethodRow) -> super::types::TxrRunMethodFrame {
    super::types::TxrRunMethodFrame {
        method_id: row.method_id.clone(),
        state: row.state.clone(),
        reason_code: row.reason_code.clone(),
        phase: row.phase.clone(),
        bytes_downloaded: row.bytes_downloaded.max(0) as u64,
        bytes_total: row.bytes_total.map(|v| v.max(0) as u64),
        elapsed_secs: row.elapsed_secs.map(|v| v.max(0) as u64),
    }
}

static DRIVES: LazyLock<Mutex<std::collections::HashMap<Uuid, Weak<RunDrive>>>> =
    LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

/// The live drive for `run_id`, if its loop is still running (a finished run
/// is deregistered — the routes then answer from the DB).
pub fn drive_for(run_id: Uuid) -> Option<Arc<RunDrive>> {
    let map = DRIVES.lock().unwrap_or_else(|e| e.into_inner());
    map.get(&run_id).and_then(Weak::upgrade)
}

fn register_drive(drive: &Arc<RunDrive>) {
    let mut map = DRIVES.lock().unwrap_or_else(|e| e.into_inner());
    map.retain(|_, w| w.strong_count() > 0);
    map.insert(drive.run_id, Arc::downgrade(drive));
}

fn unregister_drive(run_id: Uuid) {
    DRIVES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&run_id);
}

/// The other live drives' lane counts (the DEC-6 restore's guard: the last
/// drive restores `max(previous, these)` so a sibling analysis's bump is
/// never torn down).
fn other_live_lane_counts(run_id: Uuid) -> Vec<usize> {
    let map = DRIVES.lock().unwrap_or_else(|e| e.into_inner());
    map.iter()
        .filter(|(id, w)| **id != run_id && w.strong_count() > 0)
        .filter_map(|(_, w)| w.upgrade())
        .map(|d| d.at_a_time())
        .collect()
}

// ─────────────────────────────────────────────────────────────────────────────
// DEC-6's global-cap bump/restore
// ─────────────────────────────────────────────────────────────────────────────

/// One run's claim on the GLOBAL concurrency cap: a default
/// `max_concurrent_jobs` of 2 would silently cap the board's default 3 lanes,
/// so a run bumps the global cap to at least its own `at_a_time` at create and
/// restores the previous value when the LAST live drive of the process
/// terminates (a second analysis never oversubscribes; failures log but never
/// fail the run — a settings write is not a method).
struct GlobalCapGuard {
    previous: i32,
    bumped: i32,
}

impl GlobalCapGuard {
    async fn bump(
        pool: &sqlx::SqlitePool,
        owner: Uuid,
        at_a_time: u32,
    ) -> Result<Option<Self>, AppError> {
        let repo = crate::modules::jobs::settings::JobSettingsRepository::new(pool.clone());
        let row = repo.get().await?;
        let previous = row.max_concurrent_jobs;
        let wanted = (at_a_time as i32).max(previous);
        if wanted == previous {
            return Ok(None);
        }
        repo.update(
            &crate::modules::jobs::models::UpdateJobSettingsRequest {
                max_concurrent_jobs: Some(wanted),
                ..Default::default()
            },
            owner,
        )
        .await?;
        Ok(Some(Self {
            previous,
            bumped: wanted,
        }))
    }

    async fn restore(&self, pool: &sqlx::SqlitePool, owner: Uuid, run_id: Uuid) {
        // The restore never under-provisions a LIVE run: the target is
        // `max(previous, other live drives' lane counts)` — the last drive
        // of THIS process restores, a sibling analysis's bump is preserved.
        let others = other_live_lane_counts(run_id);
        let target = self
            .previous
            .max(others.iter().copied().max().unwrap_or(0) as i32);
        let repo = crate::modules::jobs::settings::JobSettingsRepository::new(pool.clone());
        match repo.get().await {
            Ok(row) if row.max_concurrent_jobs == self.bumped && target != self.bumped => {
                if let Err(e) = repo
                    .update(
                        &crate::modules::jobs::models::UpdateJobSettingsRequest {
                            max_concurrent_jobs: Some(target),
                            ..Default::default()
                        },
                        owner,
                    )
                    .await
                {
                    tracing::warn!(%run_id, error = %e, "execution engine: global cap restore failed");
                }
            }
            Ok(_) => {
                // Someone else moved the cap, or a sibling's bump is the
                // ceiling; leave it.
            }
            Err(e) => {
                tracing::warn!(%run_id, error = %e, "execution engine: global cap read for restore failed")
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Run dir + input snapshot (DEC-5/16)
// ─────────────────────────────────────────────────────────────────────────────

/// `<data_root>/analysis-<UTC yyyy-mm-dd-hhmm>-<id8>` — the board H folder
/// name (the id prefix is the run's uuid's first 8 hex chars).
pub fn run_dir_name(at: chrono::DateTime<Utc>, run_id: Uuid) -> String {
    format!(
        "analysis-{}-{}",
        at.format("%Y-%m-%d-%H%M"),
        &run_id.simple().to_string()[..8]
    )
}

/// The run tree root (`rootfs::data_root()` — the K screen reopens a run after
/// an app restart, so the path is fully deterministic).
pub fn run_dir_root() -> PathBuf {
    rootfs::data_root()
}

/// Copy an uploaded `ParsedTable` back to CSV bytes (the raw-file copy of
/// DEC-16's `input/` — the cells are the parse's own, so the copy is the
/// uploaded file modulo line endings; the module's ONE codec is `bundle.rs`'s
/// cell writer).
pub(crate) fn table_csv(table: &ParsedTable) -> String {
    let mut out = String::new();
    for (i, col) in table.columns.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&crate::modules::execution_engine::bundle::csv_cell(col));
    }
    out.push('\n');
    for row in &table.rows {
        for (i, cell) in row.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            if let Some(s) = cell {
                out.push_str(&crate::modules::execution_engine::bundle::csv_cell(s));
            }
        }
        out.push('\n');
    }
    out
}

/// Write the run's `input/` snapshot: the raw uploaded copies (when
/// `keep_copies`, board K's promise) + the canonical CSVs (the validated rows
/// the engine ran on — always written: the per-method bundle inputs derive
/// from them and the run dir is the only durable record; DEC-16's mechanics,
/// history-store owns the deletion policy).
fn write_input_snapshot(
    dir: &Path,
    req: &super::types::TxrRunInput,
    canonical: &CanonicalBundle,
) -> Result<(), AppError> {
    let input = dir.join("input");
    std::fs::create_dir_all(&input).map_err(io_app("create input dir", input.clone()))?;
    if req.keep_copies {
        let mut copies: Vec<(String, &ParsedTable)> = Vec::new();
        if let Some(p) = req.patients.as_ref() {
            copies.push((file_stem(&p.source.name, "patients"), p));
        }
        copies.push(("measurements".to_string(), &req.measurements));
        if let Some(p) = req.predict_measurements.as_ref() {
            copies.push(("predict-measurements".to_string(), p));
        }
        for (stem, table) in copies {
            let path = input.join(format!("{stem}.csv"));
            std::fs::write(&path, table_csv(table))
                .map_err(io_app("write uploaded copy", path.clone()))?;
        }
    }
    write_canonical_csv(&input, canonical)?;
    Ok(())
}

/// The rerun record beside the run (`input/run-input.json` — DEC-16's
/// "copies kept so it can be repeated"): the create request verbatim +
/// `rerun_of`, so `rerun_run` clones without re-parsing (the record's input
/// IS the parsed snapshot the same validator accepted).
fn write_run_input_record(
    dir: &Path,
    req: &CreateRunRequest,
    rerun_of: Option<Uuid>,
) -> Result<(), AppError> {
    let record = super::types::RunInputRecord {
        mode: req.mode,
        input: req.input.clone(),
        config: req.config.clone(),
        method_ids: req.method_ids.clone(),
        model_ids: req.model_ids.clone(),
        rerun_of,
    };
    let bytes = serde_json::to_vec_pretty(&record)
        .map_err(|e| AppError::internal_error(format!("run input record serialize: {e}")))?;
    let path = dir.join("input").join("run-input.json");
    std::fs::write(&path, bytes).map_err(io_app("write run-input record", path.clone()))
}

/// The run's marker-choice record (`<run dir>/input/marker_choice.json`,
/// beside the other run-level files — single-marker-choice round 1a): the ONE
/// ranking (or its reason) + the person's choice + what each no-list method
/// was given. Written ONLY for learn runs whose selection has at least one
/// no-list method; absent for reuse runs, runs without one, and runs that
/// never started.
fn write_marker_choice(
    dir: &Path,
    req: &CreateRunRequest,
    list: &MethodList,
    prepared: &PreparedRun,
    plan: Option<&super::marker_rank::MarkerPlan>,
) -> Result<(), AppError> {
    if req.mode != super::types::TxrRunMode::Train {
        return Ok(());
    }
    let Some(plan) = plan else {
        return Ok(());
    };
    let mut methods: std::collections::BTreeMap<String, Vec<String>> = std::collections::BTreeMap::new();
    // marker-choice-leave-out: `LeaveOut` refuses ONLY the methods the
    // step-3 question names (a no-list single/multi taking fewer markers
    // than the file has — `in_marker_question`); every other no-list method
    // is planned exactly as under `Ranked`.
    // The file's main-marker count comes from the canonical learn side ONLY
    // (a train run always carries it — `prepare_run_with`'s expect): the
    // old `prepared.markers` fallback counted the validator's resolved
    // marker columns, which include `__detected`/`__lod` companions — an
    // in-question test that must never inflate the file's count (audit fix).
    let n_file_mains = super::marker_rank::main_marker_count(
        prepared
            .train
            .as_ref()
            .expect("a train run always carries the learn side"),
    );
    for p in &prepared.plans {
        let Some(m) = list.method(&p.method_id) else {
            continue;
        };
        if !super::marker_rank::is_no_list(m.markers.kind, m.required_markers.as_ref()) {
            continue;
        }
        // The method's markers under the plan; a question-named method gets
        // none (left out), every other no-list method the ranked slice — the
        // record's markers match the run engine's `method_marker_set`.
        let markers =
            if plan.choice == super::marker_rank::SingleMarkerChoice::LeaveOut
                && super::marker_rank::in_marker_question(
                    m.markers.kind,
                    m.markers.count,
                    n_file_mains,
                )
            {
                Vec::new()
            } else {
                super::marker_rank::markers_for(m.markers.kind, m.markers.count, plan)
            };
        methods.insert(p.method_id.clone(), markers);
    }
    if methods.is_empty() {
        return Ok(());
    }
    let (ranking_patients, ranking, offered, top, error) = match &plan.result {
        Ok(r) => (
            r.ranking_patients,
            r.ranking.clone(),
            r.offered.clone(),
            r.top.clone(),
            None,
        ),
        Err(e) => {
            let n = match e {
                super::marker_rank::RankingError::TooFew { n } => *n,
                _ => 0,
            };
            (n, Vec::new(), Vec::new(), Vec::new(), Some(e.code().to_string()))
        }
    };
    let record = super::marker_rank::MarkerChoiceRecord {
        rule: plan.choice.rule().to_string(),
        endpoint: plan.endpoint,
        decision_day: plan.decision_day,
        baseline_max_day: plan.baseline_max_day,
        ranking_patients,
        ranking,
        offered,
        top,
        error,
        methods,
        source: super::marker_rank::source_facts(),
    };
    let bytes = serde_json::to_vec_pretty(&record)
        .map_err(|e| AppError::internal_error(format!("marker choice record serialize: {e}")))?;
    let path = dir.join("input").join("marker_choice.json");
    std::fs::write(&path, bytes).map_err(io_app("write marker choice record", path.clone()))
}

fn file_stem(name: &str, fallback: &str) -> String {
    let stem = Path::new(name)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let cleaned: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        fallback.to_string()
    } else {
        cleaned
    }
}

/// The canonical CSVs: `patients.csv`, `values.csv`, `features.csv` (the
/// validated snapshot — the engine's own record of what the run rows mean).
fn write_canonical_csv(input: &Path, bundle: &CanonicalBundle) -> Result<(), AppError> {
    let cell = crate::modules::execution_engine::bundle::csv_cell;
    let mut patients =
        String::from("patient_id,pfs_days,pfs_event,os_days,os_event,responder,response_day\n");
    for p in &bundle.patients {
        let row = vec![
            cell(&p.patient_id),
            num(p.pfs_days),
            i64(p.pfs_event),
            num(p.os_days),
            i64(p.os_event),
            i64(p.responder),
            num(p.response_day),
        ];
        patients.push_str(&row.join(","));
        patients.push('\n');
    }
    let path = input.join("patients.csv");
    std::fs::write(&path, patients)
        .map_err(io_app("write canonical patients.csv", path.clone()))?;

    let mut values = String::from("patient_id,day,feature,value,unit\n");
    for v in &bundle.values {
        let row = vec![
            cell(&v.patient_id),
            num(Some(v.day)),
            cell(&v.feature),
            num(v.value),
            v.unit.as_deref().map(cell).unwrap_or_default(),
        ];
        values.push_str(&row.join(","));
        values.push('\n');
    }
    let path = input.join("values.csv");
    std::fs::write(&path, values).map_err(io_app("write canonical values.csv", path.clone()))?;

    let mut features = String::from("feature,unit,marker_id,is_detection_companion\n");
    for f in &bundle.features {
        let row = vec![
            cell(&f.feature),
            f.unit.as_deref().map(cell).unwrap_or_default(),
            f.marker_id.as_deref().map(cell).unwrap_or_default(),
            if f.is_detection_companion {
                "1".to_string()
            } else {
                "0".to_string()
            },
        ];
        features.push_str(&row.join(","));
        features.push('\n');
    }
    let path = input.join("features.csv");
    std::fs::write(&path, features)
        .map_err(io_app("write canonical features.csv", path.clone()))?;
    Ok(())
}

fn num(v: Option<f64>) -> String {
    v.map(|x| x.to_string()).unwrap_or_default()
}

fn i64(v: Option<i64>) -> String {
    v.map(|x| x.to_string()).unwrap_or_default()
}

fn io_app(what: &'static str, path: PathBuf) -> impl FnOnce(std::io::Error) -> AppError {
    move |e| AppError::internal_error(format!("{what} {}: {e}", path.display()))
}

// ─────────────────────────────────────────────────────────────────────────────
// start_run — validate → canonicalize → persist → snapshot → classify → spawn
// ─────────────────────────────────────────────────────────────────────────────

/// The 400 mapping of the create-request validation (ITEM-10's route surfaces
/// the same refusal).
pub fn request_error_to_app(err: TxrRequestError) -> AppError {
    AppError::new(
        axum::http::StatusCode::BAD_REQUEST,
        err.code.code(),
        err.to_string(),
    )
}

/// Create + drive a run (PROV-EE-2). ITEM-10's route seam.
pub async fn start_run(
    pool: sqlx::SqlitePool,
    runtime: Arc<RunRuntime>,
    env: Arc<dyn EnvProvider>,
    executor: Arc<dyn MethodExecutor>,
    owner: Uuid,
    req: CreateRunRequest,
) -> Result<TxrRunSummary, AppError> {
    // A short check for a newer method list first (a failure keeps the list in use),
    // then the run's ONE snapshot.
    crate::modules::method_list::runtime::check_before_run().await;
    let list = crate::modules::method_list::current();
    start_run_inner(pool, runtime, env, executor, owner, req, None, list).await
}

/// `POST /api/txr/runs/{id}/rerun` (ITEM-10's route seam; PROV-EE-6): clone a
/// run from its PERSISTED record (`<run_dir>/input/run-input.json` — the
/// create-time request verbatim; the K board's "Run again with the same
/// settings"). 404 `RUN_NOT_FOUND` on an unknown id; 400
/// `RUN_INPUT_RECORD_MISSING` when the run dir holds no record (an engine
/// before ITEM-9, or pruned files). The new run's own record carries
/// `rerun_of = <source id>`.
pub async fn rerun_run(
    pool: sqlx::SqlitePool,
    runtime: Arc<RunRuntime>,
    env: Arc<dyn EnvProvider>,
    executor: Arc<dyn MethodExecutor>,
    owner: Uuid,
    run_id: Uuid,
) -> Result<TxrRunSummary, AppError> {
    let repo = TxrRepository::new(pool.clone());
    let source = repo.get_run(run_id).await?.ok_or_else(|| {
        AppError::new(
            axum::http::StatusCode::NOT_FOUND,
            "RUN_NOT_FOUND",
            format!("no run {run_id}"),
        )
    })?;
    let record_path = Path::new(&source.dir).join("input").join("run-input.json");
    let bytes = std::fs::read(&record_path).map_err(|e| {
        AppError::new(
            axum::http::StatusCode::BAD_REQUEST,
            "RUN_INPUT_RECORD_MISSING",
            format!("run {run_id} input record missing: {e}"),
        )
    })?;
    let record: super::types::RunInputRecord = serde_json::from_slice(&bytes).map_err(|e| {
        AppError::new(
            axum::http::StatusCode::BAD_REQUEST,
            "RUN_INPUT_RECORD_MISSING",
            format!("run {run_id} input record unreadable: {e}"),
        )
    })?;
    start_run_inner(
        pool,
        runtime,
        env,
        executor,
        owner,
        CreateRunRequest {
            mode: record.mode,
            input: record.input,
            config: record.config,
            method_ids: record.method_ids,
            model_ids: record.model_ids,
            method_list_sequence: None,
        },
        Some(run_id),
        {
            crate::modules::method_list::runtime::check_before_run().await;
            crate::modules::method_list::current()
        },
    )
    .await
}

/// Delete a run dir (PLAN ITEM-9's prune path; ITEM-10's `DELETE
/// ?delete_files=true` tail — the row cascade is the repository's, the FILES
/// are this): best-effort removal, a missing dir is success (the run's files
/// were already pruned / never written), and an error is returned for the
/// caller to surface (a delete that silently keeps a folder would violate
/// the K board's "copies are not kept").
pub fn prune_run_dir(dir: &Path) -> Result<(), AppError> {
    match std::fs::remove_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io_app("prune run dir", dir.to_path_buf())(e)),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// The control surface (ITEM-10's route seams — PROV-EE-6): every stop/skip/
// lane change resolves the LIVE drive first (the drive owns its method tasks
// and cancel channels — INV-2's "stop/skip" machine), then falls back to a
// DB transition for a run whose drive is not in THIS process (a boot-
// reconcile leftover, or the create-race window between the runtime
// registration and the drive registration). The fallback is the SAME typing
// the drive applies, so a consumer cannot observe one heading from the drive
// and another from the fallback.
// ─────────────────────────────────────────────────────────────────────────────

fn run_not_found(run_id: Uuid) -> AppError {
    AppError::new(
        axum::http::StatusCode::NOT_FOUND,
        "RUN_NOT_FOUND",
        format!("no run {run_id}"),
    )
}

fn method_not_found(run_id: Uuid, method_id: &str) -> AppError {
    AppError::new(
        axum::http::StatusCode::NOT_FOUND,
        "METHOD_NOT_FOUND",
        format!("method {method_id:?} is not part of run {run_id}"),
    )
}

fn method_not_active(run_id: Uuid, method_id: &str, state: &str) -> AppError {
    AppError::new(
        axum::http::StatusCode::CONFLICT,
        "METHOD_NOT_ACTIVE",
        format!("method {method_id:?} of run {run_id} is already {state}"),
    )
}

fn method_not_skippable(run_id: Uuid, method_id: &str, state: &str) -> AppError {
    AppError::new(
        axum::http::StatusCode::CONFLICT,
        "METHOD_NOT_SKIPPABLE",
        format!("method {method_id:?} of run {run_id} is {state}"),
    )
}

fn run_not_active(run_id: Uuid, state: &str) -> AppError {
    AppError::new(
        axum::http::StatusCode::CONFLICT,
        "RUN_NOT_ACTIVE",
        format!("run {run_id} is already {state}"),
    )
}

/// Stop the whole run (stop-all). The drive path signals the run-stop +
/// every method flag + the admitted jobs' cancels; the DB fallback marks
/// running → `stopped` + `ABORTED` and waiting/downloading → `skipped`
/// (PROV-EE-6's typing), finalizes the run `stopped`, and logs "stopped by
/// the user". An already-stopped run is an idempotent success; `finished`/
/// `failed` is `409 RUN_NOT_ACTIVE`.
pub async fn stop_run(
    pool: sqlx::SqlitePool,
    runtime: Arc<RunRuntime>,
    run_id: Uuid,
) -> Result<(), AppError> {
    let repo = TxrRepository::new(pool.clone());
    let Some(row) = repo.get_run(run_id).await? else {
        return Err(run_not_found(run_id));
    };
    match row.status()? {
        TxrRunStatus::Stopped => return Ok(()),
        TxrRunStatus::Finished | TxrRunStatus::Failed => {
            return Err(run_not_active(run_id, row.status()?.as_str()));
        }
        _ => {}
    }
    if let Some(drive) = drive_for(run_id) {
        drive.signal_stop_all();
        return Ok(());
    }
    // A run-stop ALREADY registered on the runtime (a drive about to start —
    // the create-race window): the signal reaches the drive's run_stop
    // channel, so the DB fallback must not pre-empt the drive's own finalize.
    if runtime.signal_cancel(run_id) {
        return Ok(());
    }
    stop_run_from_db(&repo, &row).await
}

async fn stop_run_from_db(repo: &TxrRepository, row: &RunRow) -> Result<(), AppError> {
    let run_id = row.id;
    for m in repo.methods_for_run(run_id).await? {
        match m.state()? {
            TxrMethodState::Waiting | TxrMethodState::Downloading => {
                repo.patch_method(
                    run_id,
                    &m.method_id,
                    &MethodPatch {
                        state: Some(TxrMethodState::Skipped),
                        finished_at: Some(Utc::now()),
                        ..Default::default()
                    },
                )
                .await?;
            }
            TxrMethodState::Running => {
                repo.patch_method(
                    run_id,
                    &m.method_id,
                    &MethodPatch {
                        state: Some(TxrMethodState::Stopped),
                        reason: Some(TxrRunReason::from_engine(
                            EngineReasonCode::Aborted,
                            "stopped by the user",
                        )),
                        finished_at: Some(Utc::now()),
                        ..Default::default()
                    },
                )
                .await?;
            }
            _ => {}
        }
    }
    let counts = repo.method_counts(run_id).await?;
    let elapsed = row
        .started_at
        .map(|s| (Utc::now() - s).num_seconds().max(0) as u64)
        .unwrap_or(0);
    repo.finish_run(
        run_id,
        TxrRunStatus::Stopped,
        elapsed,
        &counts,
        counts.finished > 0,
        None,
    )
    .await?;
    repo.append_log(run_id, None, TxrLogStream::Engine, "stopped by the user")
        .await?;
    Ok(())
}

/// Stop ONE method (waiting/downloading/running → `stopped` + `ABORTED`; a
/// terminal row is `409 METHOD_NOT_ACTIVE`, PROV-EE-6's wording).
pub async fn stop_method(
    pool: sqlx::SqlitePool,
    run_id: Uuid,
    method_id: &str,
) -> Result<(), AppError> {
    let repo = TxrRepository::new(pool.clone());
    let Some(_row) = repo.get_run(run_id).await? else {
        return Err(run_not_found(run_id));
    };
    let Some(m) = repo.get_method(run_id, method_id).await? else {
        return Err(method_not_found(run_id, method_id));
    };
    match m.state()? {
        TxrMethodState::Finished
        | TxrMethodState::Failed
        | TxrMethodState::Skipped
        | TxrMethodState::Stopped
        | TxrMethodState::CannotRun => {
            return Err(method_not_active(run_id, method_id, m.state()?.as_str()));
        }
        _ => {}
    }
    if let Some(drive) = drive_for(run_id) {
        if drive.signal_stop_method(method_id) {
            return Ok(());
        }
    }
    repo.patch_method(
        run_id,
        method_id,
        &MethodPatch {
            state: Some(TxrMethodState::Stopped),
            reason: Some(TxrRunReason::from_engine(
                EngineReasonCode::Aborted,
                "stopped by the user",
            )),
            finished_at: Some(Utc::now()),
            ..Default::default()
        },
    )
    .await?;
    repo.append_log(run_id, Some(method_id), TxrLogStream::Engine, "stopped by the user")
        .await?;
    let counts = repo.method_counts(run_id).await?;
    repo.update_run_counts(run_id, &counts).await?;
    Ok(())
}

/// Skip ONE method (waiting/downloading only — a running method is never
/// skippable, `409 METHOD_NOT_SKIPPABLE`: it must be stopped first,
/// PROV-EE-6).
pub async fn skip_method(
    pool: sqlx::SqlitePool,
    run_id: Uuid,
    method_id: &str,
) -> Result<(), AppError> {
    let repo = TxrRepository::new(pool.clone());
    let Some(_row) = repo.get_run(run_id).await? else {
        return Err(run_not_found(run_id));
    };
    let Some(m) = repo.get_method(run_id, method_id).await? else {
        return Err(method_not_found(run_id, method_id));
    };
    match m.state()? {
        TxrMethodState::Running => {
            return Err(method_not_skippable(run_id, method_id, "running"));
        }
        TxrMethodState::Finished
        | TxrMethodState::Failed
        | TxrMethodState::Skipped
        | TxrMethodState::Stopped
        | TxrMethodState::CannotRun => {
            return Err(method_not_skippable(run_id, method_id, m.state()?.as_str()));
        }
        _ => {}
    }
    if let Some(drive) = drive_for(run_id) {
        if drive.signal_skip_method(method_id) {
            return Ok(());
        }
    }
    repo.patch_method(
        run_id,
        method_id,
        &MethodPatch {
            state: Some(TxrMethodState::Skipped),
            finished_at: Some(Utc::now()),
            ..Default::default()
        },
    )
    .await?;
    repo.append_log(run_id, Some(method_id), TxrLogStream::Engine, "skipped")
        .await?;
    let counts = repo.method_counts(run_id).await?;
    repo.update_run_counts(run_id, &counts).await?;
    Ok(())
}

/// The mid-run lane change (CONS-UI-RUN-11): outside 1..=8 is
/// `400 INVALID_AT_A_TIME` (reject, never silently clamp — the estimate
/// provider's own posture); a running method is never interrupted (the
/// drive's lane gate applies the new count from the next admission); the
/// run row's config is rewritten so the summary serves the change.
pub async fn set_at_a_time_run(
    pool: sqlx::SqlitePool,
    run_id: Uuid,
    at_a_time: u32,
) -> Result<TxrRunSummary, AppError> {
    if !(TxrLimits::AT_A_TIME_MIN..=TxrLimits::AT_A_TIME_MAX).contains(&at_a_time) {
        return Err(AppError::new(
            axum::http::StatusCode::BAD_REQUEST,
            "INVALID_AT_A_TIME",
            format!(
                "at_a_time must be within {}..={}, got {}",
                TxrLimits::AT_A_TIME_MIN,
                TxrLimits::AT_A_TIME_MAX,
                at_a_time
            ),
        ));
    }
    let repo = TxrRepository::new(pool.clone());
    let Some(row) = repo.get_run(run_id).await? else {
        return Err(run_not_found(run_id));
    };
    match row.status()? {
        TxrRunStatus::Finished | TxrRunStatus::Failed | TxrRunStatus::Stopped => {
            return Err(run_not_active(run_id, row.status()?.as_str()));
        }
        _ => {}
    }
    if let Some(drive) = drive_for(run_id) {
        drive.set_at_a_time(at_a_time);
    }
    repo.update_run_at_a_time(run_id, at_a_time).await?;
    // qa-fixes2 ITEM-6 (R2-2): the lane change REPLACES the run's stored
    // estimate — same create-time inputs (the run's queued method set, its
    // patient count and CPU count), the new lane count, the same measured-
    // time calibration — so the F header's time-left follows the control
    // instead of keeping the create-time schedule. A recompute failure
    // leaves the old estimate (a display fact, never a run error).
    recompute_run_estimate(&repo, &row, at_a_time).await;
    repo.get_run_summary(run_id)
        .await?
        .ok_or_else(|| AppError::internal_error("run row vanished after lane change"))
}

/// The lane-change estimate recompute: the run's stored estimate is replaced
/// with the schedule at the new lane count (the same estimate-model
/// semantics as create — the F header keeps subtracting the elapsed from
/// it). The calibration snapshot applies like at create, so a lane change
/// also picks up any measurement recorded since the run started.
async fn recompute_run_estimate(
    repo: &TxrRepository,
    row: &RunRow,
    at_a_time: u32,
) {
    let cpus = row.cpus.map(|c| c.max(1) as u32).unwrap_or_else(crate::modules::method_catalogue::estimate::host_cpus);
    let Ok(input_summary) = serde_json::from_value::<super::types::TxrRunInputSummary>(row.input_summary.clone()) else {
        tracing::warn!(run_id = %row.id, "execution engine: lane-change estimate skipped — unreadable input summary");
        return;
    };
    let Some(patients) = input_summary.patients else {
        return; // no cohort fact — nothing to scale (same as create-time None)
    };
    let Ok(method_rows) = repo.methods_for_run(row.id).await else {
        tracing::warn!(run_id = %row.id, "execution engine: lane-change estimate skipped — unreadable rows");
        return;
    };
    // The create-time method set: the queued (not `cannot_run`) plans. The
    // run's terminal rows stay in the set — the estimate model is the whole
    // schedule at this lane count, and the header subtracts the elapsed.
    let method_ids: Vec<String> = method_rows
        .iter()
        .filter(|m| !matches!(m.state(), Ok(super::types::TxrMethodState::CannotRun)))
        .map(|m| m.method_id.clone())
        .collect();
    if method_ids.is_empty() {
        return;
    }
    let calibration = load_timing_calibration(repo).await;
    // The estimate follows the run's own mode (crosschecked-chances): a train
    // run's numbers carry the cross-check factor for methods that learn AND
    // return their own chance (a fitted score-only or fixed-rule method keeps
    // today's number); a
    // reuse run is today's numbers. A run whose mode row cannot be read
    // keeps the pre-mode estimate (a display fact — never a run error).
    let estimate_mode = row
        .mode()
        .ok()
        .map(|m| match m {
            super::types::TxrRunMode::Train => {
                crate::modules::method_catalogue::types::EstimateMode::Train
            }
            super::types::TxrRunMode::Reuse => {
                crate::modules::method_catalogue::types::EstimateMode::Reuse
            }
        });
    let req = EstimateRequest {
        method_ids,
        patients,
        cpus: Some(cpus),
        at_a_time: at_a_time.max(1),
        mode: estimate_mode,
    };
    // The run's own list while its drive is live (the same list its plans
    // came from); the current list for a run whose drive is gone.
    let list = drive_for(row.id)
        .map(|d| d.list.clone())
        .unwrap_or_else(crate::modules::method_list::current);
    let resp = match estimate::estimate_for_runtime_calibrated(
        &list.catalogue,
        &list.images,
        &req,
        &calibration,
    ) {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(run_id = %row.id, error = %e, "execution engine: lane-change estimate failed");
            return;
        }
    };
    let quality = resp.methods.iter().fold(TimingQuality::Measured, |q, m| {
        if q == TimingQuality::Measured && m.estimate_quality == TimingQuality::Estimate {
            TimingQuality::Estimate
        } else {
            q
        }
    });
    if let Err(e) = repo
        .update_run_estimate(row.id, &super::types::TxrRunEstimate {
            total_seconds: resp.total_seconds,
            schedule_seconds: resp.schedule_seconds,
            estimate_quality: quality,
        })
        .await
    {
        tracing::warn!(run_id = %row.id, error = %e, "execution engine: lane-change estimate store failed");
    }
}

/// The run's start, over ONE method list: `list` is the snapshot the run
/// takes (the current list at the call) and keeps to its end.
#[allow(clippy::too_many_arguments)]
async fn start_run_inner(
    pool: sqlx::SqlitePool,
    runtime: Arc<RunRuntime>,
    env: Arc<dyn EnvProvider>,
    executor: Arc<dyn MethodExecutor>,
    owner: Uuid,
    req: CreateRunRequest,
    rerun_of: Option<Uuid>,
    list: Arc<MethodList>,
) -> Result<TxrRunSummary, AppError> {
    req.validate().map_err(request_error_to_app)?;
    check_method_list_sequence(&req, &list)?;
    check_methods_known(&list, &req)?;

    // PROV-EE-2's `409 RUN_ALREADY_ACTIVE`: the app drives ONE analysis at a
    // time (a second create — or a rerun of a STILL-ACTIVE run — would spawn
    // a second lane fleet against the same inputs). A boot-reconciled run is
    // terminal, so a fresh boot never trips this on a stale row; the check
    // lives in `start_run_inner` so the rerun path inherits it (ITEM-10's
    // route seam; TEST-EE-30's 409 arm).
    if let Some(active) = TxrRepository::new(pool.clone()).active_run().await? {
        return Err(AppError::new(
            axum::http::StatusCode::CONFLICT,
            "RUN_ALREADY_ACTIVE",
            format!("a run is already active: {active}"),
        ));
    }

    // Validate + canonicalize first (the in-memory tables; the CPU work is off
    // the executor) — the run row's `input_summary` then carries the
    // validator's own facts (the resolved marker count etc.).
    let prepared = tokio::task::spawn_blocking({
        let req_tables = req.input.clone();
        let config = req.config.clone();
        let mode = req.mode;
        let method_ids = req.method_ids.clone();
        let assets = req.model_ids.clone();
        let list = list.clone();
        move || prepare_run_with(&list, &req_tables, &config, mode, &method_ids, &assets)
    })
    .await
    .map_err(|e| AppError::internal_error(format!("run prepare task join: {e}")))??;

    let repo = TxrRepository::new(pool.clone());
    let now = Utc::now();
    let run_id = Uuid::new_v4();
    let dir = run_dir_root().join(run_dir_name(now, run_id));
    let cpus = detect_cpus();
    let config = req.config.clone();
    // The estimate facts (CONS-EE-9b's "stored on the run"; ITEM-9's estimate
    // store): the F header's "about 7 minutes left" is a create-time fact —
    // computed once here, never re-derived (the estimate provider's response
    // shape; a compute failure is logged and stays NULL, never a run error).
    // The measured-time calibration snapshot is loaded per create (R2-3) —
    // fail-open, an empty calibration is the uncalibrated engine.
    let calibration = load_timing_calibration(&repo).await;
    let estimate = compute_estimate(&list, &req, &prepared, cpus, &calibration);

    // The run's ONE marker plan (single-marker-choice round 1a; audit fix 1):
    // computed in the prepare pass — before the classification, so the
    // classified plans agree with it — and reused here. Reuse runs and the
    // other callers have none (their no-list methods keep today's behaviour).
    let marker_plan: Option<super::marker_rank::MarkerPlan> = prepared.marker_plan.clone();

    // The row is persisted in `preparing` (the first visible state — a 202
    // reader never sees a run that is not there; `creating` is the instant
    // before the row is committed).
    repo.insert_run(&NewRun {
        id: run_id,
        created_at: Some(now),
        status: TxrRunStatus::Preparing,
        mode: req.mode,
        config: config.clone(),
        input_summary: input_summary(&req, &prepared),
        model_ids: req.model_ids.iter().map(|a| a.model_id.clone()).collect(),
        method_count: selected_count(&req) as u32,
        counts: TxrRunCounts {
            finished: 0,
            failed: 0,
            stopped: 0,
            skipped: 0,
            cannot_run: 0,
            running: 0,
            downloading: 0,
            waiting: 0,
        },
        dir: dir.display().to_string(),
        memory_total_bytes: read_memory_total_bytes(),
        cpus: Some(cpus),
        seed: TxrLimits::SEED,
        estimate,
        method_list_sequence: Some(list.sequence),
    })
    .await?;

    let canonical_side = prepared
        .train
        .as_ref()
        .or(prepared.predict.as_ref())
        .expect("a run has at least one canonical side");

    // The post-insert preparation (run dir + input snapshot + classified
    // rows + counts): ONE failure path terminalizes the run row as `failed`
    // with the error in the record — a `preparing` row with no drive would be
    // unreachable until the boot reconcile (and then only after a restart).
    let staged: Result<(), AppError> = async {
        std::fs::create_dir_all(&dir).map_err(io_app("create run dir", dir.clone()))?;
        for sub in ["input", "bundles", "output", "logs", "models"] {
            std::fs::create_dir_all(dir.join(sub))
                .map_err(io_app("create run subdir", dir.clone()))?;
        }
        write_input_snapshot(&dir, &req.input, canonical_side)?;
        write_run_input_record(&dir, &req, rerun_of)?;
        write_marker_choice(&dir, &req, &list, &prepared, marker_plan.as_ref())?;
        persist_plans(&repo, run_id, &prepared.plans).await?;
        let counts = repo.method_counts(run_id).await?;
        repo.update_run_counts(run_id, &counts).await?;
        Ok(())
    }
    .await;
    if let Err(e) = staged {
        let _ = repo
            .finish_run(
                run_id,
                TxrRunStatus::Failed,
                0,
                &TxrRunCounts {
                    finished: 0,
                    failed: 0,
                    stopped: 0,
                    skipped: 0,
                    cannot_run: 0,
                    running: 0,
                    downloading: 0,
                    waiting: 0,
                },
                false,
                Some(e.to_string()),
            )
            .await;
        return Err(e);
    }

    // The global-cap bump — BEFORE the drive spawns so the first admission
    // sees the bumped cap (a settings-write failure is logged, never a method
    // failure: the lane gate still bounds concurrency).
    let cap_guard = match GlobalCapGuard::bump(&pool, owner, config.at_a_time).await {
        Ok(g) => g,
        Err(e) => {
            tracing::warn!(%run_id, error = %e, "execution engine: global cap bump failed");
            None
        }
    };

    let run_stop = runtime.register_cancel(run_id);
    let drive = Arc::new(RunDrive {
        pool: pool.clone(),
        runtime,
        list,
        repo: repo.clone(),
        env,
        executor,
        owner,
        run_id,
        config,
        cpus,
        memory_total_bytes: read_memory_total_bytes(),
        dir,
        lanes: LaneGate::new(req.config.at_a_time.max(1) as usize),
        run_stop,
        methods: Mutex::new(std::collections::HashMap::new()),
        job_ids: Mutex::new(std::collections::HashMap::new()),
        cap_guard: Mutex::new(cap_guard),
        env_progress_owner: Mutex::new(std::collections::HashMap::new()),
        marker_plan,
    });
    // Pre-create the per-method control channels (a stop racing the spawn of a
    // method task is not lost).
    for plan in prepared.plans.iter().filter(|p| !p.cannot_run) {
        drive.method_control(&plan.method_id);
    }
    register_drive(&drive);
    tokio::spawn(drive_run(drive.clone(), Arc::new(prepared)));

    repo.get_run_summary(run_id)
        .await?
        .ok_or_else(|| AppError::internal_error("run row vanished after insert"))
}

/// `409 METHOD_LIST_CHANGED`: the screen that asked for the run showed
/// another method list than the one the run starts on (a list update arrived
/// in between). The selection is re-checked by the user, never re-mapped.
fn check_method_list_sequence(req: &CreateRunRequest, list: &MethodList) -> Result<(), AppError> {
    match req.method_list_sequence {
        Some(seen) if seen != list.sequence => Err(AppError::new(
            axum::http::StatusCode::CONFLICT,
            "METHOD_LIST_CHANGED",
            format!(
                "The method list was updated (#{seen} to #{}); check your selection",
                list.sequence
            ),
        )),
        _ => Ok(()),
    }
}

fn check_methods_known(list: &MethodList, req: &CreateRunRequest) -> Result<(), AppError> {
    if req.mode == super::types::TxrRunMode::Train {
        for id in &req.method_ids {
            if list.method(id).is_none() {
                return Err(AppError::new(
                    axum::http::StatusCode::NOT_FOUND,
                    "METHOD_NOT_FOUND",
                    format!("no method {id:?} in the shipped catalogue"),
                ));
            }
        }
    }
    for asset in &req.model_ids {
        if list.method(&asset.method_id).is_none() {
            return Err(AppError::new(
                axum::http::StatusCode::NOT_FOUND,
                "METHOD_NOT_FOUND",
                format!(
                    "the reuse asset {:?} names unknown method {:?}",
                    asset.model_id, asset.method_id
                ),
            ));
        }
    }
    Ok(())
}

fn selected_count(req: &CreateRunRequest) -> usize {
    match req.mode {
        super::types::TxrRunMode::Train => req.method_ids.len(),
        super::types::TxrRunMode::Reuse => req.model_ids.len(),
    }
}

/// The measured-time calibration snapshot (qa-fixes2 ITEM-6, R2-3): the
/// estimate's per-method bases come from THIS app's recorded durations. The
/// load fails OPEN — the estimate is a display fact, never a run error; an
/// empty calibration is byte-identical to the uncalibrated engine.
async fn load_timing_calibration(
    repo: &TxrRepository,
) -> crate::modules::method_catalogue::calibration::TimingCalibration {
    match repo.timing_samples().await {
        Ok(samples) => crate::modules::method_catalogue::calibration::TimingCalibration::from_samples(&samples),
        Err(e) => {
            tracing::warn!(error = %e, "execution engine: timing calibration read failed; estimating uncalibrated");
            crate::modules::method_catalogue::calibration::TimingCalibration::empty()
        }
    }
}

/// The create-time estimate facts (CONS-EE-9b's "the engine stores it on the
/// run" — the F header's "about 7 minutes left"): the ITEM-4 provider over the
/// run's QUEUED (not `cannot_run`) plans, the run's patient count, and the
/// run's own cpus/at_a_time — with the app's measured-time calibration
/// applied (qa-fixes2 ITEM-6, R2-3: the estimate was 2-7 times too high; a
/// method the app has already measured estimates with its own median per-fold
/// seconds). A provider failure or an empty queued set is logged and yields
/// `None` — the estimate is a display fact, NEVER a run error (DRIFT-1
/// ITEM-9 #6: stored at create, not finalize — the header needs it while the
/// run is still running).
fn compute_estimate(
    list: &MethodList,
    req: &CreateRunRequest,
    prepared: &PreparedRun,
    cpus: u32,
    calibration: &crate::modules::method_catalogue::calibration::TimingCalibration,
) -> Option<TxrRunEstimate> {
    // Reuse plans carry model_ids as their method_id, but the estimate engine
    // resolves CATALOGUE ids — the plan's `label` is the catalogue method id
    // in both modes (train: id == label).
    let method_ids: Vec<String> = prepared
        .plans
        .iter()
        .filter(|p| !p.cannot_run)
        .map(|p| p.label.clone())
        .collect();
    let patients = match req.mode {
        super::types::TxrRunMode::Train => prepared.train.as_ref()?.patients.len() as u32,
        super::types::TxrRunMode::Reuse => prepared.predict.as_ref()?.patients.len() as u32,
    };
    let at_a_time = req.config.at_a_time.max(1);
    // The estimate's mode follows the run's own mode (crosschecked-chances):
    // a train run's numbers carry the cross-check factor for methods that
    // learn; a reuse mode is today's numbers.
    let estimate_mode = match req.mode {
        super::types::TxrRunMode::Train => Some(crate::modules::method_catalogue::types::EstimateMode::Train),
        super::types::TxrRunMode::Reuse => Some(crate::modules::method_catalogue::types::EstimateMode::Reuse),
    };
    let resp = match estimate::estimate_for_runtime_calibrated(
        &list.catalogue,
        &list.images,
        &EstimateRequest {
            method_ids,
            patients,
            cpus: Some(cpus),
            at_a_time,
            mode: estimate_mode,
        },
        calibration,
    ) {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(error = %e, "execution engine: run estimate failed");
            return None;
        }
    };
    // The run-level quality: the worst of the per-method qualities (the
    // schedule is only "measured" when every leg is).
    let quality = resp.methods.iter().fold(TimingQuality::Measured, |q, m| {
        if q == TimingQuality::Measured && m.estimate_quality == TimingQuality::Estimate {
            TimingQuality::Estimate
        } else {
            q
        }
    });
    Some(TxrRunEstimate {
        total_seconds: resp.total_seconds,
        schedule_seconds: resp.schedule_seconds,
        estimate_quality: quality,
    })
}

fn input_summary(req: &CreateRunRequest, prepared: &PreparedRun) -> TxrRunInputSummary {
    // `markers` = the validator's resolved marker columns (the ONE source —
    // never re-derived by re-parsing); `events` = the train cohort's eventful
    // patients (the K row's "62 events").
    let markers = prepared.markers as u32;
    let events = prepared.train.as_ref().map(|b| {
        b.patients
            .iter()
            .filter(|p| p.pfs_event == Some(1) || p.os_event == Some(1))
            .count() as u32
    });
    TxrRunInputSummary {
        patients: req.input.patients.as_ref().map(|p| p.rows.len() as u32),
        // qa-fixes2 R2-04: the predict-side PATIENT count — the validator's
        // distinct-patient fact (`measurements.patients`), never the row
        // count. The K row's "Predicted N patients" was printing 630 for a
        // 94-patient / 630-row file (the wire field's old meaning).
        predict_patients: prepared.predict_patient_count,
        markers,
        events,
        file_names: super::types::TxrRunFileNames {
            patients: req.input.patients.as_ref().map(|p| p.source.name.clone()),
            measurements: req.input.measurements.source.name.clone(),
            predict_measurements: req
                .input
                .predict_measurements
                .as_ref()
                .map(|p| p.source.name.clone()),
        },
    }
}

/// Detected CPU count (DEC-12: `available_parallelism`, fallback 4) — the ONE
/// implementation lives with the estimate provider ([`method_catalogue::estimate::host_cpus`]),
/// so the run's detection and the estimate's Auto resolution cannot drift
/// (CM-7); this accessor is the engine's name for the same fact.
pub fn detect_cpus() -> u32 {
    crate::modules::method_catalogue::estimate::host_cpus()
}

/// The per-method lane CPU count (DEC-12: `clamp(floor(cpus / at_a_time), 1, 4)`
/// — ITEM-9's `params.threads` + the sandbox's thread overrides).
pub fn per_method_cpus(cpus: u32, at_a_time: u32) -> u32 {
    (cpus / at_a_time.max(1)).clamp(1, 4)
}

/// `memory_total_bytes` read once at run start (Linux `/proc/meminfo`; null
/// elsewhere — DEC-12's display-only fact).
pub fn read_memory_total_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string("/proc/meminfo").ok()?;
        let kb = text
            .lines()
            .find(|l| l.starts_with("MemTotal:"))?
            .split_whitespace()
            .nth(1)?
            .parse::<u64>()
            .ok()?;
        Some(kb * 1024)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// prepare_run — one validate/canonicalize per run + the per-method
// classification (CONS-EE-11/11b — one code path with the screens, DEC-15)
// ─────────────────────────────────────────────────────────────────────────────

/// The run's one validate + canonicalize pass over its tables
/// ([`canonicalize_run`]): the validation response (whose `inventory` the
/// classification judges) and the canonical sides the method calls build
/// their bundles from.
pub(crate) struct CanonicalRun {
    pub validated: crate::modules::file_validator::types::ValidationResponse,
    pub train: Option<Arc<CanonicalBundle>>,
    pub predict: Option<Arc<CanonicalBundle>>,
    pub predict_patients: Option<Arc<[CanonicalPatient]>>,
    /// The predict side's distinct patient count (qa-fixes2 R2-04 — the
    /// validator's measurements summary, never the row count).
    pub predict_patient_count: Option<u32>,
}

/// The prepared facts of a run: the canonical sides + the classified plans +
/// the validator's marker count.
pub struct PreparedRun {
    /// The run's own mode (the create request's — crosschecked-chances: the
    /// sample record and the estimate both branch on it; a reuse run carries
    /// the cohort in [`PreparedRun::train`] too, so the mode, never the
    /// presence of the train side, is what "a train run" means).
    pub mode: TxrRunMode,
    pub train: Option<Arc<CanonicalBundle>>,
    pub predict: Option<Arc<CanonicalBundle>>,
    pub predict_patients: Option<Arc<[CanonicalPatient]>>,
    /// The predict side's distinct patient count (qa-fixes2 R2-04 — the
    /// validator's measurements summary, never the row count).
    pub predict_patient_count: Option<u32>,
    pub plans: Vec<MethodPlan>,
    pub markers: usize,
    /// The run's ONE marker plan (single-marker-choice round 1a, audit fix 1):
    /// computed ONCE in [`prepare_run_with`] for learn runs — BEFORE the
    /// classification (the verdicts carry it), and carried to the run start
    /// (no second computation). `None` on reuse/predict runs.
    pub marker_plan: Option<super::marker_rank::MarkerPlan>,
}

/// Build the validation request of the run's tables (the same joins/mapping
/// the screens confirmed; `baseline_max_day` is the validator's default 0 —
/// the 2026-10-19 contract's baseline definition).
fn validation_request(
    mode: ValidationMode,
    patients: Option<&ParsedTable>,
    measurements: &ParsedTable,
    joins: &[super::types::TxrJoin],
    mapping: &[super::types::TxrMapping],
    decision_day: f64,
) -> ValidationRequest {
    ValidationRequest {
        mode,
        patients: patients.cloned(),
        measurements: measurements.clone(),
        joins: joins
            .iter()
            .map(|j| JoinOffer {
                variants: j.variants.clone(),
                key: j.key.clone(),
            })
            .collect(),
        mapping: mapping
            .iter()
            .map(|m| MarkerMapping {
                key: m.key.clone(),
                marker_id: m.marker_id.clone(),
            })
            .collect(),
        parameters: crate::modules::file_validator::types::AnalysisParameters {
            decision_day,
            baseline_max_day: DEFAULT_BASELINE_MAX_DAY,
        },
    }
}

/// The tests' shorthand for [`prepare_run_with`] over the current list.
#[cfg(test)]
fn prepare_run(
    input: &super::types::TxrRunInput,
    config: &RunConfig,
    run_mode: super::types::TxrRunMode,
    method_ids: &[String],
    assets: &[super::types::TxrModelAsset],
) -> Result<PreparedRun, AppError> {
    prepare_run_with(
        &crate::modules::method_list::current(),
        input,
        config,
        run_mode,
        method_ids,
        assets,
    )
}

/// Validate, canonicalize and classify a run over ONE method list (the
/// run's snapshot): the vocabulary, the eligibility, the facts and the
/// images all come from `list`.
fn prepare_run_with(
    list: &MethodList,
    input: &super::types::TxrRunInput,
    config: &RunConfig,
    run_mode: super::types::TxrRunMode,
    method_ids: &[String],
    assets: &[super::types::TxrModelAsset],
) -> Result<PreparedRun, AppError> {
    let canonical = canonicalize_run(list, input, config, run_mode)?;
    // The run's ONE marker plan (audit fix 1 — the main bug: the classification
    // below MUST judge the no-list methods by the SAME plan the run will use).
    // Computed here, ONCE, from the canonical learn side + the same inputs the
    // plan got at run start before this fix (the endpoint, the decision day,
    // the baseline maximum and the person's choice); the caller reuses it (no
    // second computation). Reuse runs carry none — today's behaviour.
    let marker_plan: Option<super::marker_rank::MarkerPlan> = if run_mode
        == super::types::TxrRunMode::Train
    {
        let train = canonical
            .train
            .as_ref()
            .expect("a train run carries the learn side");
        Some(super::marker_rank::plan_for(
            train,
            config.endpoint,
            config.decision_day,
            crate::modules::file_validator::types::DEFAULT_BASELINE_MAX_DAY,
            config
                .single_marker
                .clone()
                .unwrap_or(super::marker_rank::SingleMarkerChoice::Ranked),
        ))
    } else {
        None
    };
    // The inventory the eligibility engine sees carries the plan block (the
    // same block shape the screens take), so a no-list method is classified
    // on its PLANNED markers / the plan's refusal — exactly what the run will
    // do. Without this, a 3-marker learn file's no-list single method was
    // judged by today's count rule (MARKER_COUNT_UNMET) and never reached the
    // executor.
    let mut inventory = canonical.validated.inventory.clone();
    inventory.marker_plan = marker_plan.as_ref().map(super::marker_rank::MarkerPlan::block);
    let plans = classify(
        run_mode,
        method_ids,
        assets,
        &inventory,
        config,
        list,
        envmanifest::EnvArch::host(),
    )?;
    Ok(PreparedRun {
        mode: run_mode,
        markers: canonical.validated.markers.len(),
        train: canonical.train,
        predict: canonical.predict,
        predict_patients: canonical.predict_patients,
        // qa-fixes2 R2-04: the predict side's distinct patient count (the
        // validator's measurements summary) — the K row's "Predicted N
        // patients" fact; None when the run has no predict file.
        predict_patient_count: canonical.predict_patient_count,
        plans,
        marker_plan,
    })
}

/// The validation mode and tables of the RUN's table set. The mode
/// disambiguates the pair (train: patients + measurements; reuse: predict
/// patients + predict measurements — the run's only side).
fn run_tables(
    input: &super::types::TxrRunInput,
    run_mode: super::types::TxrRunMode,
) -> (ValidationMode, Option<&ParsedTable>, &ParsedTable) {
    match run_mode {
        super::types::TxrRunMode::Train => (
            ValidationMode::Files,
            input.patients.as_ref(),
            &input.measurements,
        ),
        super::types::TxrRunMode::Reuse => {
            let meas = input
                .predict_measurements
                .as_ref()
                .unwrap_or(&input.measurements);
            match input.patients.as_ref() {
                Some(p) => (ValidationMode::Files, Some(p), meas),
                None => (ValidationMode::Predict, None, meas),
            }
        }
    }
}

/// Whether the run's pass builds a train side: a FILES-mode table set
/// ([`canonicalize_run`] builds the train side exactly then).
pub(crate) fn run_has_train_side(
    input: &super::types::TxrRunInput,
    run_mode: super::types::TxrRunMode,
) -> bool {
    run_tables(input, run_mode).0 == ValidationMode::Files
}

/// The run's validation request over the RUN's table set ([`run_tables`]).
/// The inventory the eligibility engine sees is the SAME object the screens
/// rendered — one code path (DEC-15).
fn run_validation_request(
    input: &super::types::TxrRunInput,
    config: &RunConfig,
    run_mode: super::types::TxrRunMode,
) -> ValidationRequest {
    let (mode, patients, measurements) = run_tables(input, run_mode);
    validation_request(
        mode,
        patients,
        measurements,
        &input.joins,
        &input.mapping,
        config.decision_day,
    )
}

/// The run's one validation (the first step of [`canonicalize_run`]),
/// without building the canonical sides — for a caller that needs only the
/// validator's verdict on a run request's tables (the example saved set).
pub(crate) fn validate_run(
    list: &MethodList,
    input: &super::types::TxrRunInput,
    config: &RunConfig,
    run_mode: super::types::TxrRunMode,
) -> Result<crate::modules::file_validator::types::ValidationResponse, AppError> {
    crate::modules::file_validator::validate::validate_with(
        list.marker_vocabulary(),
        &run_validation_request(input, config, run_mode),
    )
    .map_err(validation_error_to_app)
}

/// The run's validate + canonicalize pass (the first half of `prepare_run`,
/// also used by the example saved set, so it judges exactly the tables and
/// canonical sides the run will use).
pub(crate) fn canonicalize_run(
    list: &MethodList,
    input: &super::types::TxrRunInput,
    config: &RunConfig,
    run_mode: super::types::TxrRunMode,
) -> Result<CanonicalRun, AppError> {
    use crate::modules::file_validator::{bundle, validate};
    let vocabulary = list.marker_vocabulary();

    // One validate per run over the RUN's table set.
    let vreq = run_validation_request(input, config, run_mode);
    let mode = vreq.mode;
    let validated = validate::validate_with(vocabulary, &vreq).map_err(validation_error_to_app)?;

    // The canonical sides. In FILES mode (train, or reuse with a predict
    // patients table) the run-side bundle is the TRAIN one and the predict
    // side (path 2/3) is a SEPARATE bundle over the predict table (ITEM-3
    // note (p): two independent bundles — the package writes train and test
    // from their own inputs). In a predict-only run (reuse) the run's one
    // table set IS the predict side — the canonical bundle sits in `predict`.
    let files_canonical = if mode == ValidationMode::Files {
        Some(Arc::new(
            bundle::canonical_bundle_with(vocabulary, &vreq).map_err(validation_error_to_app)?,
        ))
    } else {
        None
    };
    let predict_extra = match &input.predict_measurements {
        Some(predict) if mode == ValidationMode::Files => {
            let pvreq = validation_request(
                ValidationMode::Predict,
                None,
                predict,
                &input.joins,
                &input.mapping,
                config.decision_day,
            );
            // The predict-side bundle AND its forensic facts come from ONE
            // validation pass (the same pure pass the FILES request got).
            let pv = validate::validate_with(vocabulary, &pvreq).map_err(validation_error_to_app)?;
            let predict_patients = Some(pv.measurements.patients);
            Some((
                Arc::new(
                    bundle::canonical_bundle_with(vocabulary, &pvreq)
                        .map_err(validation_error_to_app)?,
                ),
                predict_patients,
            ))
        }
        _ => None,
    };
    let (train_canonical, predict_canonical, predict_patient_count) = if mode == ValidationMode::Files {
        (
            files_canonical,
            predict_extra.as_ref().map(|(b, _)| b.clone()),
            predict_extra.as_ref().and_then(|(_, p)| *p),
        )
    } else {
        // Predict-only reuse: the run's one table set is the predict side —
        // its validation's distinct-patient count is the 'predicted N' fact.
        (
            None,
            Some(Arc::new(
                bundle::canonical_bundle_with(vocabulary, &vreq).map_err(validation_error_to_app)?,
            )),
            Some(validated.measurements.patients),
        )
    };

    // The predict PATIENTS rows (the test side's covariate rows): the run's
    // own patients table in reuse mode (the Files-mode canonical bundle's
    // patients carry the covariate cells the package's test side reads; in
    // train mode the run-side patients are the TRAIN cohort — never the
    // predict ones).
    let predict_patients: Option<Arc<[CanonicalPatient]>> = match (&train_canonical, run_mode) {
        (Some(b), super::types::TxrRunMode::Reuse) => {
            Some(Arc::from(b.patients.clone().into_boxed_slice()))
        }
        _ => None,
    };

    Ok(CanonicalRun {
        validated,
        train: train_canonical,
        predict: predict_canonical,
        predict_patients,
        predict_patient_count,
    })
}

fn validation_error_to_app(e: crate::modules::file_validator::types::ValidationError) -> AppError {
    AppError::new(axum::http::StatusCode::BAD_REQUEST, e.code(), e.to_string())
}

/// The step-4 ranking answer (the `marker-ranking` route's pure core —
/// single-marker-choice round 1b): the SAME validate + canonicalise pass a run
/// create request gets, then the ONE ranking at the request's endpoint and
/// decision day (the run's `plan_for`), plus what each no-list kind would
/// receive under the choice. A rejected request is the run create request's
/// rejection; `error` carries the ranking code + message when there is no
/// ranking result.
pub(crate) fn marker_ranking_answer(
    req: &super::types::MarkerRankingRequest,
) -> Result<super::types::MarkerRankingResponse, AppError> {
    // Audit fix 6: the SAME decision-day rule run create applies (the same
    // error code for NaN/zero/negative), before any validate/canonicalise.
    req.validate().map_err(request_error_to_app)?;
    let list = crate::modules::method_list::current();
    let config = super::types::RunConfig {
        endpoint: req.endpoint,
        decision_day: req.decision_day,
        single_marker: req.single_marker.clone(),
        ..Default::default()
    };
    let canonical = canonicalize_run(
        &list,
        &req.input,
        &config,
        super::types::TxrRunMode::Train,
    )?;
    let train = canonical.train.ok_or_else(|| {
        AppError::internal_error("marker-ranking: the request tables carry no train side")
    })?;
    let choice = req
        .single_marker
        .clone()
        .unwrap_or(super::marker_rank::SingleMarkerChoice::Ranked);
    let plan = super::marker_rank::plan_for(
        &train,
        req.endpoint,
        req.decision_day,
        crate::modules::file_validator::types::DEFAULT_BASELINE_MAX_DAY,
        choice,
    );
    let (ranking, offered, top, ranking_patients, error) = match &plan.result {
        Ok(r) => (
            r.ranking.clone(),
            r.offered.clone(),
            r.top.clone(),
            r.ranking_patients,
            None,
        ),
        Err(e) => {
            let n = match e {
                super::marker_rank::RankingError::TooFew { n } => *n,
                _ => 0,
            };
            (
                Vec::new(),
                Vec::new(),
                Vec::new(),
                n,
                Some(e.wire(req.decision_day)),
            )
        }
    };
    Ok(super::types::MarkerRankingResponse {
        ranking,
        offered,
        top,
        ranking_patients,
        error,
        markers_by_kind: markers_by_kind_for(
            &list.catalogue,
            &plan,
            super::marker_rank::main_marker_count(&train),
        ),
    })
}

/// [`super::types::MarkersByKind`] under the run's choice: the shared slice
/// rule over the plan's top/offered lists per no-list kind — single → 1,
/// any → 5, multi k → k for every k the catalogue's runnable no-list multi
/// methods declare. `leave_out` gives the EMPTY list only to the kinds the
/// step-3 question names (a no-list single/multi taking fewer markers than
/// the file has — `in_marker_question`); the exactly-k / any kinds keep the
/// ranked slice, exactly as the run plans them. A ranking error gives empty
/// lists.
fn markers_by_kind_for(
    cat: &crate::modules::method_catalogue::types::Catalogue,
    plan: &super::marker_rank::MarkerPlan,
    n_file_mains: usize,
) -> super::types::MarkersByKind {
    let (top, offered): (&[String], &[String]) = match &plan.result {
        Ok(r) => (&r.top, &r.offered),
        Err(_) => (&[], &[]),
    };
    let in_question = |kind: crate::modules::method_catalogue::types::MarkerKind, count: u32| {
        super::marker_rank::in_marker_question(kind, count, n_file_mains)
    };
    let leave_out_refuses = |kind: crate::modules::method_catalogue::types::MarkerKind, count: u32| {
        plan.choice == super::marker_rank::SingleMarkerChoice::LeaveOut
            && in_question(kind, count)
    };
    let choice = &plan.choice;
    let single = if leave_out_refuses(
        crate::modules::method_catalogue::types::MarkerKind::Single,
        1,
    ) {
        Vec::new()
    } else {
        super::marker_rank::markers_slice(
            crate::modules::method_catalogue::types::MarkerKind::Single,
            1,
            choice,
            top,
            offered,
        )
    };
    let any = super::marker_rank::markers_slice(
        crate::modules::method_catalogue::types::MarkerKind::Any,
        0,
        choice,
        top,
        offered,
    );
    let mut ks: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();
    for m in &cat.methods {
        if m.runnable
            && m.markers.kind == crate::modules::method_catalogue::types::MarkerKind::Multi
            && m.required_markers.is_none()
        {
            ks.insert(m.markers.count);
        }
    }
    let mut multi = std::collections::BTreeMap::new();
    for k in ks {
        multi.insert(
            k,
            if leave_out_refuses(crate::modules::method_catalogue::types::MarkerKind::Multi, k) {
                Vec::new()
            } else {
                super::marker_rank::markers_slice(
                    crate::modules::method_catalogue::types::MarkerKind::Multi,
                    k,
                    choice,
                    top,
                    offered,
                )
            },
        );
    }
    super::types::MarkersByKind {
        single,
        any,
        multi,
    }
}

/// The reason's human line: the code + its params (the row carries the typed
/// code AND a renderable detail — the F screen's "needs LDH, not in your
/// file" line; the UI renders from the code vocabulary, the detail is the
/// fallback text).
fn reason_line(reason: &crate::modules::method_catalogue::types::Reason) -> String {
    if reason.params.is_empty() {
        reason.code.as_str().to_string()
    } else {
        format!(
            "{} ({})",
            reason.code.as_str(),
            serde_json::json!(reason.params)
        )
    }
}

/// The run-row detail for `RUNNER_UNAVAILABLE`: the same one sentence the
/// screens show ("Use example" says `runner_unavailable`), so the run row
/// never shows a bare code when no method can run. `why` is the probe's
/// sentence (`methods_cannot_run_here` in `sandbox::config`, read ONCE per
/// [`classify`] and passed to [`classify_with`]); the fallback stands in
/// when it is somehow absent.
fn runner_unavailable_detail(why: Option<&str>) -> String {
    format!(
        "Methods cannot run yet: {}",
        why.unwrap_or("the method runner is not available")
    )
}

/// Classify every selected method (train: the provider's eligibility verdict
/// + the env entry; reuse: asset verification + the env entry) into the plan
/// list — DEC-15's replay of the screens' one judgement; a runnable method
/// with no published environment is `cannot_run` + `ENV_UNKNOWN` at the env
/// resolution layer and `ENV_IMAGE_MISSING` from the eligibility stage
/// (TEST-EE-06: the screens' verdict and the run row now carry the SAME code
/// — the stage runs before this branch, so the CannotRun arm is what its
/// rows take; the ENV_UNKNOWN arm stays the defensive backstop).
///
/// The method list is read only here, through `list` (the environment of a
/// train plan is the host-arch entry, `host`; a reuse plan's is the saved
/// model's own record, which the list only describes — [`super::envimage`]).
#[allow(clippy::too_many_arguments)]
fn classify(
    mode: super::types::TxrRunMode,
    method_ids: &[String],
    assets: &[super::types::TxrModelAsset],
    inventory: &crate::modules::method_catalogue::types::InventoryEligibilityRequest,
    config: &RunConfig,
    list: &MethodList,
    host: Option<envmanifest::EnvArch>,
) -> Result<Vec<MethodPlan>, AppError> {
    // The runner-unavailable sentence, read ONCE per classify (the boot
    // flags' OnceLocks; never a per-method `wsl.exe` spawn), then passed to
    // BOTH the eligibility stage and the row detail — the same words, so
    // the screens' verdict and the run row can never disagree. On
    // Linux/macOS this is `None`, so the eligibility stage never emits the
    // code.
    classify_with(
        mode,
        method_ids,
        assets,
        inventory,
        config,
        list,
        host,
        crate::modules::sandbox::config::methods_cannot_run_here().as_deref(),
    )
}

/// [`classify`] with the runner sentence INJECTED — the testable variant
/// (classify reads the boot probe's sentence ONCE and passes it here; tests
/// drive `Some`/`None` without setting the process-wide flags).
#[allow(clippy::too_many_arguments)]
fn classify_with(
    mode: super::types::TxrRunMode,
    method_ids: &[String],
    assets: &[super::types::TxrModelAsset],
    inventory: &crate::modules::method_catalogue::types::InventoryEligibilityRequest,
    config: &RunConfig,
    list: &MethodList,
    host: Option<envmanifest::EnvArch>,
    runner_unavailable_why: Option<&str>,
) -> Result<Vec<MethodPlan>, AppError> {
    let _ = config;
    let mut plans = Vec::new();
    match mode {
        super::types::TxrRunMode::Train => {
            let verdicts = eligibility::eligibility_with_runner(
                list,
                &EligibilityRequest::Inventory {
                    inventory: inventory.clone(),
                },
                runner_unavailable_why,
            );
            let by_id: std::collections::HashMap<
                &str,
                &crate::modules::method_catalogue::types::MethodEligibility,
            > = verdicts
                .methods
                .iter()
                .map(|m| (m.id.as_str(), m))
                .collect();
            for id in method_ids {
                let facts = list.method(id).expect("checked at start");
                // A retired method has no verdict (the engine leaves it out):
                // the run refuses it with the plain "not runnable" reason.
                let Some(verdict) = by_id.get(id.as_str()) else {
                    plans.push(MethodPlan {
                        method_id: id.clone(),
                        label: facts.id.clone(),
                        version: facts.version.clone(),
                        group: facts.group.as_str().to_string(),
                        min_draws: facts.min_draws,
                        env: None,
                        target: RunTarget::TrainMethod,
                        cannot_run: true,
                        reason: Some(TxrRunReason::from_catalogue(
                            crate::modules::method_catalogue::types::ReasonCode::NotRunnable,
                            "not runnable",
                        )),
                    });
                    continue;
                };
                let plan = match verdict.status {
                    EligibilityStatus::CannotRun => {
                        // The verdict's first reason is the row's one reason
                        // (the eligibility stage pushes ENV_IMAGE_MISSING
                        // first for a method with no published environment —
                        // the SAME fact this branch used to discover itself
                        // and report as ENV_UNKNOWN; one vocabulary now, the
                        // screens' verdict and the run row agree, CONS-EE-10 —
                        // and RUNNER_UNAVAILABLE first when no method can
                        // run at all, with its own detail).
                        let reason = verdict
                            .reasons
                            .first()
                            .map(|r| {
                                if r.code
                                    == crate::modules::method_catalogue::types::ReasonCode::EnvImageMissing
                                {
                                    TxrRunReason::from_catalogue(
                                        r.code,
                                        format!("no published environment for method {id:?}"),
                                    )
                                } else if r.code
                                    == crate::modules::method_catalogue::types::ReasonCode::RunnerUnavailable
                                {
                                    TxrRunReason::from_catalogue(
                                        r.code,
                                        runner_unavailable_detail(runner_unavailable_why),
                                    )
                                } else {
                                    TxrRunReason::from_catalogue(r.code, reason_line(r))
                                }
                            })
                            .unwrap_or_else(|| {
                                TxrRunReason::from_catalogue(
                                    crate::modules::method_catalogue::types::ReasonCode::NotRunnable,
                                    "not runnable",
                                )
                            });
                        MethodPlan {
                            method_id: id.clone(),
                            label: facts.id.clone(),
                            version: facts.version.clone(),
                            group: facts.group.as_str().to_string(),
                            min_draws: facts.min_draws,
                            env: None,
                            target: RunTarget::TrainMethod,
                            cannot_run: true,
                            reason: Some(reason),
                        }
                    }
                    EligibilityStatus::CanRun | EligibilityStatus::CanRunSome => {
                        match host.and_then(|arch| list.env_for_arch(id, arch)) {
                            Some(entry) => MethodPlan {
                                method_id: id.clone(),
                                label: facts.id.clone(),
                                version: facts.version.clone(),
                                group: facts.group.as_str().to_string(),
                                min_draws: facts.min_draws,
                                env: Some(super::envimage::PlanEnv::from_list(
                                    entry,
                                    list.base_artifact_for(entry),
                                    list.sequence,
                                )),
                                target: RunTarget::TrainMethod,
                                cannot_run: false,
                                reason: None,
                            },
                            None => MethodPlan {
                                method_id: id.clone(),
                                label: facts.id.clone(),
                                version: facts.version.clone(),
                                group: facts.group.as_str().to_string(),
                                min_draws: facts.min_draws,
                                env: None,
                                target: RunTarget::TrainMethod,
                                cannot_run: true,
                                reason: Some(TxrRunReason::from_engine(
                                    EngineReasonCode::EnvUnknown,
                                    format!("no published environment for method {id:?}"),
                                )),
                            },
                        }
                    }
                };
                plans.push(plan);
            }
        }
        super::types::TxrRunMode::Reuse => {
            for asset in assets {
                let facts = list.method(&asset.method_id).expect("checked at start");
                let plan = |env: Option<super::envimage::PlanEnv>, reason: Option<TxrRunReason>| {
                    MethodPlan {
                        method_id: asset.model_id.clone(),
                        label: asset.method_id.clone(),
                        version: fact_version(facts, asset),
                        group: facts.group.as_str().to_string(),
                        min_draws: facts.min_draws,
                        env,
                        target: RunTarget::ReuseModel {
                            asset: asset.clone(),
                        },
                        cannot_run: reason.is_some(),
                        reason,
                    }
                };
                // The image the model was trained in (its recorded files —
                // never the list's current entry). A record for the other
                // chip type, or one that names no file, is refused here,
                // before any download; the other models still run.
                let env = match super::envimage::resolve_recorded(
                    &list.images,
                    host,
                    asset,
                    envmanifest::EnvLanguage::from_catalogue(&facts.language),
                ) {
                    Ok(env) => env,
                    Err(refusal) => {
                        plans.push(plan(None, Some(refusal.reason(asset))));
                        continue;
                    }
                };
                // The verify-before-bind gate (CONS-EE-6): a tampered asset
                // dir is refused BEFORE any spawn.
                if let Err(e) = crate::modules::sandbox::stack::verify_model_tree(
                    Path::new(&asset.host_dir),
                    &asset.tree_sha256,
                ) {
                    plans.push(plan(
                        Some(env),
                        Some(TxrRunReason {
                            code: e.error_code().to_string(),
                            detail: e.to_string(),
                        }),
                    ));
                    continue;
                }
                // The facts the model was trained with (a model that kept
                // none runs only at its own catalogue version); the plan's
                // group and draw rule are those facts', not the current row's.
                match envmanifest::reuse_facts_for(
                    &list.catalogue,
                    &asset.method_id,
                    &asset.method_version,
                    asset.method_facts.as_ref(),
                ) {
                    Ok(model_facts) => {
                        let mut p = plan(Some(env), None);
                        p.group = model_facts.group.as_str().to_string();
                        p.min_draws = model_facts.min_draws;
                        plans.push(p);
                    }
                    Err(refusal) => plans.push(plan(
                        Some(env),
                        Some(TxrRunReason::from_catalogue(
                            crate::modules::method_catalogue::types::ReasonCode::NotRunnable,
                            refusal.detail(),
                        )),
                    )),
                }
            }
        }
    }
    Ok(plans)
}

fn fact_version(facts: &Method, asset: &super::types::TxrModelAsset) -> String {
    if asset.method_version.is_empty() {
        facts.version.clone()
    } else {
        asset.method_version.clone()
    }
}

/// Insert the classified rows: queued → `waiting` (with the manifest's
/// `bytes_total` — the F counter's denominator), cannot-run → the row with its
/// reason (INV-2 — the verdict is IN the record from the first read).
async fn persist_plans(
    repo: &TxrRepository,
    run_id: Uuid,
    plans: &[MethodPlan],
) -> Result<(), AppError> {
    for plan in plans {
        let new = NewMethod {
            id: Uuid::new_v4(),
            run_id,
            method_id: plan.method_id.clone(),
            label: plan.label.clone(),
            version: plan.version.clone(),
            group: plan.group.clone(),
            state: if plan.cannot_run {
                TxrMethodState::CannotRun
            } else {
                TxrMethodState::Waiting
            },
            bytes_total: plan.env.as_ref().and_then(|e| e.layer_size),
        };
        let _ = repo.insert_method(&new).await?;
        if let Some(reason) = plan.reason.clone() {
            let patch = MethodPatch {
                reason: Some(reason),
                ..Default::default()
            };
            // The reason patch writes only the reason columns; the state is
            // already `cannot_run` from the insert.
            let _ = repo.patch_method(run_id, &plan.method_id, &patch).await?;
        }
    }
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// drive_run — the detached task + finalize
// ─────────────────────────────────────────────────────────────────────────────

/// The drive task: set the run `running`, drive every queued method through
/// the lanes, then finalize. The finally-arms: deregister the drive + restore
/// the global cap (the run row's terminal state is written by the body — a
/// never-terminal drive is the boot reconcile's `INTERRUPTED`).
async fn drive_run(drive: Arc<RunDrive>, prepared: Arc<PreparedRun>) {
    let run_id = drive.run_id;
    if let Err(e) = run_drive_body(&drive, &prepared).await {
        tracing::error!(%run_id, error = %e, "execution engine run drive failed");
        // The body's finally-arm: a body error (a failed DB write, a finalize
        // failure) must not leave a live-state row behind for the boot
        // reconcile to find at the NEXT restart — terminalize here, with the
        // error in the record (INV-2). `finish_run`'s guarded UPDATE makes
        // this a no-op on a run that already turned terminal mid-body.
        let counts = drive
            .repo
            .method_counts(run_id)
            .await
            .unwrap_or(TxrRunCounts {
                finished: 0,
                failed: 0,
                stopped: 0,
                skipped: 0,
                cannot_run: 0,
                running: 0,
                downloading: 0,
                waiting: 0,
            });
        let elapsed = drive
            .repo
            .get_run(run_id)
            .await
            .ok()
            .flatten()
            .and_then(|r| r.started_at)
            .map(|s| (Utc::now() - s).num_seconds().max(0) as u64)
            .unwrap_or(0);
        let _ = drive
            .repo
            .finish_run(
                run_id,
                TxrRunStatus::Failed,
                elapsed,
                &counts,
                false,
                Some(e.to_string()),
            )
            .await;
    }
    unregister_drive(run_id);
    let guard = {
        let mut g = drive.cap_guard.lock().unwrap_or_else(|e| e.into_inner());
        g.take()
    };
    if let Some(guard) = guard {
        guard.restore(&drive.pool, drive.owner, run_id).await;
    }
}

async fn run_drive_body(
    drive: &Arc<RunDrive>,
    prepared: &Arc<PreparedRun>,
) -> Result<(), AppError> {
    let repo = &drive.repo;
    repo.set_run_status(drive.run_id, TxrRunStatus::Running, Some(Utc::now()))
        .await?;
    drive.broadcast_status(TxrRunStatus::Running).await;
    drive
        .append_log(
            None,
            &format!("run {} started", &drive.dir.to_string_lossy()),
        )
        .await;

    let queued: Vec<&MethodPlan> = prepared.plans.iter().filter(|p| !p.cannot_run).collect();
    if queued.is_empty() {
        return finalize_run(drive).await;
    }

    let mut handles = Vec::with_capacity(queued.len());
    for plan in queued {
        let drive = drive.clone();
        let prepared = prepared.clone();
        let plan = clone_plan(plan);
        handles.push(tokio::spawn(run_method_via_lanes(drive, prepared, plan)));
    }
    for h in handles {
        let _ = h.await;
    }
    finalize_run(drive).await
}

fn clone_plan(plan: &MethodPlan) -> MethodPlan {
    // The per-method task owns its plan.
    MethodPlan {
        method_id: plan.method_id.clone(),
        label: plan.label.clone(),
        version: plan.version.clone(),
        group: plan.group.clone(),
        min_draws: plan.min_draws,
        env: plan.env.clone(),
        target: match &plan.target {
            RunTarget::TrainMethod => RunTarget::TrainMethod,
            RunTarget::ReuseModel { asset } => RunTarget::ReuseModel {
                asset: asset.clone(),
            },
        },
        cannot_run: plan.cannot_run,
        reason: plan.reason.clone(),
    }
}

/// The run finalize (ITEM-9 grows it with the estimate + the ingest-derived
/// `predictions_ready` refinement; the ITEM-8 skeleton finalizes on the rows'
/// terminal states):
/// - stopped by the user → `stopped` (EXAMPLE-EE-3);
/// - otherwise → `finished`, `predictions_ready = finished > 0`.
async fn finalize_run(drive: &RunDrive) -> Result<(), AppError> {
    // The `finishing → finished` step (PLAN ITEM-9): the terminal state is
    // BROADCAST in `finishing` before the final counts/elapsed/predictions-
    // ready land — the F header's spinner says "finishing" while the row's
    // last write runs (a crashed finalize leaves a `finishing` row the boot
    // reconcile fails as `INTERRUPTED`, TEST-EE-19's shape).
    drive
        .repo
        .set_run_status(drive.run_id, TxrRunStatus::Finishing, None)
        .await?;
    drive.broadcast_status(TxrRunStatus::Finishing).await;

    let counts = drive.repo.method_counts(drive.run_id).await?;
    let predictions_ready = counts.finished > 0;
    let run_stopped = *drive.run_stop.borrow();
    let status = if run_stopped {
        TxrRunStatus::Stopped
    } else {
        TxrRunStatus::Finished
    };
    let elapsed = drive
        .repo
        .get_run(drive.run_id)
        .await?
        .and_then(|r| r.started_at)
        .map(|s| (Utc::now() - s).num_seconds().max(0) as u64)
        .unwrap_or(0);
    drive
        .repo
        .finish_run(
            drive.run_id,
            status,
            elapsed,
            &counts,
            predictions_ready,
            None,
        )
        .await?;
    drive.broadcast_status(status).await;
    drive
        .append_log(None, &finalize_line(status, &counts))
        .await;
    drive.runtime.close_run(drive.run_id);
    Ok(())
}

fn finalize_line(status: TxrRunStatus, counts: &TxrRunCounts) -> String {
    match status {
        TxrRunStatus::Finished => format!(
            "run finished: {} done, {} failed, {} skipped, {} stopped, {} waiting, {} cannot run",
            counts.finished,
            counts.failed,
            counts.skipped,
            counts.stopped,
            counts.waiting,
            counts.cannot_run
        ),
        TxrRunStatus::Stopped => "stopped by the user".to_string(),
        _ => format!("run ended ({})", status.as_str()),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// The per-method drive: lanes → env → admission → execute → terminal
// ─────────────────────────────────────────────────────────────────────────────

/// The env phase's outcome (the caller patches the row terminal).
enum EnvPhase {
    Ready(EnvFacts),
    Failed(TxrRunReason),
    /// A user stop/skip; `skipped` selects the row's state (`skipped` vs
    /// `stopped` — stop-all + skip of a download turn `skipped`).
    UserStopped {
        skipped: bool,
    },
}

async fn run_method_via_lanes(drive: Arc<RunDrive>, prepared: Arc<PreparedRun>, plan: MethodPlan) {
    let method_id = plan.method_id.clone();
    let ctl = drive.method_control(&method_id);
    let mut stop_rx = ctl.stop.subscribe();
    let mut skip_rx = ctl.skip.subscribe();
    let mut run_stop_rx = drive.run_stop.clone();

    // Lane wait: the queue's first gate. A stop/skip observed here never runs
    // the method. PROV-EE-6's stop-all shape: a WAITING method turns `skipped`;
    // a per-method stop of a waiting method turns `stopped` + ABORTED; a skip
    // turns `skipped`.
    let _permit = loop {
        if *run_stop_rx.borrow() || *skip_rx.borrow() {
            drive.patch_terminal_skip(&method_id).await;
            return;
        }
        if *stop_rx.borrow() {
            drive
                .patch_terminal(
                    &method_id,
                    TxrMethodState::Stopped,
                    Some(TxrRunReason::from_engine(
                        EngineReasonCode::Aborted,
                        "stopped by the user",
                    )),
                )
                .await;
            return;
        }
        if let Some(p) = drive.lanes.try_acquire() {
            break p;
        }
        tokio::select! {
            _ = drive.lanes.when_free() => {}
            _ = stop_rx.changed() => {}
            _ = skip_rx.changed() => {}
            _ = run_stop_rx.changed() => {}
        }
    };

    // Env phase (the `downloading` state; a stop here cancels the download).
    let env_facts = match ensure_method_env(
        &drive,
        &plan,
        &mut stop_rx,
        &mut skip_rx,
        &mut run_stop_rx,
    )
    .await
    {
        EnvPhase::Ready(facts) => facts,
        EnvPhase::Failed(reason) => {
            drive
                .patch_terminal(&method_id, TxrMethodState::Failed, Some(reason))
                .await;
            return;
        }
        EnvPhase::UserStopped { skipped } => {
            let completion = if skipped {
                drive.patch_terminal_skip(&method_id).await
            } else {
                drive
                    .patch_terminal(
                        &method_id,
                        TxrMethodState::Stopped,
                        Some(TxrRunReason::from_engine(
                            EngineReasonCode::Aborted,
                            "stopped by the user",
                        )),
                    )
                    .await
            };
            let _ = completion;
            return;
        }
    };

    // Admission (DEC-3/4): the jobs row is the slot + the cancel registration
    // + the provenance record. `register_cancel` BEFORE the admit: a stop
    // racing the spawn is not lost (the provenance-verify discipline). The
    // receiver is KEPT from registration — never re-subscribed after the
    // Running patch — so a stop signalled while the row reads `running` is
    // already on this receiver (a later `cancel_receiver` pick-up can miss a
    // signal sent between the Running patch and the subscription, turning a
    // stop-all's `running → stopped` into a method that waits out its own
    // 30 s timeout — the runner's terminal-proof race).
    let job_id = Uuid::new_v4();
    let cancel = crate::modules::jobs::runtime::runtime().register_cancel(job_id);
    drive.record_job(&method_id, job_id);
    let label = drive
        .dir
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "run".to_string());
    let admitted = crate::modules::jobs::admission::admit_within(
        &drive.pool,
        job_id,
        drive.owner,
        "sandbox",
        &format!("{method_id} on {label}"),
        serde_json::json!({ "run_id": drive.run_id, "method_id": method_id }),
        None,
        crate::modules::jobs::admission::ADMISSION_WAIT,
        crate::modules::jobs::admission::ADMISSION_POLL,
    )
    .await;
    let job = match admitted {
        Ok(Some(job)) => job,
        Ok(None) => {
            // The detached wait budget expired with the pool still full — a
            // terminal, recorded refusal (never a silent skip; TEST-EE-13's
            // "returns the wait rather than dropping the run").
            let reason = TxrRunReason::from_engine(
                EngineReasonCode::SandboxUnavailable,
                format!(
                    "the compute pool stayed full for {}s",
                    crate::modules::jobs::admission::ADMISSION_WAIT.as_secs()
                ),
            );
            drive
                .patch_terminal(&method_id, TxrMethodState::Failed, Some(reason))
                .await;
            return;
        }
        Err(e) => {
            let reason = execution_failure_reason(&e);
            drive
                .patch_terminal(&method_id, TxrMethodState::Failed, Some(reason))
                .await;
            return;
        }
    };
    let _ = job;
    let patch = super::repository::MethodPatch {
        state: Some(TxrMethodState::Running),
        phase: Some(TxrPhase::Fit),
        job_id: Some(job_id),
        env_base_digest: Some(env_facts.base_digest.clone()),
        env_layer_digest: Some(env_facts.layer_digest.clone()),
        env_method_version: env_facts.image.method_version.clone(),
        env_arch: env_facts.image.arch.clone(),
        env_layer_tag: env_facts.image.layer_tag.clone(),
        env_base_tag: env_facts.image.base_tag.clone(),
        ..Default::default()
    };
    if let Err(e) = drive.patch(&method_id, patch).await {
        tracing::warn!(%method_id, error = %e, "execution engine: running patch failed");
    }

    // Execute (ITEM-9's seam), then the finally-shaped close: the admitted
    // jobs row is terminal on EVERY exit path (the provenance-verify
    // discipline — a running row holds a global slot forever).
    let (sink, mut sink_rx) = RunMethodSink::channel();
    // The drainer: the executor's log lines + progress frames land in
    // `txr_run_logs` + the SSE stream (the pane streams during the run); it
    // ends when the executor drops its `Arc<RunMethodSink>` (one channel is
    // one method's call sequence — per-method seq stays monotone).
    {
        let drive = drive.clone();
        let method_id = method_id.clone();
        tokio::spawn(async move {
            while let Some(msg) = sink_rx.recv().await {
                match msg {
                    SinkMessage::Line { stream, content } => {
                        drive
                            .append_log_as(Some(&method_id), stream, &content)
                            .await;
                    }
                    SinkMessage::Progress {
                        phase,
                        pct,
                        message,
                    } => {
                        drive
                            .broadcast_progress(&method_id, Some(phase), pct, message)
                            .await;
                        // The phase column follows the milestone frames (the
                        // fit/predict ticker); patch is a COALESCE step so the
                        // row's other fields keep their values.
                        let _ = drive
                            .patch(
                                &method_id,
                                MethodPatch {
                                    phase: Some(phase),
                                    ..Default::default()
                                },
                            )
                            .await;
                    }
                }
            }
        });
    }
    let ctx = super::orchestrator::MethodRunContext {
        run_id: drive.run_id,
        method_id: method_id.clone(),
        label: plan.label.clone(),
        version: plan.version.clone(),
        group: plan.group.clone(),
        min_draws: plan.min_draws,
        env: env_facts.clone(),
        job_id,
        cancel: cancel.clone(),
        config: drive.config.clone(),
        cpus: drive.cpus,
        train: prepared.train.clone(),
        predict: prepared.predict.clone(),
        predict_patients: prepared.predict_patients.clone(),
        run_dir: drive.dir.clone(),
        save_models: drive.config.save_models,
        target: match &plan.target {
            RunTarget::TrainMethod => RunTarget::TrainMethod,
            RunTarget::ReuseModel { asset } => RunTarget::ReuseModel {
                asset: asset.clone(),
            },
        },
        sink,
        list: drive.list.clone(),
        marker_plan: drive.marker_plan.clone(),
    };
    let outcome = drive.executor.execute(ctx).await;
    let failure = outcome.as_ref().err().map(|e| e.to_string());
    crate::modules::jobs::admission::close_slot(&drive.pool, job_id, failure.as_deref()).await;

    match outcome {
        Ok(outcome) => {
            let started = drive
                .repo
                .get_method(drive.run_id, &method_id)
                .await
                .ok()
                .flatten()
                .and_then(|m| m.started_at);
            let elapsed = started
                .map(|s| (Utc::now() - s).num_seconds().max(0) as u64)
                .unwrap_or(0);
            // qa-fixes2 ITEM-6 (R2-3): a finished TRAIN-mode method records
            // its measured seconds for the estimate calibration — the next
            // run's per-method estimate uses this app's own median. A reuse
            // run is excluded (its seconds are the predict half alone, and a
            // Files-mode reuse with a cohort carries that cohort in
            // `prepared.train` — the guard is the run's MODE, never the
            // presence of the train side); a record write failure is a warn,
            // never a method failure (the calibration is a display fact).
            //
            // crosschecked-chances: the flag marks whether this run's
            // measured seconds INCLUDE the cross-check folds — yes for a
            // train-mode "fitted" method (the executor cross-fits every
            // learning method), no for a fixed-rule method (its run cost did
            // not change). The estimate's train-mode median for a method
            // that learns reads this flag, so a pre-cross-check sample (flag
            // 0, written before it existed) never mixes into it.
            if outcome.state == TxrMethodState::Finished && prepared.mode == TxrRunMode::Train {
                if let Some(ms) = outcome.duration_ms {
                    let crosschecked = drive
                        .list
                        .catalogue
                        .method(&method_id)
                        .is_some_and(|m| m.fitted);
                    let sample = crate::modules::method_catalogue::calibration::TimingSample {
                        method_id: method_id.clone(),
                        measured_ms: ms,
                        patients: prepared.train.as_ref().map(|t| t.patients.len() as u32).unwrap_or(0),
                        cpus: drive.cpus,
                        crosschecked,
                    };
                    if let Err(e) = drive.repo.record_timing_sample(&sample, drive.run_id).await {
                        tracing::warn!(%method_id, error = %e, "execution engine: timing sample record failed");
                    }
                }
            }
            let patch = MethodPatch {
                state: Some(outcome.state),
                reason: outcome.reason.clone(),
                exit_code: outcome.exit_code,
                duration_ms: outcome.duration_ms,
                elapsed_secs: Some(elapsed),
                prob_source: outcome.prob_source,
                coverage_scored: outcome.coverage.as_ref().map(|c| c.scored),
                coverage_eligible: outcome.coverage.as_ref().map(|c| c.eligible),
                task: outcome.task,
                finished_at: Some(Utc::now()),
                model_out_digest: outcome.model.as_ref().map(|m| m.model_out_digest.clone()),
                model_dir: outcome.model.as_ref().map(|m| m.dir.clone()),
                trained_on_patients: outcome.model.as_ref().map(|m| m.trained_on_patients),
                size_bytes: outcome.model.as_ref().map(|m| m.size_bytes),
                own_auc: outcome.model.as_ref().and_then(|m| m.own_auc),
                markers_used: outcome.markers_used,
                ..Default::default()
            };
            if let Err(e) = drive.patch(&method_id, patch).await {
                tracing::warn!(%method_id, error = %e, "execution engine: terminal patch failed");
            }
            // The frames: method (already broadcast by patch) + the finished
            // column announcement + the engine line.
            if let (Some(ps), Some(cov)) = (&outcome.prob_source, &outcome.coverage) {
                let frame = super::types::TxrRunPredictionFrame {
                    method_id: method_id.clone(),
                    prob_source: ps.as_str().to_string(),
                    coverage_fraction: cov.fraction,
                    scored: cov.scored as u64,
                    eligible: cov.eligible as u64,
                };
                drive.runtime.broadcast(
                    drive.run_id,
                    super::types::TxrRunEvent::Prediction(frame).into(),
                );
            }
            match outcome.state {
                TxrMethodState::Finished => {
                    drive
                        .append_log(Some(&method_id), &format!("{method_id} done in {elapsed}s"))
                        .await;
                }
                TxrMethodState::Failed => {
                    let reason = outcome.reason.unwrap_or_else(|| {
                        TxrRunReason::from_engine(EngineReasonCode::PredictionInvalid, "failed")
                    });
                    drive
                        .append_log(
                            Some(&method_id),
                            &format!("{method_id} failed: {} — {}", reason.code, reason.detail),
                        )
                        .await;
                }
                TxrMethodState::Stopped => {
                    drive
                        .append_log(Some(&method_id), "stopped by the user")
                        .await;
                }
                _ => {}
            }
        }
        Err(e) => {
            let aborted = e.error_code() == EngineReasonCode::Aborted.as_str();
            let reason = execution_failure_reason(&e);
            let state = if aborted {
                TxrMethodState::Stopped
            } else {
                TxrMethodState::Failed
            };
            drive.patch_terminal(&method_id, state, Some(reason)).await;
        }
    }
}

/// One state transition to a terminal state + reason (the shared tail of the
/// stop/skip/fail arms).
impl RunDrive {
    async fn patch_terminal(
        &self,
        method_id: &str,
        state: TxrMethodState,
        reason: Option<TxrRunReason>,
    ) {
        let patch = MethodPatch {
            state: Some(state),
            reason,
            finished_at: Some(Utc::now()),
            ..Default::default()
        };
        if let Err(e) = self.patch(method_id, patch).await {
            tracing::warn!(%method_id, error = %e, "execution engine: terminal patch failed");
        }
        self.append_log(Some(method_id), &format!("{method_id} ended"))
            .await;
    }

    async fn patch_terminal_skip(&self, method_id: &str) {
        let patch = MethodPatch {
            state: Some(TxrMethodState::Skipped),
            finished_at: Some(Utc::now()),
            ..Default::default()
        };
        if let Err(e) = self.patch(method_id, patch).await {
            tracing::warn!(%method_id, error = %e, "execution engine: skip patch failed");
        }
        self.append_log(Some(method_id), "skipped").await;
    }
}

/// The percent of one env poll (PLAN 4, bug-download-messages 4): `None`
/// when the total is not a real size (0 or unknown) or the bytes have
/// passed it; otherwise the ratio clamped to 0..100 — never an over-100
/// read, never a percentage against a null/zero denominator.
fn env_progress_pct(bytes: u64, total: u64) -> Option<f64> {
    if total == 0 || bytes > total {
        return None;
    }
    Some(((bytes as f64 / total as f64) * 100.0).clamp(0.0, 100.0))
}

/// The frame message of one env poll (PLAN 2 + 4, audit round): the owner's
/// base/layer wording, or the waiting sentence of a later plan polling the
/// same artifact — the SHARED BASE's sentence ("the shared base") for a base
/// phase, the per-method layer's sentence for a layer phase.
fn env_frame_message(owner: bool, base_phase: bool, method_id: &str) -> String {
    if !owner {
        return if base_phase {
            ENV_PROGRESS_BASE_WAITING.to_string()
        } else {
            ENV_PROGRESS_WAITING.to_string()
        };
    }
    if base_phase {
        format!("{ENV_PROGRESS_BASE_MESSAGE_PREFIX}{method_id}")
    } else {
        format!("{ENV_PROGRESS_LAYER_MESSAGE_PREFIX}{method_id}")
    }
}

/// The env phase: `downloading` while the base + layer `ensure` run (blocking
/// on `spawn_blocking`), with the 500 ms status poll driving
/// `bytes_downloaded` → row patch + `method`/`progress` frames. Stops cancel
/// the in-flight download.
async fn ensure_method_env(
    drive: &RunDrive,
    plan: &MethodPlan,
    stop_rx: &mut watch::Receiver<bool>,
    skip_rx: &mut watch::Receiver<bool>,
    run_stop_rx: &mut watch::Receiver<bool>,
) -> EnvPhase {
    // The plan resolved both refs (the base included) once, at plan time:
    // nothing here reads the method list again.
    let env = match plan.env.as_ref() {
        Some(e) => e,
        None => {
            return EnvPhase::Failed(TxrRunReason::from_engine(
                EngineReasonCode::EnvUnknown,
                format!("no published environment for method {:?}", plan.method_id),
            ));
        }
    };
    let base = env.base.clone();
    let layer = env.layer.clone();
    let base_digest = base.digest.clone();
    let layer_digest = layer.digest.clone();
    let layer_id = layer.env_id.clone();
    let base_id = env.base_id.clone();
    let budget = crate::modules::sandbox::settings_cache::get(&drive.pool)
        .await
        .staging_budget();

    let size_words = match env.layer_size {
        Some(size) => format!("{} MB", size / (1024 * 1024)),
        None => "size not listed".to_string(),
    };
    let own_image = match &env.source {
        super::envimage::PlanEnvSource::SavedModel { .. } => "the saved model's own environment, ",
        super::envimage::PlanEnvSource::List { .. } => "",
    };
    drive
        .append_log(
            Some(&plan.method_id),
            &format!(
                "starting environment ({own_image}base {base_id}, layer {} {}, {size_words})",
                layer_id,
                env.describe(),
            ),
        )
        .await;
    // qa-fixes2 ITEM-6 (R2-4): the downloading state is a fact about a
    // FETCH, not about the env phase — a cache-hit phase (the layer is
    // already verified; `bytes_downloaded` stays 0) must not render a
    // "downloading" row and count it in the strip. The row's START still
    // marks the env phase's beginning (`started_at` — the Time column's
    // live-elapsed anchor), and the state patch is deferred until the
    // 500 ms poll sees bytes flowing (or a download in flight); the row
    // stays `waiting` (its pre-lane state — a cache hit turns `running` as
    // before).
    let start_patch = MethodPatch {
        phase: Some(TxrPhase::Env),
        started_at: Some(Utc::now()),
        ..Default::default()
    };
    if let Err(e) = drive.patch(&plan.method_id, start_patch).await {
        tracing::warn!(method_id = %plan.method_id, error = %e, "execution engine: env start patch failed");
    }
    let mut downloading_patched = false;
    let env_ensure = drive.env.clone();
    let env_poll = drive.env.clone();
    let base_r = base.clone();
    let layer_r = layer.clone();
    // The failure payload's identifying copies: the provider's error carries
    // neither the env id nor the source ref, and the orchestrator's one
    // failure line names both (bug-download-messages audit 5).
    let base_fail_r = base.clone();
    let layer_fail_r = layer.clone();
    let budget_c = budget;
    // This method's stop signal for both calls: a stop below sets it, so a
    // call still waiting (on another method's download of the same env)
    // never starts a download of its own afterwards.
    let stop = Arc::new(AtomicBool::new(false));
    let stop_c = stop.clone();
    let ensure_task = tokio::task::spawn_blocking(move || {
        let base_mount = env_ensure
            .ensure(&base_r, EnvKind::Base, budget_c, &stop_c)
            .map_err(|error| EnvEnsureFailure {
                env: base_fail_r,
                error,
            })?;
        let layer_mount = env_ensure
            .ensure(&layer_r, EnvKind::Layer, budget_c, &stop_c)
            .map_err(|error| EnvEnsureFailure {
                env: layer_fail_r,
                error,
            })?;
        Ok::<_, EnvEnsureFailure>((base_mount, layer_mount))
    });

    let mut last_bytes = 0u64;
    let mut last_state = crate::modules::sandbox::method_env::MethodEnvState::NotDownloaded;
    // Which artifact the last `last_bytes` belongs to (`None` = no poll yet):
    // the base→layer switch resets the counter (PLAN 2).
    let mut last_base_phase: Option<bool> = None;
    // Whether the env poll wrote a `bytes_total` that is NOT the layer size
    // (the base phase's `None` for an unlisted base size, or the base's own
    // size while the base downloads): the env phase's end then writes the
    // layer size back (the row's denominator is the LAYER's size whenever
    // the manifest names it, as on main — bug-download-messages 3).
    let mut bytes_total_dirty = false;
    let mut base_logged = false;
    let mut ensure_task_handle = ensure_task;
    let phase = loop {
        tokio::select! {
            biased;
            result = &mut ensure_task_handle => {
                match result {
                    Ok(Ok((_base_mount, _layer_mount))) => {
                        // The record: the pinned digests. ensure fetched
                        // exactly these (a download is hashed against them);
                        // a cache hit is verified against them by ensure on
                        // Linux, and on macOS and Windows by the run seam,
                        // which checks the bytes it hands to the guest
                        // (the macOS VM's clone, `wsl_run::ImageHold`).
                        break EnvPhase::Ready(EnvFacts {
                            base,
                            layer,
                            base_digest: base_digest.clone(),
                            layer_digest: layer_digest.clone(),
                            image: env.image.clone(),
                        });
                    }
                    Ok(Err(f)) => {
                        // The RAW machinery error goes to the app log only
                        // (bug-download-messages 1, audit 5: ONCE, at warn —
                        // info for a user stop — with the method id, the env
                        // id, the source ref and the code); the user-facing
                        // reason carries the code's plain detail.
                        log_env_failure(&plan.method_id, &f.env.env_id, &f.env.oci_ref, &f.error);
                        break EnvPhase::Failed(saved_model_env_failure(
                            plan,
                            env,
                            env_failure_reason(&f.error),
                        ));
                    }
                    Err(e) => break EnvPhase::Failed(execution_failure_reason(&AppError::internal_error(format!("env ensure task join: {e}")))),
                }
            }
            _ = tokio::time::sleep(ENV_POLL_INTERVAL) => {
                // The artifact being fetched right now: the shared base
                // first (its status is the row's while it is not Ready),
                // then the method's layer (bug-download-messages 2). The
                // denominator is `None` when the list does not name the
                // size (audit 8: the row is patched `None`, never a `Some(0)`
                // — "N MB" only in the UI, never "N of 0 MB").
                let base_st = env_poll.status(&base_id);
                let base_ready =
                    base_st.state == crate::modules::sandbox::method_env::MethodEnvState::Ready;
                let (env_id, digest, bytes, state, size_total, base_phase) = if base_ready {
                    let layer_st = env_poll.status(&layer_id);
                    (
                        &layer_id,
                        &layer_digest,
                        layer_st.bytes_downloaded,
                        layer_st.state,
                        env.layer_size,
                        false,
                    )
                } else {
                    (
                        &base_id,
                        &base_digest,
                        base_st.bytes_downloaded,
                        base_st.state,
                        env.base_size,
                        true,
                    )
                };
                // The deferred downloading patch (see above): only a real
                // fetch counts, base or layer. The row's `phase` follows
                // the state; the progress frames carry the env phase either
                // way.
                if !downloading_patched
                    && (bytes > 0
                        || state == crate::modules::sandbox::method_env::MethodEnvState::Downloading)
                {
                    downloading_patched = true;
                    let patch = MethodPatch {
                        state: Some(TxrMethodState::Downloading),
                        ..Default::default()
                    };
                    if let Err(e) = drive.patch(&plan.method_id, patch).await {
                        tracing::warn!(method_id = %plan.method_id, error = %e, "execution engine: downloading patch failed");
                    }
                }
                // One line per artifact (PLAN 4, audit round): the first plan
                // of this run that polls the artifact owns its counter; a
                // later plan shows no bytes and the waiting sentence until
                // the artifact is ready — and a NON-OWNER stays on the
                // non-owner path (never an owner-style "downloading {method}"
                // line, never a bytes patch of the shared counter, even from
                // a `Ready` entry).
                let owner = drive.claim_env_progress(env_id, digest, &plan.method_id);
                if !owner {
                    if state == crate::modules::sandbox::method_env::MethodEnvState::Downloading {
                        drive
                            .broadcast_progress(
                                &plan.method_id,
                                Some(TxrPhase::Env),
                                None,
                                Some(env_frame_message(false, base_phase, &plan.method_id)),
                            )
                            .await;
                    }
                } else if (state == crate::modules::sandbox::method_env::MethodEnvState::Downloading
                    || bytes > 0)
                    && (bytes != last_bytes
                        || state != last_state
                        || last_base_phase != Some(base_phase))
                {
                    // The owner's counter. The reset happens here — on the
                    // base→layer switch and whenever the counter drops (a
                    // new claim's counter): the new value is taken as the
                    // baseline, so a jump or a drop between polls is never
                    // rendered as a delta (PLAN 2). A cache hit or a queued
                    // artifact (Ready with no bytes) sends NOTHING — no
                    // frame on the first tick or on the base→layer switch
                    // unless a download is in flight or bytes flowed (audit
                    // 3, as on main).
                    last_base_phase = Some(base_phase);
                    last_bytes = bytes;
                    last_state = state;
                    // The env poll's denominator is the artifact it is
                    // showing: the base's (or NULL for an unlisted base size)
                    // while the base is not ready, the layer's size once the
                    // base is. A write that is not the layer's own size marks
                    // the row dirty for the env phase's end restore.
                    if size_total != env.layer_size {
                        bytes_total_dirty = true;
                    }
                    let patch = MethodPatch {
                        bytes_downloaded: Some(bytes),
                        bytes_total: size_total,
                        // An unknown size is written as NULL (audit 8) — never
                        // a `Some(0)`: the F row reads "N MB" only, and the
                        // row's denominator is never a fabricated zero.
                        bytes_total_null: size_total.is_none(),
                        ..Default::default()
                    };
                    if let Err(e) = drive.patch(&plan.method_id, patch).await {
                        tracing::warn!(method_id = %plan.method_id, error = %e, "execution engine: byte patch failed");
                    }
                    // The percentage is sent only when the total is a real
                    // size and the bytes have not passed it (PLAN 4):
                    // otherwise no percentage, never an over-100 read.
                    let pct = env_progress_pct(bytes, size_total.unwrap_or(0));
                    drive
                        .broadcast_progress(
                            &plan.method_id,
                            Some(TxrPhase::Env),
                            pct,
                            Some(env_frame_message(true, base_phase, &plan.method_id)),
                        )
                        .await;
                }
                // The base download's own line: the line lands ONCE per env
                // phase when the base turns ready (the provider's cache
                // makes later attempts instant).
                if !base_logged {
                    if base_st.state == crate::modules::sandbox::method_env::MethodEnvState::Ready {
                        base_logged = true;
                        drive
                            .append_log(
                                Some(&plan.method_id),
                                &format!("base environment {base_id} ready"),
                            )
                            .await;
                    }
                }
            }
            _ = run_stop_rx.changed() => {
                // A stop-all signals BOTH the run stop AND this method's stop
                // flag — the run-stop arm must win over the per-method stop
                // arm, or the two in-flight downloads would turn into
                // different states nondeterministically. PROV-EE-6's stop-all
                // typing: waiting/downloading methods turn `skipped`; a
                // PER-METHOD stop (stop flag alone, no run stop, no skip) is
                // the one `stopped` + ABORTED shape. (`biased;` above gives
                // exactly this priority.)
                cancel_env(&env_poll, &stop, (&base_id, &base.digest), (&layer_id, &layer.digest));
                break EnvPhase::UserStopped { skipped: true };
            }
            _ = skip_rx.changed() => {
                cancel_env(&env_poll, &stop, (&base_id, &base.digest), (&layer_id, &layer.digest));
                break EnvPhase::UserStopped { skipped: true };
            }
            _ = stop_rx.changed() => {
                cancel_env(&env_poll, &stop, (&base_id, &base.digest), (&layer_id, &layer.digest));
                break EnvPhase::UserStopped { skipped: false };
            }
        }
    };

    // The env phase is over. The row's `bytes_total` is the LAYER's size
    // whenever the manifest names it — the insert's value for a cache hit
    // (the poll wrote nothing), or written back here when the poll showed
    // the base phase's denominator (the base size, or NULL for an unlisted
    // base size — the honest "size unknown" while the BASE is on screen).
    // A NULL may therefore be observed only DURING the base phase; once the
    // env phase ends (ready, failed or stopped) the layer size is the
    // row's, as on main (bug-download-messages 3).
    if bytes_total_dirty {
        if let Some(layer_size) = env.layer_size {
            let patch = MethodPatch {
                bytes_total: Some(layer_size),
                bytes_total_null: false,
                ..Default::default()
            };
            if let Err(e) = drive.patch(&plan.method_id, patch).await {
                tracing::warn!(method_id = %plan.method_id, error = %e, "execution engine: env end byte total restore failed");
            }
        }
    }
    // A stopped env phase left the ensure task to unwind itself (the cancel
    // was issued; the attempt's worker joins within the provider's own
    // CANCEL_JOIN_TIMEOUT) — the task handle is dropped, its result never
    // read, which is the honest post-cancel state.
    // The one-line-per-artifact claims are released either way: this plan's
    // env phase is over. The claim survives while another plan of this run
    // still watches the artifact (a waiting plan never becomes the owner
    // mid-download — deterministic), and is dropped when the last watcher
    // leaves, so the artifact's next attempt is claimed fresh.
    drive.release_env_progress(&base_id, &base_digest, &plan.method_id);
    drive.release_env_progress(&layer_id, &layer_digest, &plan.method_id);
    phase
}

/// A saved model's environment that could not be had (offline and not
/// cached, gone from the registry, bytes that do not match the record): the
/// provider's code stays, and the detail says which model and environment
/// version it was (the user's decision: that model is refused, the others
/// run). A train run's failure is returned as it is.
fn saved_model_env_failure(
    plan: &MethodPlan,
    env: &super::envimage::PlanEnv,
    reason: TxrRunReason,
) -> TxrRunReason {
    if !matches!(env.source, super::envimage::PlanEnvSource::SavedModel { .. }) {
        return reason;
    }
    let what = if reason.code == "ENV_VERIFY_FAILED" {
        "the downloaded environment does not match the model's record"
    } else {
        "that environment could not be downloaded: connect and run again"
    };
    // The environment's version when the record has it, else the model's
    // recorded method version (a model saved before the image facts were
    // kept).
    let version = env
        .image
        .method_version
        .clone()
        .unwrap_or_else(|| plan.version.clone());
    TxrRunReason {
        detail: format!(
            "This saved model was trained with {} {version}; {what}",
            plan.label,
        ),
        code: reason.code,
    }
}

/// Stop a method's env phase: its calls' stop signal first (a call still
/// waiting returns cancelled and never starts a download), then a cancel of
/// this method's own two files (fire-and-forget:
/// the provider's cancel joins the worker on its own thread and bounds
/// itself; the drive must not block up to 30 s on the async side). A
/// download of another file of the same env (another saved model's) goes on.
fn cancel_env(
    env: &Arc<dyn EnvProvider>,
    stop: &Arc<AtomicBool>,
    base: (&str, &str),
    layer: (&str, &str),
) {
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    let env = env.clone();
    let (base_id, base_digest) = (base.0.to_string(), base.1.to_string());
    let (layer_id, layer_digest) = (layer.0.to_string(), layer.1.to_string());
    tokio::task::spawn_blocking(move || {
        env.cancel(&base_id, &base_digest);
        env.cancel(&layer_id, &layer_digest);
    });
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests — TEST-EE-01 note (b)'s RunRuntime half lives in runtime.rs; the
// in-crate pins here are the item's own unit half of TEST-EE-06 (run-start
// classification), TEST-EE-12/13/17's loopback-free halves (lane cap, enqueue
// stop/skip, env failure typing, admission finally-shape) over the module +
// merged chains with scripted fixtures (TESTS.md note (bb) precedent).
// ─────────────────────────────────────────────────────────────────────────────

/// Engine fixtures that other modules' tests drive: the REAL train executor
/// over a scripted sandbox, with the context the drive builds. Another
/// module's tests exercise the engine path through this, so the engine's own
/// tests do not depend on that module.
#[cfg(test)]
pub(crate) mod test_support {
    use super::tests::{
        executor_ctx, make_method_dirs, merged_pool, test_data_dir, FakeStackRunSeam,
    };
    use super::*;

    /// One planned method of [`train_with_scripted_sandbox`].
    pub(crate) struct ScriptedMethod {
        pub method_id: String,
        /// Whether the plan's target is a train call (`RunTarget::TrainMethod`).
        pub train_target: bool,
        /// The plan's `cannot_run` flag and reason (`classify`).
        pub cannot_run: bool,
        pub reason: Option<TxrRunReason>,
        /// The plan's `min_draws` (the context's).
        pub min_draws: u32,
        /// [`call_bundle_preflight`] over the call's context.
        pub preflight: Result<(), bundle::BundleError>,
        /// The real executor's verdict.
        pub outcome: MethodOutcome,
        /// The scripted sandbox's calls, in order.
        pub calls: Vec<MethodRunMode>,
    }

    /// The prepared canonical sides + every planned method's run.
    pub(crate) struct ScriptedTrainRun {
        pub train: Option<Arc<CanonicalBundle>>,
        pub predict: Option<Arc<CanonicalBundle>>,
        pub methods: Vec<ScriptedMethod>,
    }

    /// Prepare a train request through the run's own `prepare_run`, then run
    /// every planned method through the real `StackMethodExecutor::execute`
    /// with the context `run_method` builds (the plan's `min_draws`, the run
    /// config, the detected CPU count, the prepared sides) and a scripted
    /// sandbox. A plan the host cannot run (no published env) is still
    /// executed — the bundle stage and the calls do not depend on the env —
    /// and its `cannot_run` facts are reported.
    pub(crate) async fn train_with_scripted_sandbox(
        req: &CreateRunRequest,
        data_dir: &str,
    ) -> ScriptedTrainRun {
        assert_eq!(
            req.mode,
            crate::modules::execution_engine::types::TxrRunMode::Train,
            "a train request"
        );
        let _g = rootfs::scoped_data_root(test_data_dir(data_dir));
        let prepared = prepare_run(
            &req.input,
            &req.config,
            req.mode,
            &req.method_ids,
            &req.model_ids,
        )
        .expect("the request prepares");
        let pool = merged_pool().await;
        let mut methods = Vec::new();
        for plan in &prepared.plans {
            let facts = crate::modules::method_list::builtin().method(&plan.method_id).expect("a catalogue method");
            let seam = FakeStackRunSeam::new();
            let exec = StackMethodExecutor::with_seam(pool.clone(), seam.clone());
            let run_dir = rootfs::data_root().join(&plan.method_id);
            make_method_dirs(&run_dir, &plan.method_id);
            let (mut ctx, _cancel) = executor_ctx(
                &run_dir,
                &plan.method_id,
                prepared.train.clone(),
                prepared.predict.clone(),
                prepared.predict_patients.clone(),
                req.config.save_models,
                match &plan.target {
                    RunTarget::TrainMethod => RunTarget::TrainMethod,
                    RunTarget::ReuseModel { asset } => RunTarget::ReuseModel {
                        asset: asset.clone(),
                    },
                },
            );
            ctx.label = plan.label.clone();
            ctx.version = plan.version.clone();
            ctx.group = plan.group.clone();
            ctx.min_draws = plan.min_draws;
            ctx.config = req.config.clone();
            ctx.cpus = detect_cpus();
            let preflight = call_bundle_preflight(&ctx, facts).expect("a train call's context");
            let outcome = exec.execute(ctx).await.expect("an executor verdict");
            let calls = seam
                .calls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .map(|c| c.mode)
                .collect();
            methods.push(ScriptedMethod {
                method_id: plan.method_id.clone(),
                train_target: matches!(plan.target, RunTarget::TrainMethod),
                cannot_run: plan.cannot_run,
                reason: plan.reason.clone(),
                min_draws: plan.min_draws,
                preflight,
                outcome,
                calls,
            });
        }
        ScriptedTrainRun {
            train: prepared.train,
            predict: prepared.predict,
            methods,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::modules::execution_engine::predictions;
    use crate::modules::execution_engine::repository::TxrRepository;
    use crate::modules::execution_engine::types::{
        self, CreateRunRequest, RunConfig, TxrEndpoint, TxrMethodEnv, TxrRunFileNames, TxrRunInput,
        TxrRunInputSummary, TxrRunMode, TxrTask,
    };
    use crate::modules::file_validator::types::{ParsedTable, ParsedTableSource, TableFormat};
    use crate::modules::sandbox::method_env::{EnvKind, MethodEnvState};
    use sqlx::sqlite::SqlitePoolOptions;
    use sqlx::SqlitePool;

    /// The run-row detail for `RUNNER_UNAVAILABLE` (the first reason the
    /// eligibility stage pushes when no method can run): the probe's
    /// sentence, read once per classify — same words the screens and "Use
    /// example" show, so the row never carries a bare code.
    #[test]
    fn runner_unavailable_detail_carries_the_probe_sentence() {
        assert_eq!(
            runner_unavailable_detail(Some("WSL 2 is not installed")),
            "Methods cannot run yet: WSL 2 is not installed"
        );
        // Defensive: when the sentence is somehow absent the detail still
        // reads as a sentence.
        assert_eq!(
            runner_unavailable_detail(None),
            "Methods cannot run yet: the method runner is not available"
        );
    }

    /// [`classify_with`]'s runner sentence: with `Some`, EVERY train plan is
    /// `cannot_run` with `RUNNER_UNAVAILABLE` and the SAME sentence as its
    /// detail — including a published-env method that would otherwise queue
    /// (`landmark-cox-current`) and one that is env-missing (`jm-mem-lq`:
    /// the runner fact is the first reason, so the plan's one detail line is
    /// the runner sentence, never the env one). The real fixtures (the
    /// cohort file + the real provider engines) and an INJECTED `Some` —
    /// the process-wide boot flags are never touched.
    #[test]
    fn classify_with_an_injected_runner_sentence_marks_every_plan_cannot_run() {
        let req = cohort_run_request(&["landmark-cox-current", "jm-mem-lq"], 2, false);
        let list = &crate::modules::method_list::builtin();
        let canonical = canonicalize_run(list, &req.input, &req.config, TxrRunMode::Train)
            .expect("the cohort fixture file validates");
        let plans = classify_with(
            TxrRunMode::Train,
            &req.method_ids,
            &req.model_ids,
            &canonical.validated.inventory,
            &req.config,
            list,
            envmanifest::EnvArch::host(),
            Some("the method runner did not start"),
        )
        .expect("classify");
        assert_eq!(plans.len(), 2, "both selected methods get a plan");
        let by_id: std::collections::HashMap<_, _> = plans
            .iter()
            .map(|p| (p.method_id.as_str(), p))
            .collect();
        for id in ["landmark-cox-current", "jm-mem-lq"] {
            let plan = by_id[id];
            assert!(plan.cannot_run, "{id}");
            let reason = plan.reason.as_ref().expect("a reason");
            assert_eq!(reason.code, "RUNNER_UNAVAILABLE", "{id}");
            assert_eq!(
                reason.detail,
                "Methods cannot run yet: the method runner did not start",
                "{id}: the row's detail is the injected sentence"
            );
            assert!(plan.env.is_none(), "{id}: no env entry on a cannot-run plan");
        }
    }

    // ── fixture tables (the board shape: four outcome columns, one marker
    //    with a baseline + two on-treatment draws per patient) ──────────────

    fn table(columns: &[&str], rows: &[&[&str]]) -> ParsedTable {
        ParsedTable {
            source: ParsedTableSource {
                name: "fixture.csv".to_string(),
                format: TableFormat::Csv,
            },
            header_row: 1,
            columns: columns.iter().map(|c| c.to_string()).collect(),
            rows: rows
                .iter()
                .map(|r| r.iter().map(|c| Some(c.to_string())).collect())
                .collect(),
        }
    }

    fn patients_table() -> ParsedTable {
        table(
            &["patient_id", "pfs_days", "pfs_event", "os_days", "os_event"],
            &[
                &["P1", "100", "1", "140", "0"],
                &["P2", "60", "1", "60", "1"],
                &["P3", "200", "0", "200", "0"],
                &["P4", "90", "1", "120", "0"],
                &["P5", "150", "0", "150", "0"],
                &["P6", "75", "1", "75", "1"],
            ],
        )
    }

    /// 6 patients × draws at days 0 (baseline), 28, 56 (on-treatment) — the
    /// 3-draw fixture the `min_draws: 3` method needs.
    fn measurements_table() -> ParsedTable {
        let mut rows = Vec::new();
        for p in 1..=6 {
            for (day, value) in [("0", "100"), ("28", "110"), ("56", "105")] {
                rows.push(vec![
                    format!("P{p}"),
                    day.to_string(),
                    "14804-9".to_string(),
                    value.to_string(),
                    "U/L".to_string(),
                ]);
            }
        }
        let columns = vec![
            "patient_id".to_string(),
            "day".to_string(),
            "marker".to_string(),
            "value".to_string(),
            "unit".to_string(),
        ];
        ParsedTable {
            source: ParsedTableSource {
                name: "values.csv".to_string(),
                format: TableFormat::Csv,
            },
            header_row: 1,
            columns,
            rows: rows
                .into_iter()
                .map(|r| r.into_iter().map(Some).collect())
                .collect(),
        }
    }

    /// 30 patients (so each cross-fit fold's REST subset clears
    /// [`bundle::MIN_TRAINING_PATIENTS`] — 20 per fold — and every learned
    /// outcome of it is never warning-dropped) × 3 draws, all events strictly
    /// after the decision day. The survival times STRADDLE the 238-day
    /// look-ahead (110..=410), so the own-data AUC sees both label classes
    /// (event by h → 1, event-free beyond h → 0); a fixture with every time
    /// below h has no usable comparison pair (the engine's null-when-no-data
    /// rule).
    fn cohort_patients_table() -> ParsedTable {
        let mut rows = Vec::new();
        for i in 1..=30 {
            let id = format!("C{i:02}");
            let pfs = 100 + i * 10;
            let os = 120 + i * 10;
            rows.push(vec![
                id,
                (pfs as f64).to_string(),
                if i % 2 == 1 { "1" } else { "0" }.to_string(),
                (os as f64).to_string(),
                if i % 3 == 0 { "1" } else { "0" }.to_string(),
            ]);
        }
        let rows: Vec<Vec<&str>> = rows
            .iter()
            .map(|r| r.iter().map(|s| s.as_str()).collect())
            .collect();
        let rows_ref: Vec<&[&str]> = rows.iter().map(|r| r.as_slice()).collect();
        table(
            &["patient_id", "pfs_days", "pfs_event", "os_days", "os_event"],
            &rows_ref,
        )
    }

    fn cohort_measurements_table() -> ParsedTable {
        let mut rows = Vec::new();
        for i in 1..=30 {
            let id = format!("C{i:02}");
            for (day, value) in [("0", "100"), ("28", "110"), ("56", "105")] {
                rows.push(vec![
                    id.clone(),
                    day.to_string(),
                    "14804-9".to_string(),
                    value.to_string(),
                    "U/L".to_string(),
                ]);
            }
        }
        let columns = vec![
            "patient_id".to_string(),
            "day".to_string(),
            "marker".to_string(),
            "value".to_string(),
            "unit".to_string(),
        ];
        ParsedTable {
            source: ParsedTableSource {
                name: "values.csv".to_string(),
                format: TableFormat::Csv,
            },
            header_row: 1,
            columns,
            rows: rows
                .into_iter()
                .map(|r| r.into_iter().map(Some).collect())
                .collect(),
        }
    }

    /// The cohort run request: 30 patients, the drive-able methods' fixture.
    fn cohort_run_request(methods: &[&str], at_a_time: u32, save_models: bool) -> CreateRunRequest {
        CreateRunRequest {
            mode: TxrRunMode::Train,
            input: TxrRunInput {
                patients: Some(cohort_patients_table()),
                measurements: cohort_measurements_table(),
                predict_measurements: None,
                joins: Vec::new(),
                mapping: Vec::new(),
                keep_copies: true,
            },
            config: RunConfig {
                at_a_time,
                decision_day: 56.0,
                look_ahead_day: 238.0,
                save_models,
                ..Default::default()
            },
            method_ids: methods.iter().map(|s| s.to_string()).collect(),
            model_ids: Vec::new(),
            method_list_sequence: None,
        }
    }

    fn run_request(methods: &[&str], at_a_time: u32, keep_copies: bool) -> CreateRunRequest {
        CreateRunRequest {
            mode: TxrRunMode::Train,
            input: TxrRunInput {
                patients: Some(patients_table()),
                measurements: measurements_table(),
                predict_measurements: None,
                joins: Vec::new(),
                mapping: Vec::new(),
                keep_copies,
            },
            config: RunConfig {
                at_a_time,
                decision_day: 56.0,
                look_ahead_day: 238.0,
                ..Default::default()
            },
            method_ids: methods.iter().map(|s| s.to_string()).collect(),
            model_ids: Vec::new(),
            method_list_sequence: None,
        }
    }

    /// The full app chain (the jobs + sandbox settings tables the admission
    /// wrapper reads; the four module tables are a subset — the merged chain
    /// is the integration harness's template DB shape, TESTS.md note (bb)).
    pub(super) async fn merged_pool() -> SqlitePool {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("in-memory pool connects");
        sqlx::query!("PRAGMA foreign_keys = ON")
            .execute(&pool)
            .await
            .expect("foreign keys on");
        static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations-merged");
        MIGRATOR.run(&pool).await.expect("merged migrations apply");
        // The admission INSERT's `jobs.owner_id` is a FK into `users` (the
        // harness seeds users; the in-crate pool seeds one fixture user).
        sqlx::query!(
            "INSERT INTO users (id, username, email) VALUES (X'00000000000000000000000000000001', 'txr-fixture', 'txr-fixture@example.test')"
        )
        .execute(&pool)
        .await
        .expect("fixture user inserts");
        pool
    }

    /// The fixture owner (the seeded users row + every admission's owner_id).
    fn owner() -> Uuid {
        Uuid::from_u128(1)
    }

    /// The per-test app data root (under the worktree's gitignored `target/`
    /// — run dirs never touch the repo).
    pub(super) fn test_data_dir(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("target")
            .join("txr-execution-engine-item8")
            .join(name)
    }

    async fn wait_terminal(repo: &TxrRepository, run_id: Uuid) -> super::super::repository::RunRow {
        for _ in 0..500 {
            if let Some(r) = repo.get_run(run_id).await.expect("get_run") {
                let s = r.status().expect("status parses");

                if matches!(
                    s,
                    TxrRunStatus::Finished | TxrRunStatus::Failed | TxrRunStatus::Stopped
                ) {
                    return r;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("run {run_id} did not turn terminal");
    }

    // ── the scripted fixtures ──────────────────────────────────────────────

    #[derive(Clone, Copy)]
    enum EnvPolicy {
        Ready,
        Downloading { total: u64 },
        Fail { code: &'static str },
    }

    #[derive(Clone)]
    struct FakeEnv {
        inner: Arc<FakeEnvInner>,
    }

    struct FakeEnvInner {
        ensure_delay: Duration,
        policy: Mutex<std::collections::HashMap<String, EnvPolicy>>,
        progress: Mutex<std::collections::HashMap<String, (std::time::Instant, u64)>>,
        cancelled: Mutex<Vec<String>>,
        /// Every ref `ensure` was asked for, in order.
        requested: Mutex<Vec<EnvRef>>,
        /// The stop signal each `ensure` call got, by env id.
        stops: Mutex<Vec<(String, Arc<AtomicBool>)>>,
        /// Every `(env id, digest)` cancelled, in order.
        cancelled_files: Mutex<Vec<(String, String)>>,
    }

    impl FakeEnv {
        fn new(delay: Duration) -> Self {
            Self {
                inner: Arc::new(FakeEnvInner {
                    ensure_delay: delay,
                    policy: Mutex::new(std::collections::HashMap::new()),
                    progress: Mutex::new(std::collections::HashMap::new()),
                    cancelled: Mutex::new(Vec::new()),
                    requested: Mutex::new(Vec::new()),
                    stops: Mutex::new(Vec::new()),
                    cancelled_files: Mutex::new(Vec::new()),
                }),
            }
        }

        /// Whether the stop signal of every `ensure` call for `env_id` is set.
        fn stopped(&self, env_id: &str) -> Vec<bool> {
            self.inner
                .stops
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .filter(|(id, _)| id == env_id)
                .map(|(_, s)| s.load(Ordering::SeqCst))
                .collect()
        }

        fn cancelled_files(&self) -> Vec<(String, String)> {
            self.inner
                .cancelled_files
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        }

        fn requested(&self) -> Vec<EnvRef> {
            self.inner
                .requested
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        }

        fn set(&self, env_id: &str, policy: EnvPolicy) {
            self.inner
                .policy
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(env_id.to_string(), policy);
        }

        fn cancelled(&self) -> Vec<String> {
            self.inner
                .cancelled
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        }
    }

    fn ref_env_id(r: &EnvRef) -> String {
        // Every layer is a tag of one package now, so the ref no longer names
        // the env; the ref carries it.
        r.env_id.clone()
    }

    impl EnvProvider for FakeEnv {
        fn ensure(
            &self,
            r: &EnvRef,
            _kind: EnvKind,
            _deadline: Duration,
            stop: &Arc<AtomicBool>,
        ) -> Result<ProvidedMount, AppError> {
            self.inner
                .requested
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(r.clone());
            self.inner
                .stops
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((r.env_id.clone(), stop.clone()));
            let env_id = ref_env_id(r);
            let policy = self
                .inner
                .policy
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&env_id)
                .copied()
                .unwrap_or(EnvPolicy::Ready);
            self.inner
                .progress
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(env_id, (std::time::Instant::now(), 0));
            std::thread::sleep(self.inner.ensure_delay);
            match policy {
                EnvPolicy::Fail { code } => Err(AppError::new(
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    code,
                    "fixture download failed",
                )),
                EnvPolicy::Ready | EnvPolicy::Downloading { .. } => Ok(ProvidedMount {
                    mount_dir: PathBuf::from("/fixture-mount"),
                    digest: Some("a".repeat(64)),
                }),
            }
        }

        fn status(&self, env_id: &str) -> MethodEnvStatus {
            let policy = self
                .inner
                .policy
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(env_id)
                .copied()
                .unwrap_or(EnvPolicy::Ready);
            let mut progress = self
                .inner
                .progress
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let (started, bytes) = progress
                .get(env_id)
                .copied()
                .unwrap_or((std::time::Instant::now(), 0));
            let state = match policy {
                EnvPolicy::Fail { .. } => MethodEnvState::Failed,
                EnvPolicy::Ready => MethodEnvState::Ready,
                EnvPolicy::Downloading { total } => {
                    let mut now = bytes;
                    if now < total {
                        now = ((started.elapsed().as_secs_f64() * 64.0 * 1024.0) as u64).min(total);
                        progress.insert(env_id.to_string(), (started, now));
                    }
                    if now >= total {
                        MethodEnvState::Ready
                    } else {
                        MethodEnvState::Downloading
                    }
                }
            };
            MethodEnvStatus {
                env_id: env_id.to_string(),
                kind: EnvKind::Layer,
                state,
                bytes_downloaded: bytes,
                bytes_total: match policy {
                    EnvPolicy::Downloading { total } => Some(total),
                    _ => None,
                },
                digest: None,
                mounted: false,
                error: None,
            }
        }

        fn cancel(&self, env_id: &str, digest: &str) {
            self.inner
                .cancelled
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(env_id.to_string());
            self.inner
                .cancelled_files
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((env_id.to_string(), digest.to_string()));
        }
    }

    fn finish_outcome() -> MethodOutcome {
        MethodOutcome {
            state: TxrMethodState::Finished,
            reason: None,
            exit_code: Some(0),
            duration_ms: Some(42),
            prob_source: Some(TxrProbSource::Native),
            coverage: Some(TxrCoverage {
                scored: 6,
                eligible: 6,
                fraction: 1.0,
            }),
            task: Some(TxrTask::Pfs),
            model: Some(ProducedModelFacts {
                model_out_digest: "aa".repeat(32),
                dir: "/fixture/model".to_string(),
                trained_on_patients: 6,
                size_bytes: 1234,
                own_auc: Some(0.7),
            }),
            markers_used: None,
        }
    }

    struct FakeExecutor {
        sleep: Duration,
        runs: Arc<Mutex<Vec<String>>>,
        concurrency: Arc<AtomicUsize>,
        peak: Arc<AtomicUsize>,
        fail_code: Option<&'static str>,
        wait_for_cancel: bool,
    }

    impl FakeExecutor {
        fn new(sleep: Duration) -> Self {
            Self {
                sleep,
                runs: Arc::new(Mutex::new(Vec::new())),
                concurrency: Arc::new(AtomicUsize::new(0)),
                peak: Arc::new(AtomicUsize::new(0)),
                fail_code: None,
                wait_for_cancel: false,
            }
        }
    }

    #[async_trait]
    impl MethodExecutor for FakeExecutor {
        async fn execute(&self, ctx: MethodRunContext) -> Result<MethodOutcome, AppError> {
            self.runs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(ctx.method_id.clone());
            let now = self.concurrency.fetch_add(1, Ordering::SeqCst) + 1;
            let _ = self.peak.fetch_max(now, Ordering::SeqCst);
            if self.wait_for_cancel {
                // A method being stopped: the ITEM-9 executor observes the
                // admitted job's cancel channel.
                let mut cancel = ctx.cancel;
                tokio::select! {
                    _ = cancel.changed() => {}
                    _ = tokio::time::sleep(Duration::from_secs(30)) => {}
                }
                self.concurrency.fetch_sub(1, Ordering::SeqCst);
                if *cancel.borrow() {
                    return Err(AppError::new(
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                        "ABORTED",
                        "fixture: cancelled by the user",
                    ));
                }
                return Ok(finish_outcome());
            }
            tokio::time::sleep(self.sleep).await;
            self.concurrency.fetch_sub(1, Ordering::SeqCst);
            if let Some(code) = self.fail_code {
                return Err(AppError::new(
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    code,
                    "fixture execution failure",
                ));
            }
            Ok(finish_outcome())
        }
    }

    // ── the pure pieces (TEST-EE-12/13/17's loopback-free halves) ──────────

    #[test]
    fn lane_gate_holds_the_cap_and_applies_changes_from_the_next_admission() {
        let gate = LaneGate::new(2);
        let p1 = gate.try_acquire().expect("1st");
        let p2 = gate.try_acquire().expect("2nd");
        assert!(gate.try_acquire().is_none(), "third at cap → waits");
        assert_eq!(gate.active(), 2);

        // A mid-run lane raise admits the next method immediately.
        gate.set_lanes(3);
        let p3 = gate.try_acquire().expect("lane raise admits a new method");
        // A lowering never revokes a held permit.
        gate.set_lanes(1);
        assert_eq!(gate.active(), 3, "a running method is never interrupted");
        drop(p1);
        drop(p2);
        drop(p3);
        assert_eq!(gate.active(), 0);
        gate.set_lanes(1);
        let _p = gate
            .try_acquire()
            .expect("count applies from the next admission");
        assert!(gate.try_acquire().is_none());
    }

    #[test]
    fn env_refs_follow_the_manifest_pairs_verbatim() {
        let entry = envmanifest::ManifestEntry {
            env_id: "landmark-cox-current".to_string(),
            method_id: "landmark-cox-current".to_string(),
            method_version: "1.0.0".to_string(),
            language: envmanifest::EnvLanguage::R,
            arch: envmanifest::EnvArch::Amd64,
            oci_ref: "ghcr.io/tinnlab/txr-method-env-layers".to_string(),
            tag: "landmark-cox-current-1.0.0-amd64-eeeeeeeeeeee".to_string(),
            digest: format!("sha256:{}", "d".repeat(64)),
            layer_sha256: "e".repeat(64),
            size_bytes: 250 * 1024 * 1024,
            base_ref: "ghcr.io/tinnlab/txresbench-base-r:2.0".to_string(),
            base_digest: format!("sha256:{}", "f".repeat(64)),
            contract: "2.0".to_string(),
            licence: "fixture".to_string(),
            wrapper_code_sha256: "ab".repeat(32),
            layer_schema: 1,
            source_revision: "0123456789ab".to_string(),
            source_tree: "cd".repeat(20),
            generator_version: "0.5.0".to_string(),
        };

        let layer = layer_env_ref(&entry);
        assert_eq!(layer.env_id, "landmark-cox-current", "the layer is keyed by the entry's env id");
        assert_eq!(layer.oci_ref, entry.oci_ref);
        assert_eq!(layer.digest, entry.layer_sha256);
        assert_eq!(layer.tag.as_deref(), Some("landmark-cox-current-1.0.0-amd64-eeeeeeeeeeee"));

        let base = base_env_ref(&entry, None);
        assert_eq!(base.env_id, "base-r", "language → the base env id");
        assert_eq!(
            base.oci_ref, TXR_BASE_REGISTRY_PREFIX,
            "the app's one base package, NEVER the benchmark base_ref (provenance only)"
        );
        assert_eq!(
            base.digest,
            "f".repeat(64),
            "the app-side base payload pin (DEV: the dev publisher records the base squashfs sha256; \
             the published manifest's benchmark base digest is provenance)"
        );
        assert_eq!(
            base.tag.as_deref(),
            Some("base-r-2.0-amd64"),
            "the immutable base tag base-<family>-<contract>-<arch> — a digest-addressed ref \
             would need a manifest digest that equals the payload hash, which no OCI registry \
             can serve"
        );
        assert_eq!(base_env_id(&entry), "base-r");

        // With a base record (a manifest carrying `bases`): the record's ref,
        // its <base_id>-<contract>-<arch>-<sha12> tag and the base FILE's
        // sha256 — never the entry's Docker image digest.
        let squashfs_sha256 = "c".repeat(64);
        let record = envmanifest::BaseArtifact {
            base_id: "base-r".to_string(),
            arch: envmanifest::EnvArch::Amd64,
            oci_ref: TXR_BASE_REGISTRY_PREFIX.to_string(),
            tag: format!("base-r-2.0-amd64-{}", &squashfs_sha256[..12]),
            digest: format!("sha256:{}", "a".repeat(64)),
            squashfs_sha256: squashfs_sha256.clone(),
            size_bytes: 300 * 1024 * 1024,
            source_ref: entry.base_ref.clone(),
            source_digest: entry.base_digest.clone(),
            contract: "2.0".to_string(),
        };
        let base = base_env_ref(&entry, Some(&record));
        assert_eq!(base.env_id, "base-r");
        assert_eq!(base.oci_ref, record.oci_ref);
        assert_eq!(base.digest, squashfs_sha256, "the base file's own sha256 is the pin");
        assert_ne!(
            base.digest,
            entry.base_digest.strip_prefix("sha256:").unwrap(),
            "the Docker image digest (provenance) is never the file pin"
        );
        assert_eq!(base.tag.as_deref(), Some(record.tag.as_str()));
        assert_eq!(
            envmanifest::base_pin(&entry, Some(&record)),
            base.digest,
            "one pin reading for the run and the saved-model check"
        );
        assert_eq!(envmanifest::base_pin(&entry, None), "f".repeat(64));
    }

    #[test]
    fn env_failure_reason_keeps_provider_codes_and_types_the_rest() {
        let staged = AppError::new(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "ENV_STAGING_TIMEOUT",
            "budget spent",
        );
        assert_eq!(env_failure_reason(&staged).code, "ENV_STAGING_TIMEOUT");
        let verify = AppError::new(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "ENV_VERIFY_FAILED",
            "digest mismatch",
        );
        assert_eq!(env_failure_reason(&verify).code, "ENV_VERIFY_FAILED");
        let stray = AppError::new(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "SOME_NEW_PROVIDER_CODE",
            "x",
        );
        assert_eq!(
            env_failure_reason(&stray).code,
            "ENV_UNREADY",
            "everything else is the engine's type"
        );
        let exec = AppError::new(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "RECALIBRATION_FAILED",
            "unrankable",
        );
        assert_eq!(
            execution_failure_reason(&exec).code,
            "RECALIBRATION_FAILED",
            "executor codes keep their typing"
        );
    }

    /// bug-download-messages 1 (PLAN 1): every download-failure code maps to
    /// its OWN plain sentence — never the raw machinery text, no "oras", no
    /// path, no "failed:" — and the `ENV_REPOSITORY_UNKNOWN` classification
    /// tells the registry-unreachable story from the not-found story.
    #[test]
    fn env_failure_reason_details_are_plain_per_code() {
        let raw_oras = "/data/txr/bin/oras` failed: dial tcp 5.188.86.42:443: i/o timeout";
        let cases: &[(&str, &str, &str)] = &[
            // (code, raw text, expected detail)
            (
                "ENV_REPOSITORY_UNKNOWN",
                "`/usr/bin/oras` failed: no such host registry.example",
                "The method could not be downloaded: the registry could not be reached. Check the internet connection and run again.",
            ),
            (
                "ENV_REPOSITORY_UNKNOWN",
                "oras pull: failed to resolve: dial tcp 10.0.0.1:443: connection refused",
                "The method could not be downloaded: the registry could not be reached. Check the internet connection and run again.",
            ),
            (
                "ENV_REPOSITORY_UNKNOWN",
                "dial tcp: lookup ghcr.io on 127.0.0.53:53: no such host",
                "The method could not be downloaded: the registry could not be reached. Check the internet connection and run again.",
            ),
            (
                "ENV_REPOSITORY_UNKNOWN",
                "Get https://ghcr.io/v2/: dial tcp 1.2.3.4:443: i/o timeout",
                "The method could not be downloaded: the registry could not be reached. Check the internet connection and run again.",
            ),
            (
                "ENV_REPOSITORY_UNKNOWN",
                "error during connect: TLS handshake timeout",
                "The method could not be downloaded: the registry could not be reached. Check the internet connection and run again.",
            ),
            (
                "ENV_REPOSITORY_UNKNOWN",
                "network is unreachable",
                "The method could not be downloaded: the registry could not be reached. Check the internet connection and run again.",
            ),
            // The audit-round unreachable texts (bug-download-messages 4):
            // each one alone gives the unreachable sentence.
            (
                "ENV_REPOSITORY_UNKNOWN",
                "context deadline exceeded",
                "The method could not be downloaded: the registry could not be reached. Check the internet connection and run again.",
            ),
            (
                "ENV_REPOSITORY_UNKNOWN",
                "client.timeout exceeded while awaiting headers",
                "The method could not be downloaded: the registry could not be reached. Check the internet connection and run again.",
            ),
            (
                "ENV_REPOSITORY_UNKNOWN",
                "connection reset by peer",
                "The method could not be downloaded: the registry could not be reached. Check the internet connection and run again.",
            ),
            (
                "ENV_REPOSITORY_UNKNOWN",
                "no route to host",
                "The method could not be downloaded: the registry could not be reached. Check the internet connection and run again.",
            ),
            (
                "ENV_REPOSITORY_UNKNOWN",
                "server misbehaving",
                "The method could not be downloaded: the registry could not be reached. Check the internet connection and run again.",
            ),
            (
                "ENV_REPOSITORY_UNKNOWN",
                "temporary failure in name resolution",
                "The method could not be downloaded: the registry could not be reached. Check the internet connection and run again.",
            ),
            (
                "ENV_REPOSITORY_UNKNOWN",
                "manifest unknown: manifest unknown",
                "The method could not be downloaded: it was not found in the registry.",
            ),
            (
                "ENV_REPOSITORY_UNKNOWN",
                "GET https://ghcr.io/v2/.../manifests/...: 404 Not Found",
                "The method could not be downloaded: it was not found in the registry.",
            ),
            (
                "ENV_REPOSITORY_UNKNOWN",
                "name unknown: repository tinnlab/txr-method-env-layers not known",
                "The method could not be downloaded: it was not found in the registry.",
            ),
            (
                "ENV_REPOSITORY_UNKNOWN",
                "not found",
                "The method could not be downloaded: it was not found in the registry.",
            ),
            // The token rules (audit 4): a sha256 running through "404" is no
            // not-found signal, and "tls" inside a digest or another token is
            // no TLS failure — both give the generic sentence.
            (
                "ENV_REPOSITORY_UNKNOWN",
                "fetch failed for sha256:aa404bbccddeeff00112233445566778899aabbccddeeff0011223344556677",
                "The method could not be downloaded.",
            ),
            (
                "ENV_REPOSITORY_UNKNOWN",
                "fetch failed for sha256:tls00112233445566778899aabbccddeeff00112233445566778899aabb",
                "The method could not be downloaded.",
            ),
            (
                "ENV_REPOSITORY_UNKNOWN",
                "the stand-in answered with a made-up sentence",
                "The method could not be downloaded.",
            ),
            (
                "ENV_STAGING_TIMEOUT",
                "`/usr/bin/oras` did not complete within 120s and was killed; last output: ...",
                "The method could not be downloaded: the download did not finish in time. Check the internet connection and run again.",
            ),
            (
                "ENV_VERIFY_FAILED",
                "sha256 mismatch: /data/cache/aa unlike the pinned bb",
                "The downloaded method did not match its record, so it was not used.",
            ),
            (
                "ENV_DOWNLOAD_CANCELLED",
                "the environment download was cancelled; last output: ...",
                "The method download was stopped.",
            ),
            (
                "ENV_REF_HOST_UNALLOWED",
                "ref host evil.example.com is not one the app downloads from",
                "The method could not be downloaded: its address is not one the app downloads from.",
            ),
            (
                "ENV_KIND_INVALID",
                "env rx-1 is not a base",
                "The method's environment is not in a form the app can use.",
            ),
            (
                "ENV_IMAGE_TOOL_MISSING",
                "`oras` is not installed (looked in <app_data>/bin and PATH)",
                "The method could not be downloaded: the app's download tool is missing. Reinstall the app.",
            ),
        ];
        for (code, raw, expected) in cases {
            let err = AppError::new(
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                *code,
                *raw,
            );
            let reason = env_failure_reason(&err);
            assert_eq!(reason.code, *code, "{code}");
            assert_eq!(reason.detail, *expected, "{code}: {raw}");
            assert!(
                !reason.detail.contains("oras"),
                "no tool name in the detail for {code}: {}",
                reason.detail
            );
            assert!(
                !reason.detail.contains('/'),
                "no path in the detail for {code}: {}",
                reason.detail
            );
            assert!(
                !reason.detail.contains("failed:"),
                "no raw failure words in the detail for {code}: {}",
                reason.detail
            );
        }

        // The one-code table boundary: `ENV_TOOL_MISSING` (an older spelling
        // no provider emits; kept passthrough) and the non-download codes
        // keep today's raw detail — they are not download errors.
        let old_tool = AppError::new(
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "ENV_TOOL_MISSING",
            "`oras` is not installed",
        );
        assert_eq!(env_failure_reason(&old_tool).detail, "`oras` is not installed");
        let layer = AppError::new(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "ENV_LAYER_MANIFEST_INVALID",
            "manifest bytes are bad",
        );
        assert_eq!(env_failure_reason(&layer).detail, "manifest bytes are bad");

        // The fallback: an unknown code is the engine's ENV_UNREADY with the
        // plain sentence (never the raw text), and the raw text used above
        // would not leak even under the old path's classification.
        let stray = AppError::new(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "SOME_NEW_PROVIDER_CODE",
            raw_oras,
        );
        let reason = env_failure_reason(&stray);
        assert_eq!(reason.code, "ENV_UNREADY");
        assert_eq!(reason.detail, "The method's environment could not be prepared.");
    }

    /// bug-download-messages 4 (PLAN 4): the percentage is sent only when
    /// the total is a real size and the bytes have not passed it; the ratio
    /// never leaves 0..100.
    #[test]
    fn env_progress_pct_is_none_outside_zero_to_total_and_clamped() {
        assert_eq!(env_progress_pct(0, 0), None, "total 0 → no percentage");
        assert_eq!(env_progress_pct(50, 0), None, "total 0 → no percentage");
        assert_eq!(env_progress_pct(300, 250), None, "bytes over total → no percentage");
        assert_eq!(env_progress_pct(160 * 1024 * 1024, 250 * 1024 * 1024), Some(64.0));
        assert_eq!(env_progress_pct(250 * 1024 * 1024, 250 * 1024 * 1024), Some(100.0));
        assert_eq!(env_progress_pct(0, 250 * 1024 * 1024), Some(0.0));
    }

    /// bug-download-messages 2/4 (PLAN 2 + 4): the frame message is the
    /// owner's base/layer wording, or the waiting sentence of a later plan
    /// of the same env id.
    #[test]
    fn env_frame_message_names_the_artifact_or_the_wait() {
        assert_eq!(
            env_frame_message(true, true, "landmark-cox-current"),
            "downloading the shared base for landmark-cox-current"
        );
        assert_eq!(
            env_frame_message(true, false, "landmark-cox-current"),
            "downloading landmark-cox-current"
        );
        assert_eq!(
            env_frame_message(false, true, "landmark-cox-current"),
            ENV_PROGRESS_BASE_WAITING,
            "a non-owner of the SHARED BASE (another method of the family) waits on the base itself"
        );
        assert_eq!(
            env_frame_message(false, false, "landmark-cox-current"),
            ENV_PROGRESS_WAITING,
            "a non-owner of the layer waits for the same method's download"
        );
    }

    /// bug-download-messages 1 + audit 5: the RAW machinery error goes to the
    /// app log — at warn, ONCE, with the method id, the env id, the source
    /// (oci ref) and the code (no duplicate raw text) — while a USER STOP
    /// (`ENV_DOWNLOAD_CANCELLED`) logs at INFO, not warn. The reason itself
    /// never carries it (the app-log line is its only user-facing route).
    #[test]
    fn env_failure_raw_error_goes_to_the_app_log() {
        use std::io::Write;
        use std::sync::{Arc, Mutex};
        use tracing_subscriber::fmt::MakeWriter;

        #[derive(Clone, Default)]
        struct Buf(Arc<Mutex<Vec<u8>>>);
        impl Write for Buf {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> MakeWriter<'a> for Buf {
            type Writer = Buf;
            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }

        let buf = Buf::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(buf.clone())
            .with_ansi(false)
            .with_target(true)
            .finish();
        let raw =
            "`/data/txr/bin/oras` failed: dial tcp 5.188.86.42:443: i/o timeout (last output: eof)";
        let err = AppError::new(
            axum::http::StatusCode::BAD_GATEWAY,
            "ENV_REPOSITORY_UNKNOWN",
            raw,
        );
        tracing::subscriber::with_default(subscriber, || {
            // The warm-up registers the failure callsite and the rebuild
            // recomputes the process-global interest against this scoped
            // subscriber — a parallel sibling test's first visit (no scoped
            // subscriber on its thread) cannot silently disable this scope's
            // events (bug-download-messages audit 9).
            let warm = AppError::new(
                axum::http::StatusCode::BAD_GATEWAY,
                "ENV_REPOSITORY_UNKNOWN",
                "the warm-up error text",
            );
            log_env_failure("landmark-cox-current", "base-r", "ghcr.io/tinnlab/txresbench-env", &warm);
            tracing::callsite::rebuild_interest_cache();
            log_env_failure("landmark-cox-current", "base-r", "ghcr.io/tinnlab/txresbench-env", &err);
            let cancelled = AppError::new(
                axum::http::StatusCode::BAD_REQUEST,
                crate::modules::sandbox::method_env::ENV_DOWNLOAD_CANCELLED_CODE,
                "the environment download was cancelled",
            );
            log_env_failure(
                "landmark-cox-current",
                "landmark-cox-current",
                "ghcr.io/tinnlab/txr-method-env-layers@sha256:aa",
                &cancelled,
            );
        });
        let out = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        assert!(out.contains("landmark-cox-current"), "method id logged: {out}");
        assert!(out.contains("base-r"), "env id logged: {out}");
        assert!(
            out.contains("ghcr.io/tinnlab/txresbench-env"),
            "the source ref is logged: {out}"
        );
        assert!(out.contains("ENV_REPOSITORY_UNKNOWN"), "code logged: {out}");
        assert!(out.contains(&raw.to_string()), "the raw error text is logged: {out}");
        // The raw text is logged ONCE: the `error=` field, never also in the
        // message (the message is the constant).
        assert_eq!(out.matches(&raw.to_string()).count(), 1, "raw error once: {out}");
        assert!(out.contains("WARN"), "a real failure is a warn: {out}");
        assert!(
            out.contains("INFO") && out.contains("ENV_DOWNLOAD_CANCELLED"),
            "a user stop is an info, not a warn: {out}"
        );
    }

    #[test]
    fn per_method_cpus_is_the_lane_floor() {
        assert_eq!(per_method_cpus(8, 3), 2, "floor(8/3)");
        assert_eq!(
            per_method_cpus(16, 3),
            4,
            "clamped to the 4-CPU lane ceiling"
        );
        assert_eq!(per_method_cpus(2, 3), 1, "floor < 1 → 1");
        assert_eq!(per_method_cpus(1, 4), 1);
    }

    #[test]
    fn run_dir_name_is_the_board_folder_spelling() {
        let at = chrono::DateTime::parse_from_rfc3339("2026-10-21T10:02:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let id = Uuid::parse_str("0123456789abcdef0123456789abcdef").unwrap();
        assert_eq!(run_dir_name(at, id), "analysis-2026-10-21-1002-01234567");
    }

    #[test]
    fn table_csv_round_trips_the_parser_cells() {
        let t = table(&["a", "b"], &[&["1", "x,y"], &["2", ""]]);
        assert_eq!(table_csv(&t), "a,b\n1,\"x,y\"\n2,\n");
    }

    /// TEST-EE-06's run-start half: the classification of the run's selected
    /// methods (queued + the two cannot-run shapes) — the fixture is a real
    /// validated file against the REAL provider engines, so the verdicts are
    /// the providers' own (one code path with the screens).
    #[test]
    fn starts_from_the_validators_own_marker_count_and_classification() {
        let req = cohort_run_request(
            &["landmark-cox-current", "jm-mem-lq", "coxh-score-survival"],
            2,
            true,
        );
        let prepared = prepare_run(
            &req.input,
            &req.config,
            TxrRunMode::Train,
            &req.method_ids,
            &[],
        )
        .expect("the fixture file validates + classifies");

        assert!(prepared.markers >= 1, "the marker column resolves");
        assert!(prepared.train.is_some() && prepared.predict.is_none());

        let by_id: std::collections::HashMap<_, _> = prepared
            .plans
            .iter()
            .map(|p| (p.method_id.as_str(), p))
            .collect();
        let cox = by_id["landmark-cox-current"];
        assert!(!cox.cannot_run, "survival task + draws met → queued");
        assert!(cox.env.is_some(), "has a published environment");
        assert!(matches!(cox.target, RunTarget::TrainMethod));

        let jm = by_id["jm-mem-lq"];
        assert!(jm.cannot_run);
        assert_eq!(
            jm.reason.as_ref().map(|r| r.code.as_str()),
            Some("ENV_IMAGE_MISSING"),
            "runnable method with no published environment — never a silent skip; the \
             eligibility stage's own code is the run row's code (one vocabulary)"
        );
        assert_eq!(
            jm.reason.as_ref().map(|r| r.detail.as_str()),
            Some("no published environment for method \"jm-mem-lq\""),
            "the row's detail line is the engine's plain reason"
        );

        let coxh = by_id["coxh-score-survival"];
        assert!(coxh.cannot_run);
        assert_eq!(
            coxh.reason.as_ref().map(|r| r.code.as_str()),
            Some("ENV_IMAGE_MISSING"),
            "task-less method is compatible with the file's outcomes (owner rule 2026-10-20) \
             but has no published environment — the cannot-run reason is the env entry, never \
             a task mismatch"
        );
    }

    // qa-fixes2 R2-04: GET /runs/<id> history's "Predicted N patients" was
    // the predict table's ROW count (630 rows for a 94-patient file). The
    // fact is now the validator's distinct-patient count.
    #[test]
    fn predict_patient_count_is_the_validators_distinct_patients_not_the_row_count() {
        let measurements = measurements_table(); // 6 patients × 18 rows
        let input = TxrRunInput {
            patients: None,
            measurements: measurements.clone(),
            predict_measurements: Some(measurements.clone()),
            joins: Vec::new(),
            mapping: Vec::new(),
            keep_copies: true,
        };
        let config = RunConfig {
            at_a_time: 2,
            decision_day: 56.0,
            look_ahead_day: 238.0,
            ..Default::default()
        };
        let prepared = prepare_run(
            &input,
            &config,
            TxrRunMode::Reuse,
            &["landmark-cox-current".to_string()],
            &[],
        )
        .expect("the predict-only file validates");
        assert_eq!(
            prepared.predict_patient_count,
            Some(6),
            "6 patients across 18 rows — the fact is the validator's distinct count"
        );
        let req = CreateRunRequest {
            mode: TxrRunMode::Reuse,
            input,
            config,
            method_ids: vec!["landmark-cox-current".to_string()],
            model_ids: Vec::new(),
            method_list_sequence: None,
        };
        assert_eq!(
            input_summary(&req, &prepared).predict_patients,
            Some(6),
            "the history row's 'Predicted N patients' reads the distinct count"
        );
    }

    // ── the drive-loop halves over the merged chain (lanes, admission,
    //    stop/skip, env typing) ─────────────────────────────────────────────

    #[tokio::test]
    async fn start_run_drives_three_methods_within_the_lane_cap() {
        let _g = rootfs::scoped_data_root(test_data_dir("lane-cap"));
        let pool = merged_pool().await;
        let runtime = Arc::new(RunRuntime::new());
        let env = Arc::new(FakeEnv::new(Duration::from_millis(10)));
        let executor = Arc::new(FakeExecutor::new(Duration::from_millis(120)));
        let req = cohort_run_request(
            &["landmark-cox-current", "ctdna-tf-four-group", "jm-lme"],
            2,
            true,
        );
        let summary = start_run(
            pool.clone(),
            runtime.clone(),
            env,
            executor.clone(),
            owner(),
            req,
        )
        .await
        .expect("create");

        assert!(
            matches!(
                summary.status,
                TxrRunStatus::Preparing | TxrRunStatus::Running
            ),
            "the 202 summary is the classified run, already preparing/running"
        );
        let repo = TxrRepository::new(pool.clone());
        let row = wait_terminal(&repo, summary.id).await;
        assert_eq!(row.status().expect("parses"), TxrRunStatus::Finished);

        let methods = repo.methods_for_run(summary.id).await.expect("methods");
        assert_eq!(methods.len(), 3);
        for m in &methods {
            assert_eq!(m.state, "finished", "{}", m.method_id);
            assert!(m.job_id.is_some(), "admitted via a jobs row");
            assert_eq!(m.reason_code, None);
            assert!(
                m.env_base_digest.as_deref().is_some_and(|d| d.len() == 64),
                "the verified base pin recorded (the ref's digest, 64 hex)"
            );
            assert!(
                m.model_out_digest.is_some(),
                "produced-model facts land on the row"
            );
        }
        assert_eq!(
            executor.peak.load(Ordering::SeqCst),
            2,
            "at_a_time 2 → never a third in running"
        );
        assert_eq!(
            executor
                .runs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len(),
            3
        );

        // TEST-EE-13's half: every admitted jobs row is terminal (the
        // finally-shaped close on the success path).
        let jobs = crate::modules::jobs::repository::JobRepository::new(pool.clone());
        for m in &methods {
            let job_id = m.job_id.expect("admitted");
            let job = jobs.get_any(job_id).await.expect("get").expect("row");
            assert_ne!(job.status, "running", "close_slot closed it");
        }

        // The counts JSON matches the rows (ONE aggregate statement).
        let after = repo.get_run(summary.id).await.expect("get").unwrap();
        let counts: serde_json::Value = serde_json::from_str(&after.counts.to_string()).unwrap();
        assert_eq!(counts["finished"], 3);
        assert_eq!(after.predictions_ready, true);
    }

    #[tokio::test]
    async fn global_cap_bumps_for_the_run_and_restores_when_it_is_the_last() {
        let _g = rootfs::scoped_data_root(test_data_dir("cap-bump"));
        let pool = merged_pool().await;
        let settings = crate::modules::jobs::settings::JobSettingsRepository::new(pool.clone());
        let before = settings.get().await.expect("settings");
        assert_eq!(before.max_concurrent_jobs, 2, "the seeded default");

        let runtime = Arc::new(RunRuntime::new());
        let env = Arc::new(FakeEnv::new(Duration::from_millis(10)));
        let executor = Arc::new(FakeExecutor::new(Duration::from_millis(80)));
        let req = run_request(&["landmark-cox-current"], 3, true);
        let summary = start_run(pool.clone(), runtime, env, executor, owner(), req)
            .await
            .expect("create");
        let bumped = settings.get().await.expect("settings");
        assert_eq!(
            bumped.max_concurrent_jobs, 3,
            "DEC-6: the run's lanes are not silently capped"
        );

        let repo = TxrRepository::new(pool.clone());
        let _ = wait_terminal(&repo, summary.id).await;
        // The restore is the drive's final arm — poll briefly.
        let mut restored = false;
        for _ in 0..100 {
            if settings.get().await.expect("settings").max_concurrent_jobs == 2 {
                restored = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(restored, "the LAST drive restores the previous cap");
    }

    #[tokio::test]
    async fn stop_all_marks_waiting_skipped_and_running_stopped() {
        let _g = rootfs::scoped_data_root(test_data_dir("stop-all"));
        let pool = merged_pool().await;
        let runtime = Arc::new(RunRuntime::new());
        let env = Arc::new(FakeEnv::new(Duration::from_millis(10)));
        let mut executor = FakeExecutor::new(Duration::ZERO);
        executor.wait_for_cancel = true;
        let executor = Arc::new(executor);
        let req = cohort_run_request(
            &["landmark-cox-current", "ctdna-tf-four-group", "jm-lme"],
            2,
            true,
        );
        let summary = start_run(pool.clone(), runtime, env, executor.clone(), owner(), req)
            .await
            .expect("create");

        // Let the two lane slots fill + reach the executor.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let repo = TxrRepository::new(pool.clone());
        let drive = drive_for(summary.id).expect("the drive is live");
        drive.signal_stop_all();

        let row = wait_terminal(&repo, summary.id).await;
        assert_eq!(row.status().expect("parses"), TxrRunStatus::Stopped);
        let methods = repo.methods_for_run(summary.id).await.expect("methods");
        assert_eq!(methods.len(), 3);
        let stopped = methods.iter().filter(|m| m.state == "stopped").count();
        let skipped = methods.iter().filter(|m| m.state == "skipped").count();
        assert_eq!(stopped, 2, "the running methods turn stopped");
        assert_eq!(skipped, 1, "the waiting method turns skipped");
        for m in methods.iter().filter(|m| m.state == "stopped") {
            assert_eq!(
                m.reason_code.as_deref(),
                Some("ABORTED"),
                "the stop reason is the run's, not a generic failure"
            );
        }
    }

    #[tokio::test]
    async fn stop_during_env_download_cancels_the_inflight_ensure() {
        let _g = rootfs::scoped_data_root(test_data_dir("env-stop"));
        let pool = merged_pool().await;
        let runtime = Arc::new(RunRuntime::new());
        let env = Arc::new(FakeEnv::new(Duration::from_secs(5)));
        env.set(
            "landmark-cox-current",
            EnvPolicy::Downloading {
                total: 250 * 1024 * 1024,
            },
        );
        let executor = Arc::new(FakeExecutor::new(Duration::ZERO));
        let req = cohort_run_request(
            &["landmark-cox-current", "ctdna-tf-four-group", "jm-lme"],
            2,
            true,
        );
        let summary = start_run(
            pool.clone(),
            runtime,
            env.clone(),
            executor.clone(),
            owner(),
            req,
        )
        .await
        .expect("create");

        // Both lane slots are inside the (blocking) ensure by now; the third
        // method still waits at the gate.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let drive = drive_for(summary.id).expect("the drive is live in the env phase");
        drive.signal_stop_all();

        let repo = TxrRepository::new(pool.clone());
        let row = wait_terminal(&repo, summary.id).await;
        assert_eq!(row.status().expect("parses"), TxrRunStatus::Stopped);
        let methods = repo.methods_for_run(summary.id).await.expect("methods");
        // PROV-EE-6's stop-all typing: ABORTED on running, SKIPPED on
        // waiting/downloading — the two in-flight downloads were never
        // admitted, so both records are `skipped`, like the queued method.
        assert!(
            methods.iter().all(|m| m.state == "skipped"),
            "every not-yet-running method turns skipped: {:?}",
            methods
                .iter()
                .map(|m| (m.method_id.clone(), m.state.clone()))
                .collect::<Vec<_>>()
        );
        assert!(
            executor
                .runs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty(),
            "the stop hit the env phase — nothing was admitted, let alone run"
        );

        // DEC: the stop cancels the in-flight ensure (base + layer each). The
        // cancel is fire-and-forget, so poll shortly for the record.
        let mut cancelled = Vec::new();
        for _ in 0..100 {
            cancelled = env.cancelled();
            if cancelled.iter().any(|c| c == "base-r") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            cancelled.iter().any(|c| c == "base-r"),
            "the in-flight base ensure was cancelled: {cancelled:?}"
        );
        assert!(
            cancelled.len() >= 2,
            "the layer ensures were cancelled too: {cancelled:?}"
        );
    }

    #[tokio::test]
    async fn skip_a_waiting_method_marks_it_skipped_without_running() {
        let _g = rootfs::scoped_data_root(test_data_dir("skip"));
        let pool = merged_pool().await;
        let runtime = Arc::new(RunRuntime::new());
        let env = Arc::new(FakeEnv::new(Duration::from_millis(10)));
        let executor = Arc::new(FakeExecutor::new(Duration::from_millis(500)));
        let req = cohort_run_request(
            &["landmark-cox-current", "ctdna-tf-four-group", "jm-lme"],
            1,
            true,
        );
        let summary = start_run(pool.clone(), runtime, env, executor, owner(), req)
            .await
            .expect("create");

        tokio::time::sleep(Duration::from_millis(250)).await;
        let drive = drive_for(summary.id).expect("live");
        assert!(drive.signal_skip_method("jm-lme"), "a queued method skips");

        let repo = TxrRepository::new(pool.clone());
        let row = wait_terminal(&repo, summary.id).await;
        assert_eq!(row.status().expect("parses"), TxrRunStatus::Finished);
        let methods = repo.methods_for_run(summary.id).await.expect("methods");
        let by_id: std::collections::HashMap<_, _> =
            methods.iter().map(|m| (m.method_id.as_str(), m)).collect();
        assert_eq!(by_id["jm-lme"].state, "skipped", "never executed");
        assert_eq!(by_id["landmark-cox-current"].state, "finished");
        assert_eq!(by_id["ctdna-tf-four-group"].state, "finished");
    }

    #[tokio::test]
    async fn env_download_failure_fails_the_method_with_the_provider_code() {
        let _g = rootfs::scoped_data_root(test_data_dir("env-fail"));
        let pool = merged_pool().await;
        let runtime = Arc::new(RunRuntime::new());
        let env = Arc::new(FakeEnv::new(Duration::from_millis(10)));
        env.set(
            "landmark-cox-current",
            EnvPolicy::Fail {
                code: "ENV_STAGING_TIMEOUT",
            },
        );
        let executor = Arc::new(FakeExecutor::new(Duration::ZERO));
        let req = cohort_run_request(&["landmark-cox-current"], 2, true);
        let summary = start_run(pool.clone(), runtime, env, executor, owner(), req)
            .await
            .expect("create");

        let repo = TxrRepository::new(pool.clone());
        let row = wait_terminal(&repo, summary.id).await;
        assert_eq!(
            row.status().expect("parses"),
            TxrRunStatus::Finished,
            "the other methods were done"
        );
        let methods = repo.methods_for_run(summary.id).await.expect("methods");
        assert_eq!(methods.len(), 1);
        assert_eq!(methods[0].state, "failed", "INV-2: no silent retry");
        assert_eq!(
            methods[0].reason_code.as_deref(),
            Some("ENV_STAGING_TIMEOUT"),
            "the provider's typed code verbatim"
        );
        assert!(methods[0].job_id.is_none(), "never admitted");
    }

    #[tokio::test]
    async fn env_poll_updates_the_row_bytes_while_downloading() {
        let _g = rootfs::scoped_data_root(test_data_dir("env-poll"));
        let pool = merged_pool().await;
        let runtime = Arc::new(RunRuntime::new());
        let env = Arc::new(FakeEnv::new(Duration::from_millis(1500)));
        env.set(
            "landmark-cox-current",
            EnvPolicy::Downloading {
                total: 250 * 1024 * 1024,
            },
        );
        let executor = Arc::new(FakeExecutor::new(Duration::ZERO));
        let req = cohort_run_request(&["landmark-cox-current"], 2, true);
        let summary = start_run(pool.clone(), runtime, env, executor, owner(), req)
            .await
            .expect("create");

        let repo = TxrRepository::new(pool.clone());
        let _ = wait_terminal(&repo, summary.id).await;
        let methods = repo.methods_for_run(summary.id).await.expect("methods");
        let m = &methods[0];
        assert_eq!(m.state, "finished");
        assert!(
            m.bytes_downloaded >= 32 * 1024,
            "the 500 ms poll patched the row counter: {}",
            m.bytes_downloaded
        );
        let entry = crate::modules::method_list::builtin().env_for("landmark-cox-current").expect("entry");
        assert_eq!(
            m.bytes_total,
            Some(entry.size_bytes as i64),
            "the manifest size is the denominator"
        );
    }

    /// bug-download-messages 2 (PLAN 2) + audit 8: while the shared base is
    /// not ready the row carries the BASE's bytes with `bytes_total: None`
    /// (this list has no `bases` record — an unknown size is written as
    /// `None` from the poll, never a `Some(0)`; the UI reads "N MB" only);
    /// once the base turns ready the row switches to the LAYER's bytes
    /// against the manifest size.
    #[tokio::test]
    async fn env_poll_shows_base_bytes_then_layer_bytes() {
        let _g = rootfs::scoped_data_root(test_data_dir("env-poll-base-layer"));
        let pool = merged_pool().await;
        let runtime = Arc::new(RunRuntime::new());
        let env = Arc::new(FakeEnv::new(Duration::from_millis(3500)));
        // The base downloads first (its fake 64 KiB/s: 90 KiB turns ready in
        // ~1.4 s), then the layer for the rest of the phase.
        env.set(
            "base-r",
            EnvPolicy::Downloading {
                total: 90 * 1024,
            },
        );
        env.set(
            "landmark-cox-current",
            EnvPolicy::Downloading {
                total: 250 * 1024 * 1024,
            },
        );
        let executor = Arc::new(FakeExecutor::new(Duration::ZERO));
        let req = cohort_run_request(&["landmark-cox-current"], 1, true);
        let summary = start_run(pool.clone(), runtime, env, executor, owner(), req)
            .await
            .expect("create");

        let repo = TxrRepository::new(pool.clone());
        let entry = crate::modules::method_list::builtin()
            .env_for("landmark-cox-current")
            .expect("entry");
        let mut saw_base = false;
        let mut saw_layer = false;
        for _ in 0..150 {
            let methods = repo.methods_for_run(summary.id).await.expect("methods");
            if let Some(m) = methods.first() {
                if m.bytes_downloaded > 0 && m.bytes_total.is_none() {
                    saw_base = true;
                }
                if m.bytes_downloaded > 0 && m.bytes_total == Some(entry.size_bytes as i64) {
                    saw_layer = true;
                }
            }
            if saw_base && saw_layer {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(
            saw_base,
            "the base's bytes were the row's while the base was downloading \
             (denominator None = size not listed, never Some(0))"
        );
        assert!(
            saw_layer,
            "the row switched to the layer's bytes against the manifest size"
        );
        let row = wait_terminal(&repo, summary.id).await;
        assert_eq!(row.status().expect("parses"), TxrRunStatus::Finished);
        let methods = repo.methods_for_run(summary.id).await.expect("methods");
        assert_eq!(methods[0].state, "finished");
    }

    /// bug-download-messages 3: the BASE phase's "size unknown" NULL (this
    /// list has no `bases` record, so the base's denominator is unlisted) is a
    /// LIVE-phase fact only — once the env phase ends (here the layer's
    /// `ENV_STAGING_TIMEOUT` failure), the row's `bytes_total` is the LAYER's
    /// manifest size again (as on main: the poll never leaves a changed
    /// denominator behind, and a cache hit with nothing downloading writes
    /// nothing — the insert's value stays).
    #[tokio::test]
    async fn env_poll_restores_the_layer_size_when_the_env_phase_ends() {
        let _g = rootfs::scoped_data_root(test_data_dir("env-poll-restore"));
        let pool = merged_pool().await;
        let runtime = Arc::new(RunRuntime::new());
        let env = Arc::new(FakeEnv::new(Duration::from_millis(1500)));
        // The base downloads (unlisted size → the row shows NULL), then the
        // layer is REFUSED: the env phase ends failed with a NULL still on
        // the row — the exact shape the env phase's end must restore.
        env.set(
            "base-r",
            EnvPolicy::Downloading {
                total: 90 * 1024,
            },
        );
        env.set(
            "landmark-cox-current",
            EnvPolicy::Fail {
                code: "ENV_STAGING_TIMEOUT",
            },
        );
        let executor = Arc::new(FakeExecutor::new(Duration::ZERO));
        let req = cohort_run_request(&["landmark-cox-current"], 2, true);
        let summary = start_run(pool.clone(), runtime, env, executor, owner(), req)
            .await
            .expect("create");

        let repo = TxrRepository::new(pool.clone());
        let entry = crate::modules::method_list::builtin()
            .env_for("landmark-cox-current")
            .expect("entry");
        let mut saw_base_null = false;
        for _ in 0..150 {
            let methods = repo.methods_for_run(summary.id).await.expect("methods");
            if let Some(m) = methods.first() {
                if m.bytes_downloaded > 0 && m.bytes_total.is_none() {
                    saw_base_null = true;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            saw_base_null,
            "the base phase showed the row's size as unknown (NULL, never Some(0))"
        );
        let row = wait_terminal(&repo, summary.id).await;
        assert_eq!(row.status().expect("parses"), TxrRunStatus::Finished);
        let methods = repo.methods_for_run(summary.id).await.expect("methods");
        assert_eq!(methods[0].state, "failed");
        assert_eq!(
            methods[0].bytes_total,
            Some(entry.size_bytes as i64),
            "the env phase's end wrote the layer's manifest size back over the \
             base phase's NULL"
        );
    }

    /// bug-download-messages 3: a CACHE hit (base and layer Ready, nothing
    /// downloading) sends no bytes patch at all — the row keeps the size the
    /// insert gave it (the layer's manifest size), never NULL, never a
    /// different denominator.
    #[tokio::test]
    async fn env_poll_cache_hit_keeps_the_insert_layer_size() {
        let _g = rootfs::scoped_data_root(test_data_dir("env-poll-cache-hit"));
        let pool = merged_pool().await;
        let runtime = Arc::new(RunRuntime::new());
        let env = Arc::new(FakeEnv::new(Duration::from_millis(5)));
        let executor = Arc::new(FakeExecutor::new(Duration::ZERO));
        let req = cohort_run_request(&["landmark-cox-current"], 2, true);
        let summary = start_run(pool.clone(), runtime, env, executor, owner(), req)
            .await
            .expect("create");

        let repo = TxrRepository::new(pool.clone());
        let entry = crate::modules::method_list::builtin()
            .env_for("landmark-cox-current")
            .expect("entry");
        let row = wait_terminal(&repo, summary.id).await;
        assert_eq!(row.status().expect("parses"), TxrRunStatus::Finished);
        let methods = repo.methods_for_run(summary.id).await.expect("methods");
        let m = &methods[0];
        assert_eq!(m.state, "finished");
        assert_eq!(
            m.bytes_total,
            Some(entry.size_bytes as i64),
            "the insert's layer size is the row's denominator (no NULL, no \
             other size)"
        );
        assert_eq!(m.bytes_downloaded, 0, "a cache hit downloaded nothing");
    }

    /// bug-download-messages 4 (PLAN 4, audit round): two plans of one run
    /// sharing ONE artifact (two saved models of one method at the same
    /// layer version, and the shared base) give ONE progress line — exactly
    /// one row polls/pushes the shared counter, the other shows no bytes and
    /// carries the waiting frame message (pinned by `env_frame_message`'s
    /// own test). The claim is keyed on (env_id, digest) so a different
    /// layer file is its own download; here BOTH files are the same, so the
    /// claims collide. Deterministic: the watcher set makes the outcome
    /// independent of who releases first (the audit's race — a departing
    /// owner used to hand the counter to the waiting plan).
    #[tokio::test]
    async fn two_plans_of_one_env_share_one_progress_counter() {
        let root = test_data_dir("env-shared-counter");
        let _ = std::fs::remove_dir_all(&root);
        let _g = rootfs::scoped_data_root(root.clone());
        let pool = merged_pool().await;
        let env = Arc::new(FakeEnv::new(Duration::from_millis(1500)));
        env.set(
            "landmark-cox-current",
            EnvPolicy::Downloading {
                total: 250 * 1024 * 1024,
            },
        );
        let executor = Arc::new(FakeExecutor::new(Duration::ZERO));
        let (host, _) = host_and_other_arch();
        let method = "landmark-cox-current";
        // The SAME layer file (and the same base file) for both models: the
        // two plans wait for ONE download of ONE artifact, so exactly one
        // owns the counter (a different layer digest would be a separate
        // download with its own claim — not the shared-counter case).
        let layer = "3c".repeat(32);
        let base = "2b".repeat(32);
        let assets = vec![
            saved_model(&root, "m-old", method, &layer, &base, Some(host)),
            saved_model(&root, "m-new", method, &layer, &base, Some(host)),
        ];
        let summary = start_run(
            pool.clone(),
            Arc::new(RunRuntime::new()),
            env,
            executor,
            owner(),
            reuse_request(assets),
        )
        .await
        .expect("create");

        let repo = TxrRepository::new(pool.clone());
        let _ = wait_terminal(&repo, summary.id).await;
        let rows = repo.methods_for_run(summary.id).await.expect("methods");
        assert_eq!(rows.len(), 2);
        let with_bytes = rows.iter().filter(|r| r.bytes_downloaded > 0).count();
        let without_bytes = rows.iter().filter(|r| r.bytes_downloaded == 0).count();
        assert_eq!(
            with_bytes, 1,
            "exactly one plan owns the shared counter; the rows' bytes: {:?}",
            rows.iter()
                .map(|r| (r.method_id.clone(), r.bytes_downloaded))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            without_bytes, 1,
            "the other plan shows no bytes: {:?}",
            rows.iter()
                .map(|r| (r.method_id.clone(), r.bytes_downloaded))
                .collect::<Vec<_>>()
        );
        assert!(
            rows.iter().all(|r| r.state == "finished"),
            "both models ran (the second waited for the env, never failed): {:?}",
            rows.iter()
                .map(|r| (r.method_id.clone(), r.state.clone()))
                .collect::<Vec<_>>()
        );
    }

    /// bug-download-messages 4 (audit round): the SHARED BASE is claimed on
    /// (base id, digest) and two DIFFERENT methods of one language family
    /// that are both in their env phase give ONE base-owner frame
    /// ("downloading the shared base for …") and ONE base-waiter frame
    /// ("waiting: the shared base is downloading" — never "another model of
    /// this method", the base is not this method's own). Each method then
    /// owns its own layer.
    #[tokio::test]
    async fn two_methods_share_one_base_one_waits() {
        let _g = rootfs::scoped_data_root(test_data_dir("env-shared-base"));
        let pool = merged_pool().await;
        let runtime = Arc::new(RunRuntime::new());
        let env = Arc::new(FakeEnv::new(Duration::from_millis(1500)));
        // The base download is still in flight through both 500 ms polls
        // (128 KiB at the fake 64 KiB/s = 2 s > the 1.5 s ensure delay).
        env.set(
            "base-r",
            EnvPolicy::Downloading {
                total: 128 * 1024,
            },
        );
        let executor = Arc::new(FakeExecutor::new(Duration::ZERO));
        let req = cohort_run_request(&["landmark-cox-current", "cox-baseline-delta"], 2, true);
        let summary = start_run(pool.clone(), runtime.clone(), env, executor, owner(), req)
            .await
            .expect("create");

        let repo = TxrRepository::new(pool.clone());
        let mut rx = runtime.subscribe(summary.id).expect("under cap → Some");
        let _ = wait_terminal(&repo, summary.id).await;
        let mut env_frames: Vec<String> = Vec::new();
        while let Ok(Ok(event)) = rx.try_recv() {
            let dbg = format!("{event:?}");
            // The SSE `progress` events (the env poll's frames); the debug
            // view carries the payload's JSON in the `data` field.
            if dbg.contains("event: progress") {
                env_frames.push(dbg);
            }
        }
        let owner_frames: Vec<&String> = env_frames
            .iter()
            .filter(|d| d.contains("downloading the shared base for "))
            .collect();
        let waiter_frames: Vec<&String> = env_frames
            .iter()
            .filter(|d| d.contains(ENV_PROGRESS_BASE_WAITING))
            .collect();
        assert!(
            !owner_frames.is_empty(),
            "one method owns the shared base's counter: {env_frames:#?}"
        );
        assert!(
            !waiter_frames.is_empty(),
            "the other method waits on the shared base: {env_frames:#?}"
        );
        // The owner and the waiter are ONE method each (the poll repeats its
        // frame per changed tick — the method set is what the claim pins).
        let owner_names: std::collections::HashSet<&str> = owner_frames
            .iter()
            .map(|d| {
                if d.contains("landmark-cox-current") {
                    "landmark-cox-current"
                } else {
                    "cox-baseline-delta"
                }
            })
            .collect();
        let waiter_names: std::collections::HashSet<&str> = waiter_frames
            .iter()
            .map(|d| {
                if d.contains("landmark-cox-current") {
                    "landmark-cox-current"
                } else {
                    "cox-baseline-delta"
                }
            })
            .collect();
        assert_eq!(owner_names.len(), 1, "one base-owner: {env_frames:#?}");
        assert_eq!(waiter_names.len(), 1, "one base-waiter: {env_frames:#?}");
        assert!(
            owner_names != waiter_names,
            "the waiter is a DIFFERENT method: {env_frames:#?}"
        );
        assert!(
            env_frames
                .iter()
                .all(|d| !d.contains(&ENV_PROGRESS_WAITING)),
            "a non-owner of the base never reads the per-method layer waiting line: {env_frames:#?}"
        );
        let rows = repo.methods_for_run(summary.id).await.expect("methods");
        assert_eq!(rows.len(), 2);
        assert!(
            rows.iter().all(|r| r.state == "finished"),
            "both methods ran: {:?}",
            rows.iter()
                .map(|r| (r.method_id.clone(), r.state.clone()))
                .collect::<Vec<_>>()
        );
    }

    /// bug-download-messages 4 (audit 3): a CACHED base and layer (Ready, no
    /// bytes) send NO "downloading" frame — no frame on the first tick, no
    /// frame on the base→layer switch unless a download is in flight or
    /// bytes flowed (as on main).
    #[tokio::test]
    async fn cached_base_and_layer_send_no_downloading_frame() {
        let _g = rootfs::scoped_data_root(test_data_dir("env-cached-no-frame"));
        let pool = merged_pool().await;
        let runtime = Arc::new(RunRuntime::new());
        // No policies → both artifacts are Ready from the first poll (the
        // cache hit); the delay keeps the env phase alive across the 500 ms
        // polls so the poll's gating is what is under test.
        let env = Arc::new(FakeEnv::new(Duration::from_millis(1500)));
        let executor = Arc::new(FakeExecutor::new(Duration::ZERO));
        let req = cohort_run_request(&["landmark-cox-current"], 1, true);
        let summary = start_run(pool.clone(), runtime.clone(), env, executor, owner(), req)
            .await
            .expect("create");

        let repo = TxrRepository::new(pool.clone());
        let mut rx = runtime.subscribe(summary.id).expect("under cap → Some");
        let _ = wait_terminal(&repo, summary.id).await;
        let mut env_frames: Vec<String> = Vec::new();
        while let Ok(Ok(event)) = rx.try_recv() {
            let dbg = format!("{event:?}");
            if dbg.contains("event: progress") {
                env_frames.push(dbg);
            }
        }
        assert!(
            env_frames.is_empty(),
            "a cache hit sends no env progress frame at all: {env_frames:#?}"
        );
        let row = repo.methods_for_run(summary.id).await.expect("methods");
        assert_eq!(row[0].state, "finished");
    }

    #[tokio::test]
    async fn a_finished_train_method_records_its_timing_sample() {
        // qa-fixes2 ITEM-6 (R2-3): the estimate calibration memory — a
        // finished train-mode method's duration + the run's patient count and
        // CPU count land in `txr_timing_samples` (a reuse run never records:
        // it predicts alone and would skew the per-fold base).
        //
        // crosschecked-chances: the sample also carries the flag — a
        // LEARNING method (`fitted`) measured a run whose seconds include the
        // cross-check folds, a fixed-rule method measured the unchanged
        // one-call cost.
        let _g = rootfs::scoped_data_root(test_data_dir("timing-sample"));
        let pool = merged_pool().await;
        let runtime = Arc::new(RunRuntime::new());
        // Two methods at one lane: a per-method 5 s env "download" would
        // total ~10 s — over `wait_terminal`'s 10 s budget. The test is
        // about the RECORD, not the download delay.
        let env = Arc::new(FakeEnv::new(Duration::from_millis(20)));
        let executor = Arc::new(FakeExecutor::new(Duration::from_millis(30)));
        let req = cohort_run_request(&["landmark-cox-current", "ctdna-tf-four-group"], 1, true);
        let summary = start_run(pool.clone(), runtime, env, executor, owner(), req)
            .await
            .expect("create");
        let repo = TxrRepository::new(pool.clone());
        let _ = wait_terminal(&repo, summary.id).await;
        let samples = repo.timing_samples().await.expect("samples read");
        assert_eq!(samples.len(), 2, "one sample per finished method: {samples:?}");
        let learnt = samples.iter().find(|s| s.method_id == "landmark-cox-current").expect("learner");
        assert!(learnt.measured_ms > 0, "the run was measured: {}", learnt.measured_ms);
        assert!(learnt.patients > 0);
        assert!(learnt.cpus >= 1);
        assert!(learnt.crosschecked, "a fitted method's run included the folds");
        let fixed = samples.iter().find(|s| s.method_id == "ctdna-tf-four-group").expect("fixed-rule");
        assert!(!fixed.crosschecked, "a fixed-rule method's cost never changed");
    }

    #[tokio::test]
    async fn a_reuse_run_with_a_cohort_records_no_timing_sample() {
        // crosschecked-chances (audit 7): a Files-mode REUSE run carries the
        // cohort in `prepared.train`, so the record guard must be the run's
        // MODE — a reuse run never records (its seconds are the predict half,
        // never the train-mode cost; a tagged sample would feed the
        // train-mode median for a `fitted` method wrongly).
        let _g = rootfs::scoped_data_root(test_data_dir("timing-sample-reuse"));
        let pool = merged_pool().await;
        let runtime = Arc::new(RunRuntime::new());
        let env = Arc::new(FakeEnv::new(Duration::from_millis(20)));
        let executor = Arc::new(FakeExecutor::new(Duration::from_millis(30)));
        let run_dir = rootfs::data_root();
        let (asset_dir, digest) = fixture_asset(&run_dir);
        let req = cohort_reuse_request(&asset_dir, &digest, "landmark-cox-current");
        let summary = start_run(pool.clone(), runtime, env, executor, owner(), req)
            .await
            .expect("create");
        let repo = TxrRepository::new(pool.clone());
        let row = wait_terminal(&repo, summary.id).await;
        assert_eq!(row.status().expect("parses"), TxrRunStatus::Finished, "the reuse method ran");
        let samples = repo.timing_samples().await.expect("samples read");
        assert!(
            samples.is_empty(),
            "a reuse run records NO sample, even with a cohort: {samples:?}"
        );
    }

    #[tokio::test]
    async fn input_snapshot_keeps_copies_and_always_writes_the_canonical() {
        let dir = test_data_dir("snapshot");
        let _ = std::fs::remove_dir_all(&dir);
        let req = run_request(&["landmark-cox-current"], 3, true);
        let prepared = prepare_run(
            &req.input,
            &req.config,
            TxrRunMode::Train,
            &req.method_ids,
            &[],
        )
        .unwrap();
        write_input_snapshot(&dir, &req.input, prepared.train.as_ref().unwrap()).unwrap();
        let input = dir.join("input");
        for name in [
            "patients.csv",
            "values.csv",
            "features.csv",
            "measurements.csv",
        ] {
            assert!(input.join(name).exists(), "{name} written");
        }

        let dir2 = test_data_dir("snapshot-no-copies");
        let _ = std::fs::remove_dir_all(&dir2);
        let req2 = run_request(&["landmark-cox-current"], 3, false);
        let prepared2 = prepare_run(
            &req2.input,
            &req2.config,
            TxrRunMode::Train,
            &req2.method_ids,
            &[],
        )
        .unwrap();
        write_input_snapshot(&dir2, &req2.input, prepared2.train.as_ref().unwrap()).unwrap();
        assert!(
            !dir2.join("input").join("measurements.csv").exists(),
            "keep_copies=false → no uploaded copy (board K's promise)"
        );
        assert!(
            dir2.join("input").join("values.csv").exists(),
            "the canonical snapshot is the run's own record"
        );
    }

    #[tokio::test]
    async fn reuse_asset_verify_refusal_is_typed_before_any_spawn() {
        let _g = rootfs::scoped_data_root(test_data_dir("reuse-verify"));
        let pool = merged_pool().await;
        let runtime = Arc::new(RunRuntime::new());
        let env = Arc::new(FakeEnv::new(Duration::from_millis(10)));
        let executor = Arc::new(FakeExecutor::new(Duration::ZERO));
        // A tampered asset: the dir does not exist (the cleanest mismatch the
        // verify gate answers without touching the fixture bytes).
        let req = CreateRunRequest {
            mode: TxrRunMode::Reuse,
            input: TxrRunInput {
                patients: None,
                measurements: measurements_table(),
                predict_measurements: None,
                joins: Vec::new(),
                mapping: Vec::new(),
                keep_copies: false,
            },
            config: RunConfig {
                at_a_time: 2,
                ..Default::default()
            },
            method_ids: vec!["landmark-cox-current".to_string()],
            model_ids: vec![crate::modules::execution_engine::types::TxrModelAsset {
                model_id: "model-1".to_string(),
                host_dir: test_data_dir("no-such-directory").display().to_string(),
                tree_sha256: "bb".repeat(32),
                method_id: "landmark-cox-current".to_string(),
                method_version: "1.0.0".to_string(),
                env: TxrMethodEnv::digests("c".repeat(64), "d".repeat(64)),
                contract: "2.0".to_string(),
                conversions: Default::default(),
                method_facts: None,
                decision_day: None,
                features: Vec::new(),
            }],
            method_list_sequence: None,
        };
        let summary = start_run(pool.clone(), runtime, env, executor, owner(), req)
            .await
            .expect("create");
        let repo = TxrRepository::new(pool.clone());
        let row = wait_terminal(&repo, summary.id).await;
        assert_eq!(
            row.status().expect("parses"),
            TxrRunStatus::Finished,
            "all cannot-run → finished"
        );
        let methods = repo.methods_for_run(summary.id).await.expect("methods");
        assert_eq!(methods.len(), 1);
        assert_eq!(methods[0].state, "cannot_run");
        assert_eq!(
            methods[0].reason_code.as_deref(),
            Some("MODEL_TREE_READ_FAILED"),
            "the verify-before-bind refusal, typed, before any spawn"
        );
    }

    // ── a saved model runs in the image it was trained in ──────────────────

    /// This computer's chip type and the other one.
    fn host_and_other_arch() -> (&'static str, &'static str) {
        match envmanifest::EnvArch::host() {
            Some(envmanifest::EnvArch::Arm64) => ("arm64", "amd64"),
            _ => ("amd64", "arm64"),
        }
    }

    /// A saved model of `method` (a real verified tree under `root`) whose
    /// record names the layer file `layer` and the base file `base`.
    fn saved_model(
        root: &Path,
        model_id: &str,
        method: &str,
        layer: &str,
        base: &str,
        arch: Option<&str>,
    ) -> crate::modules::execution_engine::types::TxrModelAsset {
        let (dir, digest) = fixture_asset(&root.join(model_id));
        crate::modules::execution_engine::types::TxrModelAsset {
            model_id: model_id.to_string(),
            host_dir: dir.display().to_string(),
            tree_sha256: digest,
            method_id: method.to_string(),
            method_version: "1.0.0".to_string(),
            env: TxrMethodEnv {
                base_digest: base.to_string(),
                layer_digest: layer.to_string(),
                method_version: Some("1.0.0".to_string()),
                arch: arch.map(str::to_string),
                layer_tag: Some(format!("{method}-1.0.0-{}-{}", arch.unwrap_or("amd64"), &layer[..12])),
                base_tag: None,
            },
            contract: "2.0".to_string(),
            conversions: Default::default(),
            // Saved with the facts its training run used.
            method_facts: Some(crate::modules::execution_engine::types::TxrMethodFacts::from_method(
                crate::modules::method_list::builtin().method(method).expect("a catalogue method"),
            )),
            decision_day: None,
            features: Vec::new(),
        }
    }

    fn reuse_request(
        assets: Vec<crate::modules::execution_engine::types::TxrModelAsset>,
    ) -> CreateRunRequest {
        CreateRunRequest {
            mode: TxrRunMode::Reuse,
            input: TxrRunInput {
                patients: None,
                measurements: measurements_table(),
                predict_measurements: None,
                joins: Vec::new(),
                mapping: Vec::new(),
                keep_copies: false,
            },
            config: RunConfig {
                at_a_time: 2,
                ..Default::default()
            },
            method_ids: Vec::new(),
            model_ids: assets,
            method_list_sequence: None,
        }
    }

    /// The base env id of a catalogue method (its language's base).
    fn base_id_of(method: &str) -> &'static str {
        let facts = crate::modules::method_list::builtin().method(method).expect("a catalogue method");
        envmanifest::EnvLanguage::from_catalogue(&facts.language)
            .expect("R or Python")
            .base_id()
    }

    #[tokio::test]
    async fn reuse_run_requests_the_recorded_digests() {
        let root = test_data_dir("reuse-recorded-digests");
        let _ = std::fs::remove_dir_all(&root);
        let _g = rootfs::scoped_data_root(root.clone());
        let pool = merged_pool().await;
        let env = Arc::new(FakeEnv::new(Duration::from_millis(10)));
        let executor = Arc::new(FakeExecutor::new(Duration::ZERO));
        let (host, _) = host_and_other_arch();
        let method = "landmark-cox-current";
        // Files the list does not name (an older layer and base).
        let (layer, base) = ("1a".repeat(32), "2b".repeat(32));
        let asset = saved_model(&root, "m-1", method, &layer, &base, Some(host));
        let summary = start_run(
            pool.clone(),
            Arc::new(RunRuntime::new()),
            env.clone(),
            executor,
            owner(),
            reuse_request(vec![asset.clone()]),
        )
        .await
        .expect("create");
        let repo = TxrRepository::new(pool.clone());
        let _ = wait_terminal(&repo, summary.id).await;

        let requested = env.requested();
        let base_id = base_id_of(method);
        assert!(
            requested.contains(&EnvRef {
                env_id: base_id.to_string(),
                oci_ref: format!("ghcr.io/tinnlab/txresbench-env@sha256:{base}"),
                digest: base.clone(),
                tag: None,
            }),
            "the recorded base file, by its sha256: {requested:?}"
        );
        assert!(
            requested.contains(&EnvRef {
                env_id: method.to_string(),
                oci_ref: format!("ghcr.io/tinnlab/txr-method-env-layers@sha256:{layer}"),
                digest: layer.clone(),
                tag: None,
            }),
            "the recorded layer file, by its sha256 (never the list's entry): {requested:?}"
        );
        assert_eq!(requested.len(), 2, "one base, one layer: {requested:?}");

        let rows = repo.methods_for_run(summary.id).await.expect("methods");
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.state, "finished");
        assert_eq!(row.env_layer_digest.as_deref(), Some(layer.as_str()));
        assert_eq!(row.env_base_digest.as_deref(), Some(base.as_str()));
        assert_eq!(row.env_method_version.as_deref(), Some("1.0.0"), "the model's recorded version");
        assert_eq!(row.env_arch.as_deref(), Some(host));
        assert_eq!(row.env_layer_tag, asset.env.layer_tag, "the model's recorded tag");
        assert_eq!(row.env_base_tag, None);
        // bug-download-messages 4: the denominator of an unknown-size
        // artifact is written by the env poll when it runs (0 — the UI then
        // reads "N MB" only); here the stub env answers before the first
        // 500 ms poll (the `biased` ensure arm wins), so the row keeps the
        // insert's null — the honest unchanged record of a no-poll phase.
        assert_eq!(row.bytes_total, None, "the list does not know the old file's size");
    }

    #[tokio::test]
    async fn two_models_of_one_method_bind_their_own_layers() {
        let root = test_data_dir("reuse-two-versions");
        let _ = std::fs::remove_dir_all(&root);
        let _g = rootfs::scoped_data_root(root.clone());
        let pool = merged_pool().await;
        let env = Arc::new(FakeEnv::new(Duration::from_millis(10)));
        let executor = Arc::new(FakeExecutor::new(Duration::ZERO));
        let (host, _) = host_and_other_arch();
        let method = "landmark-cox-current";
        let base = "2b".repeat(32);
        let (old, new) = ("1a".repeat(32), "3c".repeat(32));
        let assets = vec![
            saved_model(&root, "m-old", method, &old, &base, Some(host)),
            saved_model(&root, "m-new", method, &new, &base, Some(host)),
        ];
        let summary = start_run(
            pool.clone(),
            Arc::new(RunRuntime::new()),
            env.clone(),
            executor,
            owner(),
            reuse_request(assets),
        )
        .await
        .expect("create");
        let repo = TxrRepository::new(pool.clone());
        let _ = wait_terminal(&repo, summary.id).await;

        let layers: std::collections::BTreeSet<String> = env
            .requested()
            .into_iter()
            .filter(|r| r.env_id == method)
            .map(|r| r.digest)
            .collect();
        assert_eq!(
            layers,
            [old.clone(), new.clone()].into_iter().collect(),
            "each model asks for its own layer file"
        );
        let rows = repo.methods_for_run(summary.id).await.expect("methods");
        let by_id: std::collections::HashMap<_, _> =
            rows.iter().map(|r| (r.method_id.as_str(), r)).collect();
        assert_eq!(by_id["m-old"].state, "finished");
        assert_eq!(by_id["m-new"].state, "finished");
        assert_eq!(by_id["m-old"].env_layer_digest.as_deref(), Some(old.as_str()));
        assert_eq!(by_id["m-new"].env_layer_digest.as_deref(), Some(new.as_str()));
    }

    #[tokio::test]
    async fn reuse_fetch_failure_names_the_model_version() {
        let root = test_data_dir("reuse-fetch-failure");
        let _ = std::fs::remove_dir_all(&root);
        let _g = rootfs::scoped_data_root(root.clone());
        let pool = merged_pool().await;
        let env = Arc::new(FakeEnv::new(Duration::from_millis(10)));
        let method = "landmark-cox-current";
        // Offline and not cached: the layer download fails.
        env.set(method, EnvPolicy::Fail { code: "ENV_REPOSITORY_UNKNOWN" });
        let executor = Arc::new(FakeExecutor::new(Duration::ZERO));
        let (host, _) = host_and_other_arch();
        let other = crate::modules::method_list::builtin().images.envs
            .iter()
            .map(|e| e.method_id.as_str())
            .find(|m| *m != method && crate::modules::method_list::builtin().method(m).is_some())
            .expect("another listed method");
        // A model saved before the image facts were kept: the detail names
        // the model's recorded method version.
        let mut old = saved_model(&root, "m-old", method, &"5e".repeat(32), &"2b".repeat(32), None);
        old.env = TxrMethodEnv::digests("2b".repeat(32), "5e".repeat(32));
        old.method_version = "0.9.9".to_string();
        let assets = vec![
            saved_model(&root, "m-1", method, &"1a".repeat(32), &"2b".repeat(32), Some(host)),
            saved_model(&root, "m-2", other, &"4d".repeat(32), &"2b".repeat(32), Some(host)),
            old,
        ];
        let summary = start_run(
            pool.clone(),
            Arc::new(RunRuntime::new()),
            env,
            executor,
            owner(),
            reuse_request(assets),
        )
        .await
        .expect("create");
        let repo = TxrRepository::new(pool.clone());
        let _ = wait_terminal(&repo, summary.id).await;
        let rows = repo.methods_for_run(summary.id).await.expect("methods");
        let by_id: std::collections::HashMap<_, _> =
            rows.iter().map(|r| (r.method_id.as_str(), r)).collect();
        let failed = by_id["m-1"];
        assert_eq!(failed.state, "failed");
        assert_eq!(
            failed.reason_code.as_deref(),
            Some("ENV_REPOSITORY_UNKNOWN"),
            "the provider's code stays"
        );
        let detail = failed.reason_detail.as_deref().unwrap_or_default();
        assert!(
            detail.starts_with(&format!(
                "This saved model was trained with {method} 1.0.0; that environment could not be \
                 downloaded: connect and run again"
            )),
            "the detail names the model's method and version: {detail}"
        );
        assert_eq!(by_id["m-2"].state, "finished", "the other model still runs");
        let old = by_id["m-old"];
        assert_eq!(old.state, "failed");
        assert!(
            old.reason_detail.as_deref().unwrap_or_default().starts_with(&format!(
                "This saved model was trained with {method} 0.9.9; that environment could not be \
                 downloaded"
            )),
            "{:?}",
            old.reason_detail
        );
    }

    /// A stop of one saved model while its environment is being fetched sets
    /// that method's own stop signal (so a call still waiting on another
    /// model's download of the same env never starts one afterwards) and
    /// cancels only that model's own two files; the other model's calls are
    /// not stopped.
    #[tokio::test]
    async fn stopping_a_saved_model_stops_its_own_calls_and_cancels_only_its_files() {
        let root = test_data_dir("reuse-stop-own-files");
        let _ = std::fs::remove_dir_all(&root);
        let _g = rootfs::scoped_data_root(root.clone());
        let pool = merged_pool().await;
        let env = Arc::new(FakeEnv::new(Duration::from_secs(3)));
        let executor = Arc::new(FakeExecutor::new(Duration::ZERO));
        let (host, _) = host_and_other_arch();
        let method = "landmark-cox-current";
        let base = "2b".repeat(32);
        let (layer_a, layer_b) = ("1a".repeat(32), "3c".repeat(32));
        let assets = vec![
            saved_model(&root, "m-a", method, &layer_a, &base, Some(host)),
            saved_model(&root, "m-b", method, &layer_b, &base, Some(host)),
        ];
        let summary = start_run(
            pool.clone(),
            Arc::new(RunRuntime::new()),
            env.clone(),
            executor,
            owner(),
            reuse_request(assets),
        )
        .await
        .expect("create");
        // Both models are inside their (blocking) base ensure by now.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let drive = drive_for(summary.id).expect("the drive is live in the env phase");
        assert!(drive.signal_stop_method("m-b"), "m-b is stopped");
        let repo = TxrRepository::new(pool.clone());
        let _ = wait_terminal(&repo, summary.id).await;

        let base_id = base_id_of(method);
        let stops = env.stopped(base_id);
        assert_eq!(stops.len(), 2, "one base call per model: {stops:?}");
        assert_eq!(
            stops.iter().filter(|s| **s).count(),
            1,
            "exactly the stopped model's call got its stop signal: {stops:?}"
        );
        let cancelled = env.cancelled_files();
        assert!(
            cancelled.contains(&(method.to_string(), layer_b.clone())),
            "the stopped model's own layer file is cancelled: {cancelled:?}"
        );
        assert!(
            cancelled.contains(&(base_id.to_string(), base.clone())),
            "and its base file: {cancelled:?}"
        );
        assert!(
            !cancelled.iter().any(|(_, d)| *d == layer_a),
            "the other model's layer file is never cancelled: {cancelled:?}"
        );
        let rows = repo.methods_for_run(summary.id).await.expect("methods");
        let by_id: std::collections::HashMap<_, _> =
            rows.iter().map(|r| (r.method_id.as_str(), r)).collect();
        assert_eq!(by_id["m-b"].state, "stopped");
        assert_eq!(by_id["m-a"].state, "finished", "the other model runs on");
    }

    #[tokio::test]
    async fn other_arch_record_is_refused_before_any_download() {
        let root = test_data_dir("reuse-other-arch");
        let _ = std::fs::remove_dir_all(&root);
        let _g = rootfs::scoped_data_root(root.clone());
        let pool = merged_pool().await;
        let env = Arc::new(FakeEnv::new(Duration::from_millis(10)));
        let executor = Arc::new(FakeExecutor::new(Duration::ZERO));
        let (host, other_arch) = host_and_other_arch();
        let method = "landmark-cox-current";
        let assets = vec![
            saved_model(&root, "m-other-chip", method, &"1a".repeat(32), &"2b".repeat(32), Some(other_arch)),
            saved_model(&root, "m-this-chip", method, &"3c".repeat(32), &"2b".repeat(32), Some(host)),
        ];
        let summary = start_run(
            pool.clone(),
            Arc::new(RunRuntime::new()),
            env.clone(),
            executor,
            owner(),
            reuse_request(assets),
        )
        .await
        .expect("create");
        let repo = TxrRepository::new(pool.clone());
        let _ = wait_terminal(&repo, summary.id).await;
        let rows = repo.methods_for_run(summary.id).await.expect("methods");
        let by_id: std::collections::HashMap<_, _> =
            rows.iter().map(|r| (r.method_id.as_str(), r)).collect();
        let refused = by_id["m-other-chip"];
        assert_eq!(refused.state, "cannot_run");
        assert_eq!(refused.reason_code.as_deref(), Some("ENV_UNKNOWN"));
        assert_eq!(
            refused.reason_detail.as_deref(),
            Some(
                super::super::envimage::other_arch_message(
                    envmanifest::EnvArch::parse(other_arch).unwrap(),
                    envmanifest::EnvArch::parse(host).unwrap(),
                )
                .as_str()
            )
        );
        assert!(
            env.requested().iter().all(|r| r.digest != "1a".repeat(32)),
            "nothing of the other chip's model is downloaded"
        );
        assert_eq!(by_id["m-this-chip"].state, "finished", "the other model still runs");
    }

    // ── ITEM-9: the executor over scripted sandbox calls ────────────────────

    /// One scripted sandbox call (the assertion side of the seam): what the
    /// executor handed the sandbox, + the request's own understanding of its
    /// task (the mount + the fit-model-out request).
    #[derive(Debug, Clone, PartialEq)]
    pub(super) struct SeamCall {
        pub(super) mode: MethodRunMode,
        /// The `ModelMount{host, digest}` of a reuse call (None for a fit).
        mount: Option<(String, String)>,
        /// The fit writes its `/model` into this dir (None for a reuse call).
        model_out: Option<std::path::PathBuf>,
        /// The scored ids the fake read from `test/patients.csv` (the rows
        /// the predictions.csv must answer, exactly).
        scored: Vec<String>,
        /// The params.json the executor wrote for the call.
        params: serde_json::Value,
        /// The training files present? (combined mode writes train/ too).
        has_train: bool,
    }

    /// The scripted [`StackRunSeam`]: reads the request's bundle, emits a
    /// deterministic `predictions.csv` + `run.json`, verifies + records the
    /// mount, writes a `/model` tree on fit — the bwrap-free executor half
    /// (the ITEM-8 FakeEnv/FakeExecutor pattern; TEST-EE-18's loopback-free
    /// fixture.
    pub(super) struct FakeStackRunSeam {
        pub(super) calls: Arc<Mutex<Vec<SeamCall>>>,
        /// `Some` = the next call fails with this `(exit_code, timed_out)`.
        fail: Arc<Mutex<Option<(i32, bool)>>>,
        /// `Some((call_index, exit_code, timed_out))` = the call at this
        /// 0-based index among the seam's calls fails (a reuse run's cohort
        /// call is index 1); the alternative to [`fail`] for a failure that
        /// must come AFTER an earlier successful call. Only one of the two
        /// may be set in a test.
        pub(super) fail_at: Arc<Mutex<Option<(usize, i32, bool)>>>,
    }

    impl FakeStackRunSeam {
        pub(super) fn new() -> Arc<Self> {
            Arc::new(Self {
                calls: Arc::new(Mutex::new(Vec::new())),
                fail: Arc::new(Mutex::new(None)),
                fail_at: Arc::new(Mutex::new(None)),
            })
        }
    }

    impl FakeStackRunSeam {
        fn read_params(bundle_dir: &Path) -> serde_json::Value {
            std::fs::read_to_string(bundle_dir.join("params.json"))
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_else(|| serde_json::json!({}))
        }

        /// The scored ids of `bundle_dir/test/patients.csv` (column 0).
        fn read_scored(bundle_dir: &Path) -> Vec<String> {
            let text = std::fs::read_to_string(bundle_dir.join("test").join("patients.csv"))
                .unwrap_or_default();
            text.lines()
                .skip(1)
                .filter(|l| !l.trim().is_empty())
                .map(|l| l.split(',').next().unwrap_or_default().to_string())
                .collect()
        }

        /// A valid scripted output: one row per scored patient, risk varying
        /// (the `>= 5 scored` constant-risk rule), the declared columns
        /// present (the method in the tests declares risk + call — the fake
        /// writes the superset the two test methods need).
        fn write_predictions(outputs_dir: &Path, scored: &[String]) -> std::io::Result<()> {
            let mut csv = String::from(
                "patient_id,risk,risk_progression,risk_death,p_progression_H238,p_death_H238,call,note\n",
            );
            for (i, id) in scored.iter().enumerate() {
                let risk = 0.1 + (i as f64) * 0.05;
                // A fixed cycle keeps the probability inside [0, 1] whatever
                // the cohort size (the validation's probability band).
                let prob = 0.2 + ((i % 12) as f64) * 0.05;
                csv.push_str(&format!("{id},{risk},{risk},{risk},{prob},{prob},1,\n"));
            }
            std::fs::create_dir_all(outputs_dir)?;
            std::fs::write(outputs_dir.join("predictions.csv"), csv)?;
            std::fs::write(outputs_dir.join("run.json"), "{\"fixture\": true}")?;
            Ok(())
        }
    }

    #[async_trait]
    impl StackRunSeam for FakeStackRunSeam {
        async fn run(
            &self,
            req: &MethodRunRequest,
            _job_id: Uuid,
            sink: Arc<dyn ProgressSink>,
        ) -> Result<MethodRunResult, AppError> {
            let scored = Self::read_scored(&req.bundle_dir);
            let params = Self::read_params(&req.bundle_dir);
            let has_train = req.bundle_dir.join("train").is_dir();
            let call_index = {
                let mut calls = self.calls.lock().unwrap_or_else(|e| e.into_inner());
                calls.push(SeamCall {
                    mode: req.mode,
                    mount: req
                        .model
                        .as_ref()
                        .map(|m| (m.host_path.display().to_string(), m.tree_sha256.clone())),
                    model_out: req.model_out_dir.clone(),
                    scored: scored.clone(),
                    params,
                    has_train,
                });
                calls.len() - 1
            };
            // The mount is verified like the service's verify-before-bind.
            if let Some(m) = &req.model {
                let digest = crate::modules::sandbox::stack::tree_sha256(&m.host_path)?;
                if digest != m.tree_sha256 {
                    return Err(AppError::new(
                        axum::http::StatusCode::BAD_REQUEST,
                        "MODEL_VERIFY_FAILED",
                        format!("fixture: digest mismatch of {}", m.host_path.display()),
                    ));
                }
            }
            let model_out_digest = if let Some(mdir) = &req.model_out_dir {
                let dir_err =
                    |e: std::io::Error| AppError::internal_error(format!("fixture model dir: {e}"));
                std::fs::create_dir_all(mdir).map_err(dir_err)?;
                std::fs::write(mdir.join("model.rds"), "fixture-model").map_err(dir_err)?;
                Some(crate::modules::sandbox::stack::tree_sha256(mdir)?)
            } else {
                None
            };
            // The log line + milestone ride the sink (CONS-EE-5's frames);
            // the milestone id follows the call mode exactly like the real
            // wrapper's `sigbench_mode` (stack.rs): fit vs predict.
            sink.progress(ProgressFrame {
                phase: crate::modules::sandbox::service::LOG_PHASE_STDOUT.to_string(),
                pct: None,
                message: Some("fixture says hi".to_string()),
            });
            sink.milestone(MilestoneFrame {
                id: match req.mode {
                    MethodRunMode::FitOnly => "fit",
                    _ => "predict",
                }
                .to_string(),
                status: "done".to_string(),
                detail: serde_json::Value::Null,
            });
            // The scripted failure arm (a non-zero exit / a timeout): the
            // indexed [`fail_at`] (a call AFTER an earlier success) wins over
            // the next-call [`fail`]; the tests set only one of the two.
            let (exit_code, timed_out) = {
                let at = self.fail_at.lock().unwrap_or_else(|e| e.into_inner());
                match *at {
                    Some((i, c, t)) if i == call_index => (c, t),
                    _ => self
                        .fail
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take()
                        .unwrap_or((0, false)),
                }
            };
            if exit_code != 0 || timed_out {
                // A failed call writes the outputs the sandbox would have — a
                // partial file is exactly what a real timeout leaves behind.
            } else {
                Self::write_predictions(&req.outputs_dir, &scored)
                    .map_err(|e| AppError::internal_error(format!("fixture outputs: {e}")))?;
            }
            Ok(MethodRunResult {
                exit_code,
                stderr: if exit_code != 0 {
                    "fixture boom\nline two\n".to_string()
                } else {
                    String::new()
                },
                stdout: String::new(),
                stdout_truncated: false,
                stderr_truncated: false,
                timed_out,
                duration_ms: 42,
                base_env_digest: "a".repeat(64),
                layer_env_digest: "b".repeat(64),
                model_verified: req.model.is_some(),
                model_out_digest,
            })
        }
    }

    /// The scripted-`MethodRunContext` helper (the executor unit fixture does
    /// not need the lane/admission wiring — ctx construction is IN this file).
    /// The cancel SENDER is returned alongside, and the caller keeps it alive
    /// for the `execute` call (a dropped sender makes `cancel.changed()`
    /// error immediately, which the executor reads as an abort).
    pub(super) fn executor_ctx(
        run_dir: &Path,
        method_id: &str,
        train: Option<Arc<CanonicalBundle>>,
        predict: Option<Arc<CanonicalBundle>>,
        predict_patients: Option<Arc<[CanonicalPatient]>>,
        save_models: bool,
        target: RunTarget,
    ) -> (MethodRunContext, watch::Sender<bool>) {
        let (cancel_tx, cancel) = watch::channel(false);
        (
            MethodRunContext {
                run_id: Uuid::new_v4(),
                method_id: method_id.to_string(),
                label: method_id.to_string(),
                version: "2.0.0".to_string(),
                group: "fixture".to_string(),
                min_draws: 2,
                env: EnvFacts {
                    base: crate::modules::sandbox::stack::EnvRef {
                        env_id: "base-r".to_string(),
                        oci_ref: "ghcr.io/fixture/base-r@sha256:abc".to_string(),
                        digest: "c".repeat(64),
                        tag: None,
                    },
                    layer: crate::modules::sandbox::stack::EnvRef {
                        env_id: "layer".to_string(),
                        oci_ref: "ghcr.io/fixture/layer".to_string(),
                        digest: "d".repeat(64),
                        tag: None,
                    },
                    base_digest: "c".repeat(64),
                    layer_digest: "d".repeat(64),
                    image: TxrMethodEnv::digests("c".repeat(64), "d".repeat(64)),
                },
                job_id: Uuid::new_v4(),
                cancel,
                config: RunConfig {
                    decision_day: 56.0,
                    look_ahead_day: 238.0,
                    save_models,
                    ..Default::default()
                },
                cpus: 4,
                train,
                predict,
                predict_patients,
                run_dir: run_dir.to_path_buf(),
                save_models,
                target,
                sink: RunMethodSink::channel().0,
                list: crate::modules::method_list::current(),
                marker_plan: None,
            },
            cancel_tx,
        )
    }

    /// The executor's per-method dir skeleton (bundles/output/models).
    pub(super) fn make_method_dirs(run_dir: &Path, method_id: &str) -> (PathBuf, PathBuf, PathBuf) {
        let bundles = run_dir.join("bundles").join(method_id);
        let outputs = run_dir.join("output").join(method_id);
        let models = run_dir.join("models").join(method_id);
        std::fs::create_dir_all(&bundles).unwrap();
        std::fs::create_dir_all(&outputs).unwrap();
        std::fs::create_dir_all(&models).unwrap();
        (bundles, outputs, models)
    }

    /// The executor fixture's pre-run milestone: the trained `CanonicalBundle`
    /// (the cohort fixture, validated like the run start's, tightened to the
    /// 30-patient cohort so the train bundle LEARNS both outcomes and
    /// each cross-fit fold's rest subset stays learnable).
    async fn executor_prepared(method_id: &str) -> PreparedRun {
        let req = cohort_run_request(&[method_id], 2, true);
        prepare_run(
            &req.input,
            &req.config,
            TxrRunMode::Train,
            &req.method_ids,
            &[],
        )
        .expect("the cohort fixture validates + classifies")
    }

    #[tokio::test]
    async fn executor_drives_risk_only_method_to_recalibrated_predictions() {
        let _g = rootfs::scoped_data_root(test_data_dir("executor-train"));
        let pool = merged_pool().await;
        let seam = FakeStackRunSeam::new();
        let exec = StackMethodExecutor::with_seam(pool, seam.clone());
        let prepared = executor_prepared("ctdna-tf-four-group").await;
        let facts = crate::modules::method_list::builtin()
            .method("ctdna-tf-four-group")
            .expect("facts");
        let train = Arc::clone(
            prepared
                .train
                .as_ref()
                .expect("the cohort fixture's train side"),
        );
        let run_dir = rootfs::data_root();
        let bundles = run_dir.join("bundles").join("ctdna-tf-four-group");
        let outputs = run_dir.join("output").join("ctdna-tf-four-group");
        let models = run_dir.join("models").join("ctdna-tf-four-group");
        std::fs::create_dir_all(&bundles).unwrap();
        std::fs::create_dir_all(&outputs).unwrap();
        std::fs::create_dir_all(&models).unwrap();

        let (ctx, _cancel) = executor_ctx(
            &run_dir,
            "ctdna-tf-four-group",
            prepared.train,
            None,
            None,
            true,
            RunTarget::TrainMethod,
        );
        let outcome = exec
            .execute(ctx)
            .await
            .expect("the executor outcome is an Ok verdict");
        assert_eq!(outcome.state, TxrMethodState::Finished);
        assert!(outcome.reason.is_none());
        assert_eq!(outcome.exit_code, Some(0));
        assert_eq!(
            outcome.prob_source,
            Some(TxrProbSource::Recalibrated),
            "risk-only method → the conversion band fills the column"
        );
        let cov = outcome.coverage.expect("coverage");
        assert_eq!(
            (cov.scored, cov.eligible),
            (30, 30),
            "every cohort patient is scored + converted"
        );
        assert_eq!(outcome.task, Some(TxrTask::Pfs));
        let model = outcome.model.expect("save_models → produced model");
        assert_eq!(model.trained_on_patients, 30);
        assert_eq!(model.model_out_digest.len(), 64);
        assert!(model.size_bytes > 0, "the /model tree has bytes");
        assert!(model.own_auc.is_some(), "own-data AUC computed from scores");

        // The call sequence: fit (FitOnly) → training scores (ReuseModel over
        // the cohort) → final predict (ReuseModel over the surface).
        let calls = seam.calls.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(calls.len(), 3, "fit + score + final predict");
        assert_eq!(calls[0].mode, MethodRunMode::FitOnly);
        assert!(calls[0].model_out.is_some());
        assert!(calls[0].mount.is_none());
        assert!(calls[0].has_train, "fit sees the train bundle");
        assert_eq!(calls[1].mode, MethodRunMode::ReuseModel);
        assert!(calls[1].mount.is_some());
        assert_eq!(
            calls[1].scored.len(),
            30,
            "the training-score call scores the cohort"
        );
        assert!(!calls[1].has_train, "a reuse call never sees /input/train");
        assert_eq!(calls[2].mode, MethodRunMode::ReuseModel);
        assert_eq!(calls[2].scored.len(), 30);
        // The params carry the run's contract facts (landmark + horizon).
        for c in calls.iter() {
            assert_eq!(c.params["landmark_day"], 56.0);
            assert_eq!(c.params["horizons"], serde_json::json!([238.0]));
            assert_eq!(c.params["seed"], 1);
        }
        drop(calls);

        // The fitted conversions are recorded beside the column (the save
        // flow keeps them with the model): one map per need the training
        // scores cover — the cohort learns progression and death, the method
        // has no native probability — and the SHOWN key's map is the FULL
        // conversion on all cohort scores (the record, exactly as today).
        let recorded = predictions::read_conversions(&run_dir, "ctdna-tf-four-group")
            .expect("the recorded conversions read");
        assert_eq!(
            recorded.keys().collect::<Vec<_>>(),
            vec!["death@238", "progression@238"],
            "one map per need, the shown (progression, 238) included"
        );
        assert!(recorded.values().all(|c| c.n > 0), "each map learned from patients");
        assert_ne!(recorded["death@238"], recorded["progression@238"]);
        // The SHOWN chance (brief 3): each patient's score is the cohort
        // predict's (its own fixed-rule value), converted by the patient's
        // OWN fold's conversion — fitted on the OTHER folds' patients, so
        // the recorded full map is NOT what made the column.
        let (folds, train_bundle, _, _) = fixture_crosscheck(&train, facts);
        let fold_of = fold_of_patients(&train_bundle, &folds);
        let calls = seam.calls.lock().unwrap_or_else(|e| e.into_inner());
        let cohort_scored = calls[1].scored.clone();
        drop(calls);
        let outcomes_csv = bundle::parse_csv(
            &train_bundle
                .files
                .iter()
                .find(|f| f.name == "outcomes.csv")
                .expect("outcomes.csv")
                .csv,
        )
        .expect("the bundle's own CSV parses");
        let spec = predictions::PredictionSpec::new(facts);
        let cohort_map: BTreeMap<String, Option<f64>> = cohort_scored
            .iter()
            .map(|id| (id.clone(), seam_risk(&cohort_scored, id)))
            .collect();
        let full_conversion = predictions::fit_recalibration(
            &spec,
            &outcomes_csv,
            &cohort_map,
            "progression",
            Some(238.0),
        )
        .expect("the full conversion fits");
        assert_eq!(
            recorded["progression@238"], full_conversion,
            "conversions.json stays the full conversion on all cohort scores"
        );
        let fold_conversions: Vec<_> = (0..predictions::CROSS_FIT_FOLDS)
            .map(|k| {
                let others: BTreeMap<String, Option<f64>> = cohort_map
                    .iter()
                    .filter(|(id, _)| fold_of.get(id.as_str()).copied() != Some(k))
                    .map(|(id, r)| (id.clone(), *r))
                    .collect();
                predictions::fit_recalibration(
                    &spec,
                    &fold_calibration_outcomes(&outcomes_csv, &fold_of, k),
                    &others,
                    "progression",
                    Some(238.0),
                )
                .expect("the fold conversion fits")
            })
            .collect();
        let raw = std::fs::read_to_string(outputs.join("predictions.csv")).unwrap();
        let raw = bundle::parse_csv(&raw).unwrap();
        let chance = std::fs::read_to_string(outputs.join("chance.csv")).unwrap();
        let chance = bundle::parse_csv(&chance).unwrap();
        let raw_ids = raw.col("patient_id").unwrap();
        let probs = chance.col("probability").unwrap();
        let mut differs = false;
        for (i, id) in raw_ids.iter().enumerate() {
            let k = *fold_of.get(id.as_str()).expect("a cohort patient's fold");
            let risk = seam_risk(&cohort_scored, id).expect("a cohort score");
            let want = fold_conversions[k]
                .apply(Some(risk))
                .expect("a scored risk");
            assert_eq!(
                probs[i],
                format!("{want:.6}"),
                "chance.csv = the fold's own conversion(score)"
            );
            let full_want = full_conversion.apply(Some(risk)).expect("a scored risk");
            if (full_want - want).abs() > 1e-9 {
                differs = true;
            }
        }
        assert!(
            differs,
            "the fold conversions differ from the full one on this cohort: the test must see it"
        );
        // The method's own results are recorded beside the chance column: its
        // score is the shown (cross-checked) risk — for this fixed-rule
        // method the cohort predict's own value, which on the cohort-as-
        // surface run equals the final call's file value per patient.
        let native = predictions::read_native_column(&run_dir, "ctdna-tf-four-group")
            .expect("native.csv recorded for a finished train method");
        let raw_ids = raw.col("patient_id").unwrap();
        let risks = raw.col("risk").unwrap();
        assert_eq!(native.rows.len(), raw_ids.len());
        for (i, id) in raw_ids.iter().enumerate() {
            let row = native.rows.iter().find(|n| &n.patient_id == id).expect("every patient");
            assert_eq!(row.score, bundle::parse_number(&risks[i]), "the score is the method's own risk");
        }
        assert_eq!(native.has_call, raw.has("call"), "a call column only when the output had one");
    }

    // ── the cross-checked chances (brief 3): what the executor shows ────────

    /// The scripted seam's deterministic per-call risk of a patient: the
    /// value `write_predictions` derives from the patient's index in the
    /// call's scored (sorted) list. `None` = the patient is not in this
    /// call's surface.
    fn seam_risk(scored: &[String], patient: &str) -> Option<f64> {
        let i = scored.iter().position(|s| s == patient)?;
        Some(0.1 + (i as f64) * 0.05)
    }

    /// The scripted seam's deterministic per-call native probability (the
    /// same index formula as the risk).
    fn seam_prob(scored: &[String], patient: &str) -> Option<f64> {
        let i = scored.iter().position(|s| s == patient)?;
        Some(0.2 + ((i % 12) as f64) * 0.05)
    }

    /// The cross-check facts `execute_train` derives for a method on the
    /// cohort fixture — ONE construction (method_bundles + needs_list +
    /// `run_task` + [`cohort_folds`]) so a test recomputes exactly the folds,
    /// strata outcome and needs the executor used.
    fn fixture_crosscheck(
        train: &CanonicalBundle,
        facts: &Method,
    ) -> (
        Vec<usize>,
        bundle::TrainBundle,
        bundle::BundleSettings,
        Vec<(String, Option<f64>)>,
    ) {
        let config = RunConfig {
            decision_day: 56.0,
            look_ahead_day: 238.0,
            save_models: true,
            ..Default::default()
        };
        let settings = train_call_bundle_settings(&config, detect_cpus(), facts, train, None);
        let bundles =
            method_bundles(train, None, facts, &settings, facts.min_draws).expect("bundles");
        let needs = needs_list(facts, &bundles.train.outcomes, &settings);
        let displayed = run_task(facts, TxrEndpoint::Pfs, settings.look_ahead_day);
        let folds = cohort_folds(&bundles.train, &needs, &displayed, &settings)
            .expect("the fixture cohort passes the cross-check");
        (folds, bundles.train, settings, needs)
    }

    /// The cohort patient's fold, in the ONE patient/fold order
    /// ([`fixture_crosscheck`] built it).
    fn fold_of_patients(
        train_bundle: &bundle::TrainBundle,
        folds: &[usize],
    ) -> BTreeMap<String, usize> {
        train_bundle
            .patient_ids
            .iter()
            .zip(folds)
            .map(|(id, k)| (id.clone(), *k))
            .collect()
    }

    /// The outcomes table of ONE fold's calibration in the tests (F4): the
    /// rows of the OTHER folds' patients — the same filtering the executor
    /// applies, so the recomputed fold conversion's IPCW weights come from
    /// the other folds' censoring estimate only, never the held-out fold's.
    fn fold_calibration_outcomes(
        outcomes: &bundle::CsvTable,
        fold_of: &BTreeMap<String, usize>,
        k: usize,
    ) -> bundle::CsvTable {
        let other: std::collections::BTreeSet<String> = fold_of
            .iter()
            .filter(|(_, kk)| **kk != k)
            .map(|(id, _)| id.clone())
            .collect();
        predictions::outcomes_for_patients(outcomes, &other)
    }

    /// The Mann–Whitney AUC of (score, label) pairs, ties half-counted (the
    /// engine's own-`own_auc` math, independent here so the test proves the
    /// number equals the AUC of the shown stitched values).
    fn auc_of(pairs: &[(f64, f64)]) -> f64 {
        let mut wins = 0.0;
        let mut ties = 0.0;
        let mut cmps = 0.0;
        for i in 0..pairs.len() {
            for j in 0..pairs.len() {
                if i == j || pairs[i].1 == pairs[j].1 {
                    continue;
                }
                let (a, b) = (pairs[i].0, pairs[j].0);
                let hi = if pairs[i].1 > pairs[j].1 {
                    a > b
                } else {
                    a < b
                };
                cmps += 1.0;
                if hi {
                    wins += 1.0;
                } else if a == b {
                    ties += 1.0;
                }
            }
        }
        (wins + ties * 0.5) / cmps
    }

    /// The pfs label of one training row at the run's look-ahead day (the
    /// `own_auc` IPCW rule's binary: event by h → 1, event-free beyond h →
    /// 0, censored before h → dropped).
    fn pfs_label(lbl: &predictions::TrainingLabel, h: f64) -> Option<f64> {
        let (t, e) = (lbl.pfs_time?, lbl.pfs_event?);
        if t <= h {
            (e == 1.0).then_some(1.0)
        } else {
            Some(0.0)
        }
    }

    #[tokio::test]
    async fn executor_native_method_reports_native_source_with_crossfit() {
        let _g = rootfs::scoped_data_root(test_data_dir("executor-native"));
        let pool = merged_pool().await;
        let seam = FakeStackRunSeam::new();
        let exec = StackMethodExecutor::with_seam(pool, seam.clone());
        let prepared = executor_prepared("jm-lme").await; // declares p_progression_H*
        let facts = crate::modules::method_list::builtin()
            .method("jm-lme")
            .expect("facts");
        let train = Arc::clone(
            prepared
                .train
                .as_ref()
                .expect("the cohort fixture's train side"),
        );
        let run_dir = rootfs::data_root();
        make_method_dirs(&run_dir, "jm-lme");

        let (ctx, _cancel) = executor_ctx(
            &run_dir,
            "jm-lme",
            prepared.train,
            None,
            None,
            false,
            RunTarget::TrainMethod,
        );
        let outcome = exec.execute(ctx).await.expect("verdict");
        assert_eq!(outcome.state, TxrMethodState::Finished);
        assert_eq!(outcome.prob_source, Some(TxrProbSource::Native));
        // RENAMED for brief 3: a native LEARNER now CROSS-FITS (the reason in
        // a comment): it still needs death's conversion → the method is
        // fitted → the 3-fold cross-fit runs (engine.cpp's fitted branch); the
        // DISPLAYED column stays native. Fold calls: 3 × (fit + predict).
        let calls = seam.calls.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(calls.len(), 2 + 2 * predictions::CROSS_FIT_FOLDS);
        assert_eq!(calls[0].mode, MethodRunMode::FitOnly);
        let fold_fits = calls[1..1 + 2 * predictions::CROSS_FIT_FOLDS]
            .iter()
            .filter(|c| c.mode == MethodRunMode::FitOnly)
            .count();
        assert_eq!(fold_fits, predictions::CROSS_FIT_FOLDS);
        let full_scored = calls[calls.len() - 1].scored.clone();
        drop(calls);
        // The shown column is native and never converted, but the method
        // writes no probability for death: the cross-fit scores the run
        // already made give death its map (the package's one map per need,
        // no extra call), recorded for a later reuse — and no map for the
        // native progression.
        let recorded = predictions::read_conversions(&run_dir, "jm-lme").expect("recorded");
        assert_eq!(
            recorded.keys().collect::<Vec<_>>(),
            vec!["death@238"],
            "a map for the non-native need only"
        );
        assert_eq!(
            seam.calls.lock().unwrap_or_else(|e| e.into_inner()).len(),
            2 + 2 * predictions::CROSS_FIT_FOLDS,
            "no extra call for the extra map"
        );
        // The SHOWN progression column is the OOF native probability — each
        // cohort patient's value comes from its own fold's predict call, so
        // it differs from the full-fit column wherever the fold's index
        // rotated. Never the in-sample value the model was fitted on.
        let (folds, train_bundle, _, _) = fixture_crosscheck(&train, facts);
        let fold_of = fold_of_patients(&train_bundle, &folds);
        let calls = seam.calls.lock().unwrap_or_else(|e| e.into_inner());
        let chance = std::fs::read_to_string(run_dir.join("output/jm-lme/chance.csv")).unwrap();
        let chance = bundle::parse_csv(&chance).unwrap();
        let (ids, probs) = (
            chance.col("patient_id").unwrap(),
            chance.col("probability").unwrap(),
        );
        let mut differs = false;
        for (id, prob) in ids.iter().zip(probs) {
            let k = fold_of.get(id).expect("a cohort patient's fold");
            let fold_scored = &calls[2 + 2 * k].scored;
            let expected = seam_prob(fold_scored, id).expect("the fold scored the patient");
            assert_eq!(
                prob,
                &format!("{expected:.6}"),
                "{id}: the shown chance is the OOF native probability"
            );
            // The full-fit value would be the final call's index-based value.
            let full = seam_prob(&full_scored, id).expect("the final call scored the patient");
            if (full - expected).abs() > 1e-9 {
                differs = true;
            }
        }
        assert!(
            differs,
            "the OOF indices differ from the full-fit's on this cohort: the test must see a difference"
        );
    }

    /// Kind B: a fitted method that RETURNS its own probability (no need at
    /// all — `landmark-cox-current` declares both survival columns) now runs
    /// the SAME per-fold calls as the conversion band and shows the OOF
    /// native probability + call; it gains an `own_auc`, and the run still
    /// makes 2 + 2K container calls.
    #[tokio::test]
    async fn executor_native_learner_cross_fits_and_shows_out_of_fold_native_chances() {
        let _g = rootfs::scoped_data_root(test_data_dir("executor-native-kind-b"));
        let pool = merged_pool().await;
        let seam = FakeStackRunSeam::new();
        let exec = StackMethodExecutor::with_seam(pool, seam.clone());
        let prepared = executor_prepared("landmark-cox-current").await;
        let facts = crate::modules::method_list::builtin()
            .method("landmark-cox-current")
            .expect("facts");
        let train = Arc::clone(
            prepared
                .train
                .as_ref()
                .expect("the cohort fixture's train side"),
        );
        let run_dir = rootfs::data_root();
        make_method_dirs(&run_dir, "landmark-cox-current");

        let (mut ctx, _cancel) = executor_ctx(
            &run_dir,
            "landmark-cox-current",
            prepared.train,
            None,
            None,
            true,
            RunTarget::TrainMethod,
        );
        ctx.min_draws = facts.min_draws;
        let outcome = exec.execute(ctx).await.expect("verdict");
        assert_eq!(
            outcome.state,
            TxrMethodState::Finished,
            "{:?}",
            outcome.reason
        );
        assert_eq!(outcome.prob_source, Some(TxrProbSource::Native));
        assert_eq!(
            outcome.coverage.map(|c| (c.scored, c.eligible)),
            Some((30, 30))
        );
        let model = outcome.model.expect("save_models → produced model");
        assert!(
            model.own_auc.is_some(),
            "kind B now has an own_auc (the stitched OOF numbers, not None)"
        );

        // 1 main fit + K × (fold fit + fold predict) + 1 final predict.
        let calls = seam.calls.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            calls.len(),
            2 + 2 * predictions::CROSS_FIT_FOLDS,
            "2 + 2K runs"
        );
        assert_eq!(calls[0].mode, MethodRunMode::FitOnly);
        let fold_fits = calls[1..1 + 2 * predictions::CROSS_FIT_FOLDS]
            .iter()
            .filter(|c| c.mode == MethodRunMode::FitOnly)
            .count();
        assert_eq!(fold_fits, predictions::CROSS_FIT_FOLDS);
        let full_scored = calls[calls.len() - 1].scored.clone();
        drop(calls);

        // The shown chance = the OOF native probability (from each patient's
        // own fold predict call), never the full-fit column's value.
        let (folds, train_bundle, _, _) = fixture_crosscheck(&train, facts);
        let fold_of = fold_of_patients(&train_bundle, &folds);
        let calls = seam.calls.lock().unwrap_or_else(|e| e.into_inner());
        let chance =
            std::fs::read_to_string(run_dir.join("output/landmark-cox-current/chance.csv"))
                .unwrap();
        let chance = bundle::parse_csv(&chance).unwrap();
        let (ids, probs) = (
            chance.col("patient_id").unwrap(),
            chance.col("probability").unwrap(),
        );
        let mut oof_scores = Vec::new();
        let mut differs = false;
        for (id, prob) in ids.iter().zip(probs) {
            let k = fold_of.get(id).expect("a cohort patient's fold");
            let fold_scored = &calls[2 + 2 * k].scored;
            let expected = seam_prob(fold_scored, id).expect("the fold scored the patient");
            assert_eq!(
                prob,
                &format!("{expected:.6}"),
                "{id}: the shown chance is the OOF native probability"
            );
            let full = seam_prob(&full_scored, id).expect("the final call scored the patient");
            if (full - expected).abs() > 1e-9 {
                differs = true;
            }
            oof_scores.push((
                id.as_str(),
                seam_risk(fold_scored, id).expect("an OOF risk"),
            ));
        }
        assert!(
            differs,
            "the fold indices differ from the full-fit's on this cohort: the test must see a difference"
        );
        // The recorded own-results: the OOF score + call (the fixture writes
        // call=1), not the full-fit values.
        let native = predictions::read_native_column(&run_dir, "landmark-cox-current")
            .expect("native.csv recorded");
        assert!(native.has_call);
        for (id, _) in &oof_scores {
            let row = native
                .rows
                .iter()
                .find(|n| &n.patient_id == *id)
                .expect("every patient");
            let k = fold_of.get(*id).expect("fold");
            assert_eq!(
                row.score,
                seam_risk(&calls[2 + 2 * k].scored, id),
                "{id}: the own-results score is the OOF risk"
            );
            assert_eq!(row.call, Some(1), "{id}: the OOF call");
        }
        // The own_auc equals the AUC recomputed from the SAME stitched OOF
        // numbers against the labels.
        let outcomes_csv = bundle::parse_csv(
            &train_bundle
                .files
                .iter()
                .find(|f| f.name == "outcomes.csv")
                .expect("outcomes.csv")
                .csv,
        )
        .expect("the bundle's own CSV parses");
        let labels = predictions::training_labels(&outcomes_csv);
        let mut pairs = Vec::new();
        for lbl in &labels {
            let Some(label) = pfs_label(lbl, 238.0) else {
                continue;
            };
            let Some((_, risk)) = oof_scores.iter().find(|(id, _)| *id == lbl.patient_id) else {
                continue;
            };
            pairs.push((*risk, label));
        }
        let recomputed = auc_of(&pairs);
        assert_eq!(
            model.own_auc,
            Some(recomputed),
            "own_auc is the AUC of the shown stitched numbers"
        );
    }

    /// Kind A: a score-only learner shows the OOF risk converted by the
    /// fold's OWN conversion (fitted without that fold — never the full
    /// conversion for a cohort patient); the run's recorded conversions.json
    /// stays the FULL conversion on all OOF scores and the produced model
    /// digest is the main fit's tree's.
    #[tokio::test]
    async fn executor_score_only_learner_shows_the_folds_own_conversion() {
        let _g = rootfs::scoped_data_root(test_data_dir("executor-kind-a"));
        let pool = merged_pool().await;
        let seam = FakeStackRunSeam::new();
        let exec = StackMethodExecutor::with_seam(pool, seam.clone());
        let prepared = executor_prepared("crbm").await;
        let facts = crate::modules::method_list::builtin()
            .method("crbm")
            .expect("facts");
        let train = Arc::clone(
            prepared
                .train
                .as_ref()
                .expect("the cohort fixture's train side"),
        );
        let run_dir = rootfs::data_root();
        let (_, _, models) = make_method_dirs(&run_dir, "crbm");

        let (mut ctx, _cancel) = executor_ctx(
            &run_dir,
            "crbm",
            prepared.train,
            None,
            None,
            true,
            RunTarget::TrainMethod,
        );
        ctx.min_draws = facts.min_draws;
        let outcome = exec.execute(ctx).await.expect("verdict");
        assert_eq!(
            outcome.state,
            TxrMethodState::Finished,
            "{:?}",
            outcome.reason
        );
        assert_eq!(outcome.prob_source, Some(TxrProbSource::Recalibrated));
        let model = outcome.model.expect("save_models → produced model");

        // Call count unchanged for kind A: 2 + 2K.
        let calls = seam.calls.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(calls.len(), 2 + 2 * predictions::CROSS_FIT_FOLDS);
        drop(calls);

        // The per-fold conversions (fitted on the OTHER folds' OOF scores) and
        // the full conversion (ALL folds' OOF scores) — the exact maps the
        // executor fits, recomputed here from the seam's values.
        let (folds, train_bundle, _, _) = fixture_crosscheck(&train, facts);
        let fold_of = fold_of_patients(&train_bundle, &folds);
        let calls = seam.calls.lock().unwrap_or_else(|e| e.into_inner());
        let score_maps: Vec<BTreeMap<String, Option<f64>>> = (0..predictions::CROSS_FIT_FOLDS)
            .map(|k| {
                calls[2 + 2 * k]
                    .scored
                    .iter()
                    .map(|id| (id.clone(), seam_risk(&calls[2 + 2 * k].scored, id)))
                    .collect()
            })
            .collect();
        let outcomes_csv = bundle::parse_csv(
            &train_bundle
                .files
                .iter()
                .find(|f| f.name == "outcomes.csv")
                .expect("outcomes.csv")
                .csv,
        )
        .expect("the bundle's own CSV parses");
        let spec = predictions::PredictionSpec::new(facts);
        let full_conversion = predictions::fit_recalibration(
            &spec,
            &outcomes_csv,
            &score_maps
                .iter()
                .flat_map(|m| m.iter().map(|(id, r)| (id.clone(), *r)))
                .collect(),
            "progression",
            Some(238.0),
        )
        .expect("the full conversion fits");
        let fold_conversions: Vec<_> = (0..predictions::CROSS_FIT_FOLDS)
            .map(|k| {
                let others: BTreeMap<String, Option<f64>> = score_maps
                    .iter()
                    .enumerate()
                    .filter(|(j, _)| *j != k)
                    .flat_map(|(_, m)| m.iter().map(|(id, r)| (id.clone(), *r)))
                    .collect();
                predictions::fit_recalibration(
                    &spec,
                    &fold_calibration_outcomes(&outcomes_csv, &fold_of, k),
                    &others,
                    "progression",
                    Some(238.0),
                )
                .expect("the fold conversion fits")
            })
            .collect();
        // The fold conversion for fold k is NOT the full conversion, and it
        // never sees fold k's patients — its `n` is the other folds' usable
        // labels, so including fold k WOULD change the answer (a case where
        // the full map is not the honest one).
        let full_n = full_conversion.n;
        for (k, c) in fold_conversions.iter().enumerate() {
            assert_ne!(
                *c, full_conversion,
                "fold {k}: the fold's own conversion differs"
            );
            assert!(
                c.n < full_n && c.n > 0,
                "fold {k}: fitted without fold k ({n} vs {full_n})",
                n = c.n
            );
        }
        // conversions.json stays the FULL conversion (all OOF scores), the
        // produced model's map — never the per-fold ones.
        let recorded = predictions::read_conversions(&run_dir, "crbm").expect("recorded");
        assert_eq!(
            recorded.keys().collect::<Vec<_>>(),
            vec!["death@238", "progression@238"]
        );
        assert_eq!(
            recorded["progression@238"], full_conversion,
            "the recorded shown map is the full conversion on all OOF scores"
        );
        // The chance column: fold k's patients get fold k's conversion applied
        // to their OOF risk — and at least one of them differs from what the
        // full conversion would give.
        let chance = std::fs::read_to_string(run_dir.join("output/crbm/chance.csv")).unwrap();
        let chance = bundle::parse_csv(&chance).unwrap();
        let (ids, probs) = (
            chance.col("patient_id").unwrap(),
            chance.col("probability").unwrap(),
        );
        let mut differs = false;
        for (id, prob) in ids.iter().zip(probs) {
            let k = *fold_of.get(id).expect("a cohort patient's fold");
            let risk = seam_risk(&calls[2 + 2 * k].scored, id).expect("an OOF risk");
            let expected = fold_conversions[k]
                .apply(Some(risk))
                .expect("a scored risk");
            assert_eq!(
                prob,
                &format!("{expected:.6}"),
                "{id}: the fold's own conversion"
            );
            let full = full_conversion.apply(Some(risk)).expect("a scored risk");
            if (full - expected).abs() > 1e-9 {
                differs = true;
            }
        }
        assert!(
            differs,
            "some patient's chance differs from the full conversion's (the fold's conversion is the honest one)"
        );
        // The produced model's digest is the MAIN fit's tree (the folds fit
        // into .crossfit/<k> and never overwrite it).
        let digest =
            crate::modules::sandbox::stack::tree_sha256(&models).expect("the tree digests");
        assert_eq!(model.model_out_digest, digest);
        // And the own_auc uses the OOF risks — recomputed from them.
        let labels = predictions::training_labels(&outcomes_csv);
        let mut pairs = Vec::new();
        for lbl in &labels {
            let Some(label) = pfs_label(lbl, 238.0) else {
                continue;
            };
            let k = fold_of.get(lbl.patient_id.as_str()).expect("fold");
            let risk = seam_risk(&calls[2 + 2 * k].scored, &lbl.patient_id).expect("OOF risk");
            pairs.push((risk, label));
        }
        assert_eq!(model.own_auc, Some(auc_of(&pairs)));
    }

    /// Kind C: a fixed-rule method with a conversion need does no extra
    /// method runs — the one cohort predict stays — but its shown chances
    /// are the SAME cohort score converted by the fold's OWN conversion
    /// (fitted on the other folds' scores); `conversions.json` is the FULL
    /// conversion on all cohort scores.
    #[tokio::test]
    async fn executor_fixed_rule_cross_fits_its_conversion() {
        let _g = rootfs::scoped_data_root(test_data_dir("executor-kind-c"));
        let pool = merged_pool().await;
        let seam = FakeStackRunSeam::new();
        let exec = StackMethodExecutor::with_seam(pool, seam.clone());
        let prepared = executor_prepared("ctdna-tf-four-group").await;
        let facts = crate::modules::method_list::builtin()
            .method("ctdna-tf-four-group")
            .expect("facts");
        let train = Arc::clone(
            prepared
                .train
                .as_ref()
                .expect("the cohort fixture's train side"),
        );
        let run_dir = rootfs::data_root();
        make_method_dirs(&run_dir, "ctdna-tf-four-group");

        let (mut ctx, _cancel) = executor_ctx(
            &run_dir,
            "ctdna-tf-four-group",
            prepared.train,
            None,
            None,
            true,
            RunTarget::TrainMethod,
        );
        ctx.min_draws = facts.min_draws;
        let outcome = exec.execute(ctx).await.expect("verdict");
        assert_eq!(
            outcome.state,
            TxrMethodState::Finished,
            "{:?}",
            outcome.reason
        );
        assert_eq!(outcome.prob_source, Some(TxrProbSource::Recalibrated));

        // Call count unchanged for kind C: fit + cohort predict + final.
        let calls = seam.calls.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            calls.len(),
            3,
            "no extra calls for the cross-checked conversion"
        );
        let cohort_scored = calls[1].scored.clone();
        let full_scored = calls[2].scored.clone();
        drop(calls);
        assert_eq!(
            cohort_scored, full_scored,
            "surface = cohort: the same scored set"
        );

        let (folds, train_bundle, _, _) = fixture_crosscheck(&train, facts);
        let fold_of = fold_of_patients(&train_bundle, &folds);
        let outcomes_csv = bundle::parse_csv(
            &train_bundle
                .files
                .iter()
                .find(|f| f.name == "outcomes.csv")
                .expect("outcomes.csv")
                .csv,
        )
        .expect("the bundle's own CSV parses");
        let spec = predictions::PredictionSpec::new(facts);
        let cohort_map: BTreeMap<String, Option<f64>> = cohort_scored
            .iter()
            .map(|id| (id.clone(), seam_risk(&cohort_scored, id)))
            .collect();
        let full_conversion = predictions::fit_recalibration(
            &spec,
            &outcomes_csv,
            &cohort_map,
            "progression",
            Some(238.0),
        )
        .expect("the full conversion fits");
        let fold_conversions: Vec<_> = (0..predictions::CROSS_FIT_FOLDS)
            .map(|k| {
                let others: BTreeMap<String, Option<f64>> = cohort_map
                    .iter()
                    .filter(|(id, _)| fold_of.get(id.as_str()).copied() != Some(k))
                    .map(|(id, r)| (id.clone(), *r))
                    .collect();
                predictions::fit_recalibration(
                    &spec,
                    &fold_calibration_outcomes(&outcomes_csv, &fold_of, k),
                    &others,
                    "progression",
                    Some(238.0),
                )
                .expect("the fold conversion fits")
            })
            .collect();
        // The recorded shown map stays the FULL conversion (all cohort
        // scores) — the per-fold ones only shape the shown column.
        let recorded =
            predictions::read_conversions(&run_dir, "ctdna-tf-four-group").expect("recorded");
        assert_eq!(
            recorded["progression@238"], full_conversion,
            "conversions.json = the full conversion"
        );
        let chance =
            std::fs::read_to_string(run_dir.join("output/ctdna-tf-four-group/chance.csv")).unwrap();
        let chance = bundle::parse_csv(&chance).unwrap();
        let (ids, probs) = (
            chance.col("patient_id").unwrap(),
            chance.col("probability").unwrap(),
        );
        let mut differs = false;
        for (id, prob) in ids.iter().zip(probs) {
            let k = *fold_of.get(id).expect("a cohort patient's fold");
            let risk = seam_risk(&cohort_scored, id).expect("a cohort score");
            let expected = fold_conversions[k]
                .apply(Some(risk))
                .expect("a scored risk");
            assert_eq!(
                prob,
                &format!("{expected:.6}"),
                "{id}: the fold's own conversion"
            );
            let full = full_conversion.apply(Some(risk)).expect("a scored risk");
            if (full - expected).abs() > 1e-9 {
                differs = true;
            }
        }
        assert!(
            differs,
            "the fold conversions differ from the full one on this cohort: the test must see it"
        );
    }

    /// F1: with a SEPARATE predict file that does NOT contain the cohort, the
    /// final predict's rows never include the training patients — the
    /// own_auc must come out of the CHECKED rows first (the OOF numbers),
    /// never be computed from the final call's rows only (walking those lost
    /// the cohort, so own_auc was None in brief 3).
    #[tokio::test]
    async fn own_auc_survives_a_predict_file_without_the_cohort() {
        use crate::modules::file_validator::types::CanonicalValue;

        let _g = rootfs::scoped_data_root(test_data_dir("executor-own-auc-disjoint-predict"));
        let pool = merged_pool().await;
        let seam = FakeStackRunSeam::new();
        let exec = StackMethodExecutor::with_seam(pool, seam.clone());
        let prepared = executor_prepared("ctdna-tf-four-group").await;
        let facts = crate::modules::method_list::builtin()
            .method("ctdna-tf-four-group")
            .expect("facts");
        let train = Arc::clone(
            prepared
                .train
                .as_ref()
                .expect("the cohort fixture's train side"),
        );
        // A predict surface of the SAME shape under DIFFERENT patient ids
        // (X01..X30): the cohort is nowhere in the final predict call's rows.
        let predict = Arc::new(CanonicalBundle {
            patients: train
                .patients
                .iter()
                .map(|p| CanonicalPatient {
                    patient_id: format!("X{}", p.patient_id),
                    ..p.clone()
                })
                .collect(),
            values: train
                .values
                .iter()
                .map(|v| CanonicalValue {
                    patient_id: format!("X{}", v.patient_id),
                    ..v.clone()
                })
                .collect(),
            features: train.features.clone(),
        });
        let run_dir = rootfs::data_root();
        make_method_dirs(&run_dir, "ctdna-tf-four-group");

        let (mut ctx, _cancel) = executor_ctx(
            &run_dir,
            "ctdna-tf-four-group",
            prepared.train,
            Some(predict.clone()),
            None,
            true,
            RunTarget::TrainMethod,
        );
        ctx.min_draws = facts.min_draws;
        let outcome = exec.execute(ctx).await.expect("verdict");
        assert_eq!(
            outcome.state,
            TxrMethodState::Finished,
            "{:?}",
            outcome.reason
        );
        let model = outcome.model.expect("save_models → produced model");
        let calls = seam.calls.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(calls.len(), 3, "fit + cohort predict + final predict");
        let cohort_scored = calls[1].scored.clone();
        let full_scored = calls[2].scored.clone();
        drop(calls);
        assert!(
            cohort_scored.iter().all(|id| !id.starts_with('X')),
            "the cohort call scores the cohort"
        );
        assert!(
            full_scored.iter().all(|id| id.starts_with('X')),
            "the final call scores the separate predict file only (the cohort \
             is NOT in its rows — the F1 condition)"
        );
        assert!(
            cohort_scored.iter().all(|id| !full_scored.contains(id)),
            "the two surfaces are disjoint"
        );

        // The own_auc IS set and equals the AUC of the OOF numbers: per
        // cohort patient the one cohort predict's risk against the pfs label.
        let (folds, train_bundle, _, _) = fixture_crosscheck_for(&train, &predict, facts);
        let fold_of = fold_of_patients(&train_bundle, &folds);
        assert_eq!(fold_of.len(), 30);
        let cohort_map: BTreeMap<String, f64> = cohort_scored
            .iter()
            .map(|id| (id.clone(), seam_risk(&cohort_scored, id).expect("scored")))
            .collect();
        let outcomes_csv = bundle::parse_csv(
            &train_bundle
                .files
                .iter()
                .find(|f| f.name == "outcomes.csv")
                .expect("outcomes.csv")
                .csv,
        )
        .expect("the bundle's own CSV parses");
        let labels = predictions::training_labels(&outcomes_csv);
        let mut pairs = Vec::new();
        for lbl in &labels {
            let Some(label) = pfs_label(lbl, 238.0) else {
                continue;
            };
            let Some(risk) = cohort_map.get(&lbl.patient_id).copied() else {
                continue;
            };
            pairs.push((risk, label));
        }
        assert!(
            model.own_auc.is_some(),
            "own_auc is not lost with a separate predict file"
        );
        assert_eq!(
            model.own_auc,
            Some(auc_of(&pairs)),
            "own_auc = the AUC of the OOF numbers (the cohort's checked rows, \
             which the final call's rows do not contain)"
        );
    }

    /// Patients on the predict surface who were never trained on keep the
    /// final full-fit row converted with the FULL conversion — a fixed-rule
    /// method (kind C) with a predict file of C01..C33 while the cohort is
    /// C01..C30: the outsiders' chance is full_conversion(risk), never a fold
    /// conversion.
    #[tokio::test]
    async fn executor_outside_patients_keep_the_full_fit_conversion() {
        let _g = rootfs::scoped_data_root(test_data_dir("executor-outsiders"));
        let pool = merged_pool().await;
        let seam = FakeStackRunSeam::new();
        let exec = StackMethodExecutor::with_seam(pool, seam.clone());
        let mut measurements = cohort_measurements_table();
        for i in 31..=33 {
            for (day, value) in [("0", "100"), ("28", "110"), ("56", "105")] {
                measurements.rows.push(vec![
                    Some(format!("C{i:02}")),
                    Some(day.to_string()),
                    Some("14804-9".to_string()),
                    Some(value.to_string()),
                    Some("U/L".to_string()),
                ]);
            }
        }
        let mut req = cohort_run_request(&["ctdna-tf-four-group"], 2, true);
        req.input.predict_measurements = Some(measurements);
        let prepared = prepare_run(
            &req.input,
            &req.config,
            TxrRunMode::Train,
            &req.method_ids,
            &[],
        )
        .expect("the train request with a larger predict file validates");
        let facts = crate::modules::method_list::builtin()
            .method("ctdna-tf-four-group")
            .expect("facts");
        let train = Arc::clone(
            prepared
                .train
                .as_ref()
                .expect("the cohort fixture's train side"),
        );
        let predict = Arc::clone(prepared.predict.as_ref().expect("the predict file"));
        let run_dir = rootfs::data_root();
        make_method_dirs(&run_dir, "ctdna-tf-four-group");

        let (mut ctx, _cancel) = executor_ctx(
            &run_dir,
            "ctdna-tf-four-group",
            prepared.train,
            Some(predict.clone()),
            prepared.predict_patients.clone(),
            true,
            RunTarget::TrainMethod,
        );
        ctx.min_draws = facts.min_draws;
        let outcome = exec.execute(ctx).await.expect("verdict");
        assert_eq!(
            outcome.state,
            TxrMethodState::Finished,
            "{:?}",
            outcome.reason
        );
        assert_eq!(outcome.prob_source, Some(TxrProbSource::Recalibrated));

        let calls = seam.calls.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(calls.len(), 3);
        let cohort_scored = calls[1].scored.clone();
        let full_scored = calls[2].scored.clone();
        drop(calls);
        assert_eq!(cohort_scored.len(), 30, "the cohort call scores the cohort");
        assert_eq!(
            full_scored.len(),
            33,
            "the final call scores the full surface"
        );
        let outsiders: Vec<&String> = full_scored
            .iter()
            .filter(|id| !cohort_scored.contains(id))
            .collect();
        assert_eq!(outsiders.len(), 3);

        let (folds, train_bundle, _, _) = fixture_crosscheck_for(&train, &predict, facts);
        let fold_of = fold_of_patients(&train_bundle, &folds);
        let outcomes_csv = bundle::parse_csv(
            &train_bundle
                .files
                .iter()
                .find(|f| f.name == "outcomes.csv")
                .expect("outcomes.csv")
                .csv,
        )
        .expect("the bundle's own CSV parses");
        let spec = predictions::PredictionSpec::new(facts);
        let cohort_map: BTreeMap<String, Option<f64>> = cohort_scored
            .iter()
            .map(|id| (id.clone(), seam_risk(&cohort_scored, id)))
            .collect();
        let full_conversion = predictions::fit_recalibration(
            &spec,
            &outcomes_csv,
            &cohort_map,
            "progression",
            Some(238.0),
        )
        .expect("the full conversion fits");
        let fold_conversions: Vec<_> = (0..predictions::CROSS_FIT_FOLDS)
            .map(|k| {
                let others: BTreeMap<String, Option<f64>> = cohort_map
                    .iter()
                    .filter(|(id, _)| fold_of.get(id.as_str()).copied() != Some(k))
                    .map(|(id, r)| (id.clone(), *r))
                    .collect();
                predictions::fit_recalibration(
                    &spec,
                    &fold_calibration_outcomes(&outcomes_csv, &fold_of, k),
                    &others,
                    "progression",
                    Some(238.0),
                )
                .expect("the fold conversion fits")
            })
            .collect();
        let chance =
            std::fs::read_to_string(run_dir.join("output/ctdna-tf-four-group/chance.csv")).unwrap();
        let chance = bundle::parse_csv(&chance).unwrap();
        let (ids, probs) = (
            chance.col("patient_id").unwrap(),
            chance.col("probability").unwrap(),
        );
        assert_eq!(
            ids.len(),
            33,
            "the chance column keeps every surface patient"
        );
        for (id, prob) in ids.iter().zip(probs) {
            let outer = !cohort_scored.contains(id);
            let (risk, conversion) = if outer {
                (
                    seam_risk(&full_scored, id).expect("the final call scored the outsider"),
                    &full_conversion,
                )
            } else {
                let k = *fold_of.get(id).expect("a cohort patient's fold");
                (
                    seam_risk(&cohort_scored, id).expect("a cohort score"),
                    &fold_conversions[k],
                )
            };
            let expected = conversion.apply(Some(risk)).expect("a scored risk");
            assert_eq!(
                prob,
                &format!("{expected:.6}"),
                "{id}: {}",
                if outer {
                    "outsider: the full-fit conversion"
                } else {
                    "cohort: the fold's own conversion"
                }
            );
        }
    }

    /// Kind D: a fixed-rule method with its own probability for every learned
    /// outcome is untouched — no folds, no cross-check: 2 calls, the
    /// full-fit native column, no conversions.json.
    #[tokio::test]
    async fn executor_fixed_rule_native_method_is_not_crosschecked() {
        let _g = rootfs::scoped_data_root(test_data_dir("executor-kind-d"));
        let pool = merged_pool().await;
        let seam = FakeStackRunSeam::new();
        let exec = StackMethodExecutor::with_seam(pool, seam.clone());
        let prepared = executor_prepared("ctdna-tf-four-group").await;
        let mut kind_d_list = (*crate::modules::method_list::builtin()).clone();
        for m in &mut kind_d_list.catalogue.methods {
            if m.id == "ctdna-tf-four-group" {
                m.own_outputs = vec![
                    "risk".to_string(),
                    "p_progression_H*".to_string(),
                    "p_death_H*".to_string(),
                ];
            }
        }
        let kind_d_list = Arc::new(kind_d_list);
        let facts = kind_d_list.method("ctdna-tf-four-group").expect("facts");
        let run_dir = rootfs::data_root();
        make_method_dirs(&run_dir, "ctdna-tf-four-group");

        let (mut ctx, _cancel) = executor_ctx(
            &run_dir,
            "ctdna-tf-four-group",
            prepared.train,
            None,
            None,
            true,
            RunTarget::TrainMethod,
        );
        ctx.min_draws = facts.min_draws;
        ctx.list = kind_d_list;
        let outcome = exec.execute(ctx).await.expect("verdict");
        assert_eq!(
            outcome.state,
            TxrMethodState::Finished,
            "{:?}",
            outcome.reason
        );
        assert_eq!(outcome.prob_source, Some(TxrProbSource::Native));
        assert_eq!(
            outcome.coverage.map(|c| (c.scored, c.eligible)),
            Some((30, 30))
        );
        // F5: kind D keeps own_auc = None — nothing was cross-checked, so no
        // shown number is measured (the pre-F5 code computed it from the
        // full-fit rows).
        let model = outcome.model.expect("save_models → produced model");
        assert_eq!(
            model.own_auc, None,
            "kind D: own_auc stays None (never computed from full-fit rows)"
        );
        let calls = seam.calls.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            calls.len(),
            2,
            "fit + final predict: nothing learned, no folds"
        );
        assert_eq!(calls[0].mode, MethodRunMode::FitOnly);
        assert_eq!(calls[1].mode, MethodRunMode::ReuseModel);
        let full_scored = calls[1].scored.clone();
        drop(calls);
        // The shown chance is the full-fit native column (no OOF).
        let chance =
            std::fs::read_to_string(run_dir.join("output/ctdna-tf-four-group/chance.csv")).unwrap();
        let chance = bundle::parse_csv(&chance).unwrap();
        let (ids, probs) = (
            chance.col("patient_id").unwrap(),
            chance.col("probability").unwrap(),
        );
        for (id, prob) in ids.iter().zip(probs) {
            let expected = seam_prob(&full_scored, id).expect("the final call scored the patient");
            assert_eq!(
                prob,
                &format!("{expected:.6}"),
                "{id}: the native value stays"
            );
        }
        assert_eq!(
            predictions::read_conversions(&run_dir, "ctdna-tf-four-group").expect("recorded"),
            predictions::Conversions::new(),
            "no need, no conversion, no file"
        );
    }

    /// The cohort + separate-predict-file cross-check facts (the same
    /// construction as [`fixture_crosscheck`] with the run's predict side).
    fn fixture_crosscheck_for(
        train: &CanonicalBundle,
        predict: &CanonicalBundle,
        facts: &Method,
    ) -> (
        Vec<usize>,
        bundle::TrainBundle,
        bundle::BundleSettings,
        Vec<(String, Option<f64>)>,
    ) {
        let config = RunConfig {
            decision_day: 56.0,
            look_ahead_day: 238.0,
            save_models: true,
            ..Default::default()
        };
        let settings =
            train_call_bundle_settings(&config, detect_cpus(), facts, train, Some(predict));
        let bundles = method_bundles(train, Some(predict), facts, &settings, facts.min_draws)
            .expect("bundles");
        let needs = needs_list(facts, &bundles.train.outcomes, &settings);
        let displayed = run_task(facts, TxrEndpoint::Pfs, settings.look_ahead_day);
        let folds = cohort_folds(&bundles.train, &needs, &displayed, &settings)
            .expect("the fixture cohort passes the cross-check");
        (folds, bundles.train, settings, needs)
    }

    /// The shown numbers are honest where the in-sample ones are optimistic:
    /// a cohort where the full-fit (in-sample) risk is the label itself
    /// (AUC 1, tiny Brier) but the cross-checked OOF risk carries no signal
    /// (a constant — the fold conversions collapse to the event rate), so
    /// the SHOWN chances have the worse (honest) AUC/Brier.
    #[test]
    fn in_sample_chances_are_optimistic_and_shown_crosschecked_chances_are_not() {
        use crate::modules::method_catalogue::types::MethodGroup;

        let settings = bundle::BundleSettings::for_run(
            &RunConfig {
                decision_day: 56.0,
                look_ahead_day: 238.0,
                ..Default::default()
            },
            1,
        );
        let needs = vec![("progression".to_string(), Some(238.0))];
        let displayed = TxrRunOutcomeSpec {
            task: TxrTask::Pfs,
            outcome: "progression",
            horizon: Some(238.0),
        };
        let mut strata = vec![1usize; 8];
        strata.resize(15, 2usize);
        let train_bundle = crosscheck_bundle(&strata);
        let folds = cohort_folds(&train_bundle, &needs, &displayed, &settings)
            .expect("15 patients 8+7 pass the cross-check");
        let fold_of = fold_of_patients(&train_bundle, &folds);
        let outcomes_csv = bundle::parse_csv(
            &train_bundle
                .files
                .iter()
                .find(|f| f.name == "outcomes.csv")
                .expect("outcomes.csv")
                .csv,
        )
        .expect("parses");
        let own = vec!["risk".to_string()];
        let spec = predictions::PredictionSpec {
            method_id: "fake-overfit",
            own_outputs: &own,
            group: MethodGroup::StaticRisk,
            constant_ok: None,
        };
        // In-sample: the full model fitted on everyone → risk = the label.
        // Cross-checked: the OOF risk is uninformative (constant 0.5).
        let in_risk: BTreeMap<String, Option<f64>> = (0..15)
            .map(|i| {
                (
                    format!("C{i:02}"),
                    Some(if strata[i] == 1 { 0.9 } else { 0.1 }),
                )
            })
            .collect();
        let oof_risk: BTreeMap<String, Option<f64>> =
            (0..15).map(|i| (format!("C{i:02}"), Some(0.5))).collect();
        let full_rows: Vec<predictions::PredictionRow> = (0..15)
            .map(|i| predictions::PredictionRow {
                patient_id: format!("C{i:02}"),
                risk: in_risk[&format!("C{i:02}")],
                probability: None,
                note: String::new(),
            })
            .collect();
        let oof_rows: BTreeMap<String, predictions::PredictionRow> = (0..15)
            .map(|i| {
                let id = format!("C{i:02}");
                (
                    id.clone(),
                    predictions::PredictionRow {
                        patient_id: id,
                        risk: oof_risk[&format!("C{i:02}")],
                        probability: None,
                        note: String::new(),
                    },
                )
            })
            .collect();
        let full_conversion = predictions::fit_recalibration(
            &spec,
            &outcomes_csv,
            &in_risk,
            "progression",
            Some(238.0),
        )
        .expect("the in-sample conversion fits");
        let fold_conversions: Vec<_> = (0..predictions::CROSS_FIT_FOLDS)
            .map(|k| {
                let others: BTreeMap<String, Option<f64>> = oof_risk
                    .iter()
                    .filter(|(id, _)| fold_of.get(id.as_str()).copied() != Some(k))
                    .map(|(id, r)| (id.clone(), *r))
                    .collect();
                predictions::fit_recalibration(
                    &spec,
                    &fold_calibration_outcomes(&outcomes_csv, &fold_of, k),
                    &others,
                    "progression",
                    Some(238.0),
                )
                .expect("the OOF conversion fits")
            })
            .collect();
        let shown = predictions::crosschecked_rows(
            &predictions::stitch_rows(&full_rows, &oof_rows),
            &fold_of,
            &fold_conversions,
            &full_conversion,
        );
        let shown_map: BTreeMap<String, Option<f64>> = shown
            .iter()
            .map(|r| (r.patient_id.clone(), r.probability))
            .collect();
        let labels = predictions::training_labels(&outcomes_csv);
        let label_of = |id: &str| -> Option<f64> {
            let lbl = labels.iter().find(|l| l.patient_id == id)?;
            pfs_label(lbl, 238.0)
        };
        let auc_in = own_auc(&in_risk, &train_bundle, "progression", Some(238.0))
            .expect("the in-sample AUC exists");
        let auc_shown = own_auc(&shown_map, &train_bundle, "progression", Some(238.0))
            .expect("the shown AUC exists");
        assert_eq!(auc_in, 1.0, "the in-sample risk IS the label");
        assert!(
            auc_shown < auc_in,
            "the shown (cross-checked) chances are NOT optimistic: {auc_shown} < {auc_in}"
        );
        let brier = |map: &BTreeMap<String, Option<f64>>| -> f64 {
            let mut n = 0usize;
            let mut sum = 0.0;
            for (id, prob) in map {
                let Some(p) = prob else { continue };
                let Some(label) = label_of(id) else { continue };
                n += 1;
                sum += (p - label) * (p - label);
            }
            sum / n as f64
        };
        assert!(
            brier(&in_risk) < brier(&shown_map),
            "the in-sample Brier is optimistic; the shown one is not"
        );
    }

    /// Fix 3: the fold-bundle error path BETWEEN calls stays covered. The
    /// cohort carries a second marker for all patients but the ones of fold 0
    /// (the seam's marker-agnostic `crbm` selects every main marker), so the
    /// MAIN bundles build, the cross-check passes, the main fit RUNS — and
    /// fold 0's test bundle then refuses `BUNDLE_TEST_MARKER_MISSING` before
    /// any fold call: the orchestration surfaces the bundle's own typed code,
    /// never a panic or a silent fit-without-chances.
    #[tokio::test]
    async fn a_fold_bundle_error_between_calls_fails_with_the_bundle_code() {
        use crate::modules::file_validator::types::{CanonicalFeature, CanonicalValue};

        let _g = rootfs::scoped_data_root(test_data_dir("executor-fold-bundle-error"));
        let pool = merged_pool().await;
        let seam = FakeStackRunSeam::new();
        let exec = StackMethodExecutor::with_seam(pool, seam.clone());
        let prepared = executor_prepared("crbm").await;
        let facts = crate::modules::method_list::builtin()
            .method("crbm")
            .expect("facts");
        let mut train = prepared
            .train
            .as_deref()
            .expect("the cohort fixture's train side")
            .clone();
        // A second marker for everyone (the same draw days, so eligibility,
        // outcomes and folds do not change).
        let mut add = |patient_id: &str| {
            for day in [0.0, 28.0, 56.0] {
                train.values.push(CanonicalValue {
                    patient_id: patient_id.to_string(),
                    day,
                    feature: "9999-0".to_string(),
                    value: Some(100.0 + day),
                    unit: Some("U/L".to_string()),
                });
            }
        };
        for p in &train.patients {
            add(&p.patient_id);
        }
        train.features.push(CanonicalFeature {
            feature: "9999-0".to_string(),
            unit: Some("U/L".to_string()),
            marker_id: Some("9999-0".to_string()),
            display_name: None,
            standard_ids: Vec::new(),
            is_detection_companion: false,
        });
        let (folds, _, _, _) = fixture_crosscheck(&train, facts);
        // Drop the second marker from fold 0's patients only: the fold's
        // test bundle loses a selected marker while the main bundles keep it.
        let fold0_ids: Vec<String> = train
            .patients
            .iter()
            .map(|p| p.patient_id.clone())
            .enumerate()
            .filter(|(i, _)| folds[*i] == 0)
            .map(|(_, id)| id)
            .collect();
        assert!(!fold0_ids.is_empty());
        train
            .values
            .retain(|v| !(v.feature == "9999-0" && fold0_ids.contains(&v.patient_id)));
        let train = Arc::new(train);
        let run_dir = rootfs::data_root();
        make_method_dirs(&run_dir, "crbm");
        let (mut ctx, _cancel) = executor_ctx(
            &run_dir,
            "crbm",
            Some(train),
            None,
            None,
            true,
            RunTarget::TrainMethod,
        );
        ctx.min_draws = facts.min_draws;
        let outcome = exec.execute(ctx).await.expect("an executor verdict");
        assert_eq!(outcome.state, TxrMethodState::Failed);
        let reason = outcome.reason.expect("a refusal reason");
        assert_eq!(reason.code, "BUNDLE_TEST_MARKER_MISSING", "{reason:?}");
        let calls = seam.calls.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            calls.len(),
            1,
            "the main fit ran, then the fold 0 bundle refused BETWEEN calls"
        );
        assert_eq!(calls[0].mode, MethodRunMode::FitOnly);
    }

    // ── the bundle preflight against the executor's own bundle stage ──────

    /// The cohort fixture's train side cut to its first `n` patients (sorted
    /// ids) — a canonical subset like a cross-fit fold's.
    fn first_cohort_patients(train: &CanonicalBundle, n: usize) -> CanonicalBundle {
        let mut ids: Vec<&str> = train
            .patients
            .iter()
            .map(|p| p.patient_id.as_str())
            .collect();
        ids.sort_unstable();
        let keep: std::collections::HashSet<&str> = ids.into_iter().take(n).collect();
        subset_canonical(train, &keep)
    }

    /// The ONE-construction rule behind the executor/preflight parity: the
    /// shared [`cohort_folds`] derives the strata from the FIRST learned
    /// need's training labels (the written outcomes.csv — the sorted cohort)
    /// and returns the balanced stratified partition the per-fold runs use,
    /// byte-for-byte the public pieces recompute.
    #[tokio::test]
    async fn cohort_folds_are_the_stratified_partition_of_the_cohort() {
        let _g = rootfs::scoped_data_root(test_data_dir("cohort-folds"));
        let prepared = executor_prepared("ctdna-tf-four-group").await;
        let train = prepared
            .train
            .as_deref()
            .expect("the cohort fixture's train side");
        let config = RunConfig {
            decision_day: 56.0,
            look_ahead_day: 238.0,
            save_models: true,
            ..Default::default()
        };
        let facts = crate::modules::method_list::builtin()
            .method("ctdna-tf-four-group")
            .expect("the fixture method's facts");
        let settings = train_call_bundle_settings(&config, detect_cpus(), facts, train, None);
        let bundles =
            method_bundles(train, None, facts, &settings, facts.min_draws).expect("bundles");
        let needs = needs_list(facts, &bundles.train.outcomes, &settings);
        assert!(
            !needs.is_empty(),
            "the fixture cohort learns at least one outcome"
        );

        let folds = cohort_folds(
            &bundles.train,
            &needs,
            &TxrRunOutcomeSpec {
                task: TxrTask::Pfs,
                outcome: "progression",
                horizon: Some(config.look_ahead_day),
            },
            &settings,
        )
        .expect("the cohort's folds can be built (it passes the cross-check)");
        assert_eq!(folds.len(), bundles.train.patient_ids.len());
        let mut counts = [0usize; predictions::CROSS_FIT_FOLDS];
        for f in &folds {
            assert!(*f < predictions::CROSS_FIT_FOLDS, "folds are in 0..K");
            counts[*f] += 1;
        }
        assert!(
            counts.iter().max().unwrap() - counts.iter().min().unwrap() <= 1,
            "the continued deal balances the fold sizes: {counts:?}"
        );
        assert!(counts.iter().all(|c| *c > 0), "every fold has patients");

        // The same folds as the public pieces: strata from the first need's
        // labels, then the stratified construction at the run's seed and K.
        let outcomes_csv = bundles
            .train
            .files
            .iter()
            .find(|f| f.name == "outcomes.csv")
            .expect("the train bundle writes outcomes.csv");
        let table = bundle::parse_csv(&outcomes_csv.csv).expect("the bundle's own CSV parses");
        let labels = predictions::training_labels(&table);
        let strata = predictions::fold_strata(&labels, &needs[0].0, settings.look_ahead_day);
        assert_eq!(
            predictions::crossfit_folds_stratified(
                &strata,
                TxrLimits::SEED as u64,
                predictions::CROSS_FIT_FOLDS
            ),
            folds,
            "cohort_folds is exactly fold_strata + crossfit_folds_stratified"
        );
    }

    /// The cross-check of [`cohort_folds`] when the outcome file is missing
    /// or does not parse: the label table is then empty (or otherwise not the
    /// sorted cohort), so the strata cannot index the patients — but more
    /// fundamentally no label is known at all, so no fold's training part can
    /// meet the cross-check minimum. The function must NOT propagate that as
    /// empty folds (the cross-fit would give the conversion band no training
    /// risks at all): it REFUSES with [`bundle::BundleError::CrossCheckTooSmall`],
    /// the same refusal the user's "refuse the dataset if there is too few
    /// patients" rule gives for a cohort whose labels are all unknown.
    #[test]
    fn cohort_folds_refuses_when_no_label_is_known() {
        let settings = bundle::BundleSettings::for_run(
            &RunConfig {
                decision_day: 56.0,
                look_ahead_day: 238.0,
                ..Default::default()
            },
            1,
        );
        let needs = vec![("no_response".to_string(), None)];
        let displayed = TxrRunOutcomeSpec {
            task: TxrTask::Response,
            outcome: "no_response",
            horizon: None,
        };
        let patient_ids: Vec<String> = (0..12).map(|i| format!("C{i:02}")).collect();
        let bundle_with = |files: Vec<bundle::BundleFile>| bundle::TrainBundle {
            files,
            params: serde_json::json!({}),
            outcomes: vec!["no_response".to_string()],
            n_outcome: Default::default(),
            warnings: Vec::new(),
            marker_names: vec!["14804-9".to_string()],
            patient_ids: patient_ids.clone(),
        };
        let too_small = Err(bundle::BundleError::CrossCheckTooSmall {
            needed_patients: bundle::MIN_TRAINING_PATIENTS,
            needed_per_class: bundle::CROSSCHECK_FOLD_MIN_PER_CLASS,
        });

        // outcomes.csv ABSENT: the bundle carries only the long tables.
        let absent = bundle_with(vec![
            bundle::BundleFile {
                name: "long.csv",
                csv: "patient_id,day,marker,value,unit\n".to_string(),
            },
            bundle::BundleFile {
                name: "long_full.csv",
                csv: "patient_id,day,marker,value,unit\n".to_string(),
            },
        ]);
        assert_eq!(
            cohort_folds(&absent, &needs, &displayed, &settings),
            too_small
        );

        // outcomes.csv present but UNPARSABLE: the same refusal.
        let unparsable = bundle_with(vec![bundle::BundleFile {
            name: "outcomes.csv",
            csv: "\"unterminated".to_string(),
        }]);
        assert_eq!(
            cohort_folds(&unparsable, &needs, &displayed, &settings),
            too_small
        );

        // A parseable table whose rows carry NO known label (every response
        // cell empty): the strata are all-zero but the labels exist and index
        // the cohort, and the per-fold check still refuses — zero known
        // labels in every training part.
        let all_unknown = bundle_with(vec![bundle::BundleFile {
            name: "outcomes.csv",
            csv: "patient_id,pfs_time,pfs_event,os_time,os_event,no_response,progressive_disease\n"
                .to_string()
                + &(0..12)
                    .map(|i| format!("C{i:02},,,,,,\n"))
                    .collect::<String>(),
        }]);
        assert_eq!(
            cohort_folds(&all_unknown, &needs, &displayed, &settings),
            too_small
        );
    }

    /// Fix 1: the cross-check stratifies on the run's DISPLAYED outcome when
    /// the method learns it — a death run never stratifies on progression.
    /// Here every progression label is unknown (each pfs row censored before
    /// the look-ahead day: stratum 0), so a run displaying progression cannot
    /// cross-check; the SAME cohort's death labels straddle the day (8
    /// events by it, 7 beyond), so a run displaying death passes — the old
    /// `needs[0]`-always rule would wrongly refuse the death run (needs[0]
    /// is progression) and the labels differ, exactly.
    #[test]
    fn cohort_folds_stratifies_on_the_displayed_outcome() {
        let settings = bundle::BundleSettings::for_run(
            &RunConfig {
                decision_day: 56.0,
                look_ahead_day: 238.0,
                ..Default::default()
            },
            1,
        );
        let needs = vec![
            ("progression".to_string(), Some(238.0)),
            ("death".to_string(), Some(238.0)),
        ];
        // 15 patients: pfs all censored before the day (stratum 0), os 8
        // events by it / 7 beyond (strata 1/2).
        let mut csv = String::from("patient_id,pfs_time,pfs_event,os_time,os_event\n");
        for i in 0..15usize {
            let (os_t, os_e) = if i < 8 { ("100", "1") } else { ("300", "0") };
            csv.push_str(&format!("C{i:02},100,0,{os_t},{os_e}\n"));
        }
        let train = bundle::TrainBundle {
            files: vec![bundle::BundleFile {
                name: "outcomes.csv",
                csv,
            }],
            params: serde_json::json!({}),
            outcomes: vec!["progression".to_string(), "death".to_string()],
            n_outcome: Default::default(),
            warnings: Vec::new(),
            marker_names: Vec::new(),
            patient_ids: (0..15).map(|i| format!("C{i:02}")).collect(),
        };
        let too_small = Err(bundle::BundleError::CrossCheckTooSmall {
            needed_patients: bundle::MIN_TRAINING_PATIENTS,
            needed_per_class: bundle::CROSSCHECK_FOLD_MIN_PER_CLASS,
        });
        let displayed_pfs = TxrRunOutcomeSpec {
            task: TxrTask::Pfs,
            outcome: "progression",
            horizon: Some(238.0),
        };
        let displayed_os = TxrRunOutcomeSpec {
            task: TxrTask::Os,
            outcome: "death",
            horizon: Some(238.0),
        };
        assert_eq!(
            cohort_folds(&train, &needs, &displayed_pfs, &settings),
            too_small,
            "progression labels are all unknown: the displayed-progression run is refused"
        );
        assert!(
            cohort_folds(&train, &needs, &displayed_os, &settings).is_ok(),
            "the displayed DEATH run stratifies on death and passes the same cohort"
        );
    }

    /// A cross-check [`bundle::TrainBundle`] from a strata pattern (the
    /// synthetic `C00..` cohort; stratum 1 = event by the look-ahead day,
    /// stratum 2 = followed beyond it, 0 = unknown) — the written
    /// `outcomes.csv` the way [`cohort_folds`] reads it, over the `progression`
    /// outcome at the run's look-ahead.
    fn crosscheck_bundle(strata: &[usize]) -> bundle::TrainBundle {
        let mut csv = String::from("patient_id,pfs_time,pfs_event\n");
        for (i, s) in strata.iter().enumerate() {
            let (t, e) = match s {
                1 => ("100", "1"),
                2 => ("300", "0"),
                _ => ("", ""),
            };
            csv.push_str(&format!("C{i:02},{t},{e}\n"));
        }
        bundle::TrainBundle {
            files: vec![bundle::BundleFile {
                name: "outcomes.csv",
                csv,
            }],
            params: serde_json::json!({}),
            outcomes: vec!["progression".to_string()],
            n_outcome: Default::default(),
            warnings: Vec::new(),
            marker_names: Vec::new(),
            patient_ids: (0..strata.len()).map(|i| format!("C{i:02}")).collect(),
        }
    }

    /// [`CROSSCHECK_MIN_PATIENTS`] and [`CROSSCHECK_MIN_PER_CLASS`] are NOT
    /// hand-picked — they are exactly the brute-forced thresholds: the
    /// smallest cohort (patients, and per-class count) where the K=3
    /// stratified folds stop reporting a problem through [`cohort_folds`] +
    /// [`predictions::crossfit_fold_problem`]. The check runs over every n in
    /// 1..40 and every class split (the two strata only, every patient
    /// known), and the pinned cases sit on the boundary: 15 patients (8+7
    /// and 3+12) pass, 14 (7+7) and 2+13 fail.
    #[test]
    fn crosscheck_constants_are_the_smallest_passing_cohort_thresholds() {
        let settings = bundle::BundleSettings::for_run(
            &RunConfig {
                decision_day: 56.0,
                look_ahead_day: 238.0,
                ..Default::default()
            },
            1,
        );
        let needs = vec![("progression".to_string(), Some(238.0))];
        let displayed = TxrRunOutcomeSpec {
            task: TxrTask::Pfs,
            outcome: "progression",
            horizon: Some(238.0),
        };
        let passes = |n: usize, stratum1: usize| -> bool {
            let mut strata = vec![1usize; stratum1];
            strata.resize(n, 2usize);
            cohort_folds(&crosscheck_bundle(&strata), &needs, &displayed, &settings).is_ok()
        };
        // The per-class threshold, independently: with the total condition out
        // of the way (30 known labels), the smallest class count that keeps
        // >= 2 of itself in every fold's training part.
        let min_per_class = (1..=20)
            .find(|&c| passes(30, c))
            .expect("a class of 3 passes at n=30");
        assert_eq!(min_per_class, bundle::CROSSCHECK_MIN_PER_CLASS);
        // The patients threshold: the smallest n where EVERY class split with
        // at least the per-class minimum in each class passes (below it the
        // balanced split is the binding one — the fold's training part keeps
        // fewer than MIN_TRAINING_PATIENTS).
        let min_patients = (1..=40)
            .find(|&n| {
                n >= 2 * min_per_class
                    && (min_per_class..=n - min_per_class).all(|c1| passes(n, c1))
            })
            .expect("n=15 and up passes every such split");
        assert_eq!(min_patients, bundle::CROSSCHECK_MIN_PATIENTS);
        // And NO cohort below the minimum passes for ANY class split — the
        // threshold is an exact cut, never a per-split accident.
        for n in 1..bundle::CROSSCHECK_MIN_PATIENTS {
            for stratum1 in 0..=n {
                assert!(
                    !passes(n, stratum1),
                    "n={n} class 1 = {stratum1}: below the minimum, no split may pass"
                );
            }
        }
        // The boundary cases the reasoning names.
        assert!(passes(15, 8), "8+7 = 15: every fold's rest keeps 10 of 15");
        assert!(!passes(14, 7), "7+7 = 14: a fold's rest keeps 9");
        assert!(
            passes(15, 3),
            "3+12 = 15: the class of 3 keeps 2 in the rest"
        );
        assert!(!passes(15, 2), "2+13: the class of 2 keeps 1 in the rest");

        // Unknown-label patients (stratum 0 — censored before the day) count
        // for the fold sizes but NOT for the known-label minimum: 15 known
        // (8+7) with 10 unknown pass (every fold's rest keeps 10 known), 14
        // known (7+7) with the same 10 unknown fail (one fold's rest keeps
        // only 9).
        let passes_with_unknown = |known: usize, stratum1: usize, unknown: usize| -> bool {
            let mut strata = vec![0usize; unknown];
            strata.extend(std::iter::repeat(1usize).take(stratum1));
            strata.extend(std::iter::repeat(2usize).take(known - stratum1));
            cohort_folds(&crosscheck_bundle(&strata), &needs, &displayed, &settings).is_ok()
        };
        assert!(
            passes_with_unknown(15, 8, 10),
            "15 known + 10 unknown: the folds stay learnable"
        );
        assert!(
            !passes_with_unknown(14, 7, 10),
            "14 known + 10 unknown: one fold's rest keeps 9 known"
        );
    }

    /// The cohort fixture's train side cut to its first `n` patients (sorted
    /// ids) with the pfs labels forced to `stratum1` events by the look-ahead
    /// and `n - stratum1` followed beyond it — the canonical shape the
    /// small-cohort refusal tests control (every label known).
    fn cohort_strata_cut(train: &CanonicalBundle, n: usize, stratum1: usize) -> CanonicalBundle {
        let mut cut = first_cohort_patients(train, n);
        for (i, p) in cut.patients.iter_mut().enumerate() {
            if i < stratum1 {
                p.pfs_days = Some(100.0);
                p.pfs_event = Some(1);
            } else {
                p.pfs_days = Some(300.0);
                p.pfs_event = Some(0);
            }
        }
        cut
    }

    /// The small-cohort refusal per method kind. A file below the minimum
    /// refuses EVERY method the cross-check concerns ([`needs_crosscheck`]:
    /// a score-only learner — the conversion band needs the folds — an
    /// own-probability learner — it ran no folds before: without this rule
    /// its cohort was never checked — and a fixed-rule method WITH a
    /// conversion need, whose shown chances are cross-checked too) with
    /// `BUNDLE_CROSSCHECK_TOO_SMALL` and ZERO sandbox calls (the check is
    /// before the fit), while a fixed-rule method with its own probability
    /// for every learned outcome (kind D) is NOT refused and runs.
    #[tokio::test]
    async fn too_small_cohort_refuses_fitted_methods_before_any_call() {
        let _g = rootfs::scoped_data_root(test_data_dir("too-small-cohort"));
        let pool = merged_pool().await;
        let prepared = executor_prepared("ctdna-tf-four-group").await;
        let train = prepared
            .train
            .as_deref()
            .expect("the cohort fixture's train side");
        // 12 known-label patients: every bundle builds (12 >= MIN_TRAINING_PATIENTS
        // for the first bundles), but each fold's training part keeps only
        // 8 (< 10).
        let small = Arc::new(first_cohort_patients(train, 12));
        let cat = &crate::modules::method_list::builtin().catalogue;
        // A fixed-rule method with its OWN probability for every learned
        // outcome (kind D) — the catalogue has none on a cohort that learns
        // progression + death, so the fixture clones `ctdna-tf-four-group`
        // and declares the two native survival columns (the fake seam writes
        // the superset).
        let mut kind_d_list = (*crate::modules::method_list::builtin()).clone();
        for m in &mut kind_d_list.catalogue.methods {
            if m.id == "ctdna-tf-four-group" {
                m.own_outputs = vec![
                    "risk".to_string(),
                    "p_progression_H*".to_string(),
                    "p_death_H*".to_string(),
                ];
            }
        }
        let kind_d_list = Arc::new(kind_d_list);
        for (method_id, expect_refused, kind_d) in [
            // Score-only learner: the cross-fit folds are its conversion
            // band's input.
            ("crbm", true, false),
            // Own-probability learner (p_progression_H* + p_death_H* → no
            // need at all): it would otherwise run no folds.
            ("landmark-cox-current", true, false),
            // Fixed rule WITH a conversion need (its shown chances are
            // cross-checked too — a conversion fitted on a few patients is
            // not honest): now refused as well.
            ("ctdna-tf-four-group", true, false),
            // Fixed rule with its own probability for every learned outcome
            // (nothing learned, no folds): never refused by this rule.
            ("ctdna-tf-four-group", false, true),
        ] {
            let facts = cat.method(method_id).expect("a catalogue method");
            let seam = FakeStackRunSeam::new();
            let exec = StackMethodExecutor::with_seam(pool.clone(), seam.clone());
            let run_dir = rootfs::data_root().join(format!("{method_id}-{kind_d}"));
            make_method_dirs(&run_dir, method_id);
            let (mut ctx, _cancel) = executor_ctx(
                &run_dir,
                method_id,
                Some(small.clone()),
                None,
                None,
                true,
                RunTarget::TrainMethod,
            );
            ctx.min_draws = facts.min_draws;
            if kind_d {
                ctx.list = kind_d_list.clone();
            }
            let outcome = exec.execute(ctx).await.expect("an executor verdict");
            let calls = seam.calls.lock().unwrap_or_else(|e| e.into_inner());
            if expect_refused {
                assert_eq!(outcome.state, TxrMethodState::Failed, "{method_id}");
                let reason = outcome.reason.as_ref().expect("a refusal reason");
                assert_eq!(
                    reason.code, "BUNDLE_CROSSCHECK_TOO_SMALL",
                    "{method_id}: {reason:?}"
                );
                assert_eq!(
                    reason.detail,
                    format!(
                        "{}: too few patients to check the chances: each check needs at least {} \
                         patients to learn from, with at least {} who had the outcome and {} who \
                         did not",
                        "BUNDLE_CROSSCHECK_TOO_SMALL",
                        bundle::MIN_TRAINING_PATIENTS,
                        bundle::CROSSCHECK_FOLD_MIN_PER_CLASS,
                        bundle::CROSSCHECK_FOLD_MIN_PER_CLASS,
                    ),
                    "{method_id}"
                );
                assert!(
                    calls.is_empty(),
                    "{method_id}: refused before any sandbox call: {:?}",
                    calls
                );
            } else {
                assert_eq!(
                    outcome.state,
                    TxrMethodState::Finished,
                    "{method_id}: {:?}",
                    outcome.reason
                );
                assert!(!calls.is_empty(), "{method_id}: the fixed-rule method runs");
            }
        }
    }

    /// The cohort just above the minimum is NOT refused: 15 patients with
    /// 8/7 classes pass the check for an own-probability `fitted` method —
    /// the kind that previously ran no folds at all — and the preflight and
    /// the executor agree (both accept it). 14 patients (7/7) is one short
    /// and both refuse it.
    #[tokio::test]
    async fn fifteen_patients_pass_and_fourteen_is_refused() {
        let _g = rootfs::scoped_data_root(test_data_dir("threshold-cohort"));
        let pool = merged_pool().await;
        let prepared = executor_prepared("ctdna-tf-four-group").await;
        let train = prepared
            .train
            .as_deref()
            .expect("the cohort fixture's train side");
        let method_id = "landmark-cox-current";
        let facts = crate::modules::method_list::builtin()
            .method(method_id)
            .expect("facts");

        for (n, stratum1, pass) in [(15, 8, true), (14, 7, false)] {
            let cut = Arc::new(cohort_strata_cut(train, n, stratum1));
            let seam = FakeStackRunSeam::new();
            let exec = StackMethodExecutor::with_seam(pool.clone(), seam.clone());
            let run_dir = rootfs::data_root().join(format!("{method_id}-{n}"));
            make_method_dirs(&run_dir, method_id);
            let (mut ctx, _cancel) = executor_ctx(
                &run_dir,
                method_id,
                Some(cut.clone()),
                None,
                None,
                true,
                RunTarget::TrainMethod,
            );
            ctx.min_draws = facts.min_draws;
            let preflight = call_bundle_preflight(&ctx, facts).expect("a train call's context");
            let outcome = exec.execute(ctx).await.expect("an executor verdict");
            if pass {
                assert_eq!(preflight, Ok(()), "n={n}: the preflight is not refused");
                assert_eq!(
                    outcome.state,
                    TxrMethodState::Finished,
                    "n={n}: {:?}",
                    outcome.reason
                );
                assert!(
                    outcome.prob_source == Some(TxrProbSource::Native),
                    "n={n}: the own-probability column stays native"
                );
            } else {
                let err = preflight.expect_err("n={n}: the preflight refuses");
                assert_eq!(err.code(), "BUNDLE_CROSSCHECK_TOO_SMALL", "n={n}");
                assert_eq!(outcome.state, TxrMethodState::Failed, "n={n}");
                let reason = outcome.reason.expect("a refusal reason");
                assert_eq!(reason.code, "BUNDLE_CROSSCHECK_TOO_SMALL", "n={n}");
            }
            let calls = seam.calls.lock().unwrap_or_else(|e| e.into_inner());
            if !pass {
                assert!(calls.is_empty(), "n={n}: refused before any call");
            }
        }
    }

    /// The class-imbalance case: 30 patients but only 2 with the outcome
    /// (28 followed beyond the look-ahead) is refused — every fold's
    /// training part keeps only 1 of the 2.
    #[tokio::test]
    async fn thirty_patients_with_two_events_are_refused() {
        let _g = rootfs::scoped_data_root(test_data_dir("imbalanced-cohort"));
        let pool = merged_pool().await;
        let prepared = executor_prepared("ctdna-tf-four-group").await;
        let train = prepared
            .train
            .as_deref()
            .expect("the cohort fixture's train side");
        let cut = Arc::new(cohort_strata_cut(train, 30, 2));
        let method_id = "crbm";
        let facts = crate::modules::method_list::builtin()
            .method(method_id)
            .expect("facts");
        let seam = FakeStackRunSeam::new();
        let exec = StackMethodExecutor::with_seam(pool, seam.clone());
        let run_dir = rootfs::data_root().join(method_id);
        make_method_dirs(&run_dir, method_id);
        let (mut ctx, _cancel) = executor_ctx(
            &run_dir,
            method_id,
            Some(cut),
            None,
            None,
            true,
            RunTarget::TrainMethod,
        );
        ctx.min_draws = facts.min_draws;
        let outcome = exec.execute(ctx).await.expect("a verdict");
        assert_eq!(outcome.state, TxrMethodState::Failed);
        let reason = outcome.reason.expect("a refusal reason");
        assert_eq!(reason.code, "BUNDLE_CROSSCHECK_TOO_SMALL", "{reason:?}");
        let calls = seam.calls.lock().unwrap_or_else(|e| e.into_inner());
        assert!(
            calls.is_empty(),
            "refused before any sandbox call: {:?}",
            calls
        );
    }

    /// The per-method covariates rule (bug 2) — [`method_covariates`]: the
    /// 3 catalogue modes × (run checkbox on/off) × (predict patients table
    /// present/absent), with the train patients carrying a cov_* column, plus
    /// the `optional` cases where the train side carries none.
    #[test]
    fn method_covariates_is_per_mode_run_and_predict_surface() {
        use crate::modules::method_catalogue::types::CovariateMode;
        for mode in [
            CovariateMode::None,
            CovariateMode::Optional,
            CovariateMode::Required,
        ] {
            for run_covariates in [false, true] {
                for predict_has_patients in [false, true] {
                    let want = match mode {
                        CovariateMode::None => false,
                        CovariateMode::Required => run_covariates,
                        // The matrix's train side carries cov_* columns.
                        CovariateMode::Optional => run_covariates && predict_has_patients,
                    };
                    assert_eq!(
                        method_covariates(run_covariates, mode, true, predict_has_patients),
                        want,
                        "mode={mode:?} run={run_covariates} predict_patients={predict_has_patients}"
                    );
                }
            }
        }
        // `optional` also needs the TRAIN side's cov_* column: without it the
        // method runs without covariates (train and test agree).
        assert!(!method_covariates(true, CovariateMode::Optional, false, true));
        assert!(!method_covariates(true, CovariateMode::Optional, false, false));
        // The run's checkbox is off → off for EVERY method, even `required`
        // (the derivation; `method_covariates` itself is unchanged).
        assert!(!method_covariates(false, CovariateMode::Required, false, false));
        // The new rule is not the silent launch but the REFUSAL — and it
        // lives on the TRAIN path only: the train executor and the train-side
        // preflights answer `BUNDLE_COVARIATES_OFF` with this exact message
        // for a required method (`None`/`Optional` keep the silent
        // no-covariates path) — pinned on the cohort fixture by
        // `required_method_with_the_switch_off_is_refused_on_the_train_path` —
        // while the shared bundle builder keeps building for a data-carrying
        // reuse run (`reuse_refit_keeps_building_with_the_switch_off_for_a_required_method`).
        let refused = bundle::BundleError::CovariatesSwitchedOff;
        assert_eq!(refused.code(), "BUNDLE_COVARIATES_OFF");
        assert_eq!(
            refused.to_string(),
            "BUNDLE_COVARIATES_OFF: This method needs the extra inputs, but this run was started with Extra inputs off."
        );
    }

    /// The other half of bug 2 on the train path (the derivation above is
    /// just the flag): a method whose catalogue covariates requirement is
    /// `required`, with the run's Extra inputs switch OFF, is refused
    /// `BUNDLE_COVARIATES_OFF` by the train-side preflight BEFORE anything is
    /// written; `optional` and `none` keep today's rule (switch off → no
    /// covariates, no error); with the switch ON and a cov_* column the
    /// required method builds with covariates. The settings are derived like
    /// the run's ([`train_call_bundle_settings`]) and the bundles built like
    /// the preflight / executor's ([`method_bundles`]); the switch-off +
    /// required bundles themselves keep building (the data-carrying reuse
    /// path — `reuse_refit_keeps_building_with_the_switch_off_for_a_required_method`).
    #[test]
    fn required_method_with_the_switch_off_is_refused_on_the_train_path() {
        use crate::modules::file_validator::types::CanonCell;
        use crate::modules::method_catalogue::types::CovariateMode;

        let _g = rootfs::scoped_data_root(test_data_dir("method-covariates-switch-off"));
        let req = cohort_run_request(&["ctdna-tf-four-group"], 2, false);
        let prepared = prepare_run(
            &req.input,
            &req.config,
            TxrRunMode::Train,
            &req.method_ids,
            &[],
        )
        .expect("the cohort fixture validates");
        let train = prepared.train.expect("a train side");
        let mut facts = crate::modules::method_list::builtin()
            .method("ctdna-tf-four-group")
            .expect("a catalogue method")
            .clone();

        // Switch off + required → the typed refusal by the train preflight,
        // before anything is written.
        facts.covariates = CovariateMode::Required;
        let settings = train_call_bundle_settings(&req.config, 4, &facts, &train, None);
        let err = train_bundle_preflight(
            &train,
            None,
            &facts,
            req.config.endpoint,
            &settings,
            facts.min_draws,
        )
        .err()
        .expect("switch off + required → BUNDLE_COVARIATES_OFF");
        assert_eq!(err, bundle::BundleError::CovariatesSwitchedOff);

        // Switch off + optional / none → today's rule: no refusal, no
        // covariates anywhere in the call's bundles.
        for mode in [CovariateMode::Optional, CovariateMode::None] {
            facts.covariates = mode;
            let settings = train_call_bundle_settings(&req.config, 4, &facts, &train, None);
            train_bundle_preflight(
                &train,
                None,
                &facts,
                req.config.endpoint,
                &settings,
                facts.min_draws,
            )
            .expect("optional/none with the switch off still preflights");
            let b = method_bundles(&train, None, &facts, &settings, facts.min_draws)
                .expect("optional/none with the switch off still builds");
            assert_eq!(b.train.params["covariates"], serde_json::json!(false), "{mode:?}");
            assert!(
                !b.train.files.iter().any(|f| f.name == "covariates.csv"),
                "{mode:?}: no train covariates.csv"
            );
            assert!(
                !b.test.files.iter().any(|f| f.name == "covariates.csv"),
                "{mode:?}: no test covariates.csv"
            );
        }

        // Switch on + required with a cov_* column → today's behaviour: the
        // preflight passes and the bundle builds WITH covariates (and one
        // without the column is the existing BUNDLE_COVARIATES_MISSING,
        // unchanged).
        let mut with_cov = (*train).clone();
        for (i, p) in with_cov.patients.iter_mut().enumerate() {
            p.covariates = vec![("age".to_string(), CanonCell::Number(40.0 + i as f64))];
        }
        let mut config_on = req.config.clone();
        config_on.covariates = true;
        facts.covariates = CovariateMode::Required;
        let settings = train_call_bundle_settings(&config_on, 4, &facts, &with_cov, None);
        train_bundle_preflight(
            &with_cov,
            None,
            &facts,
            config_on.endpoint,
            &settings,
            facts.min_draws,
        )
        .expect("switch on + required + columns preflights");
        let b = method_bundles(&with_cov, None, &facts, &settings, facts.min_draws)
            .expect("switch on + required + columns builds");
        assert_eq!(b.train.params["covariates"], serde_json::json!(true));
        assert!(b.train.files.iter().any(|f| f.name == "covariates.csv"));
    }

    /// Round 2 (review fix 1): the refusal lives on the TRAIN path, NOT in
    /// the shared [`method_bundles`]. The data-carrying reuse run's cohort
    /// refit calls it with the run-WIDE settings ([`method_bundle_settings`])
    /// after the predict call has already written files, so it must keep
    /// today's behaviour exactly: a model whose method REQUIRES covariates
    /// still refits (no covariates — the run-wide flag — and no
    /// `BUNDLE_COVARIATES_OFF`), while the train-side preflight refuses the
    /// very same method + switch + data.
    #[test]
    fn reuse_refit_keeps_building_with_the_switch_off_for_a_required_method() {
        use crate::modules::method_catalogue::types::CovariateMode;

        let _g = rootfs::scoped_data_root(test_data_dir("reuse-refit-covariates-switch-off"));
        let req = cohort_run_request(&["ctdna-tf-four-group"], 2, false);
        let prepared = prepare_run(
            &req.input,
            &req.config,
            TxrRunMode::Train,
            &req.method_ids,
            &[],
        )
        .expect("the cohort fixture validates");
        let train = prepared.train.expect("a train side");
        let mut facts = crate::modules::method_list::builtin()
            .method("ctdna-tf-four-group")
            .expect("a catalogue method")
            .clone();
        facts.covariates = CovariateMode::Required;

        // The reuse refit's call is [`method_bundles`] with the run-wide
        // settings (not the per-method train settings): switch off → no
        // covariates, still builds, never `BUNDLE_COVARIATES_OFF`.
        let run_wide = method_bundle_settings(&req.config, 4);
        assert!(!run_wide.covariates, "the run's Extra inputs switch is off");
        let b = method_bundles(&train, None, &facts, &run_wide, facts.min_draws)
            .expect("the reuse refit still builds with the switch off");
        assert_eq!(b.train.params["covariates"], serde_json::json!(false));
        assert!(
            !b.train.files.iter().any(|f| f.name == "covariates.csv"),
            "the reuse refit carries no covariates.csv"
        );

        // The same method + switch + data IS refused on the train path (the
        // per-method train settings), so the two paths stay split.
        let train_settings = train_call_bundle_settings(&req.config, 4, &facts, &train, None);
        let refused = train_bundle_preflight(
            &train,
            None,
            &facts,
            req.config.endpoint,
            &train_settings,
            facts.min_draws,
        )
        .err()
        .expect("the train preflight refuses the same inputs");
        assert_eq!(refused, bundle::BundleError::CovariatesSwitchedOff);
    }

    /// The bundle preflight ([`call_bundle_preflight`], the example pick's
    /// filter) answers what the train executor's bundle stage does: in every
    /// case the preflight's refusal is the method's failure reason (same code,
    /// same detail) and a preflight `Ok` is a call not refused with a
    /// `BUNDLE_*` code. The cases cover each leg on the cohort fixture: the
    /// marker rule, the train bundle (draw minimum, covariates), the test
    /// bundle over a separate predict file (covariates without a predict
    /// patients table, a missing marker) and a cohort too small to
    /// cross-check (the refusal now comes before the first call; it replaced
    /// the fold-bundle `BUNDLE_NO_LEARNABLE_OUTCOME` refusal, which the
    /// cross-check's ≥ 10 known labels per fold makes unreachable).
    #[tokio::test]
    async fn call_bundle_preflight_matches_the_executor_bundle_stage() {
        use crate::modules::file_validator::types::{CanonCell, CanonicalValue};

        let _g = rootfs::scoped_data_root(test_data_dir("executor-preflight-parity"));
        let pool = merged_pool().await;
        let base = "ctdna-tf-four-group";
        let train = executor_prepared(base)
            .await
            .train
            .expect("the cohort fixture's train side");
        let config = RunConfig {
            decision_day: 56.0,
            look_ahead_day: 238.0,
            save_models: true,
            ..Default::default()
        };
        let cat = &crate::modules::method_list::builtin().catalogue;

        // A method the cohort's one marker cannot satisfy.
        let marker_refused = cat
            .methods
            .iter()
            .find(|m| {
                bundle::method_marker_set(&train, &m.markers, m.required_markers.as_ref()).is_err()
            })
            .expect("a method whose marker rule the one-marker cohort fails");
        let marker_code = bundle::method_marker_set(
            &train,
            &marker_refused.markers,
            marker_refused.required_markers.as_ref(),
        )
        .expect_err("refused")
        .code();

        let mut no_covariates = (*train).clone();
        for p in &mut no_covariates.patients {
            p.covariates.clear();
        }
        let no_covariates = Arc::new(no_covariates);
        let mut with_covariates = (*train).clone();
        for (i, p) in with_covariates.patients.iter_mut().enumerate() {
            p.covariates = vec![("age".to_string(), CanonCell::Number(40.0 + i as f64))];
        }
        let with_covariates = Arc::new(with_covariates);
        let base_facts = crate::modules::method_list::builtin().method(base).expect("facts");
        let main = bundle::method_marker_set(
            &train,
            &base_facts.markers,
            base_facts.required_markers.as_ref(),
        )
        .expect("the base method's marker set")
        .mains()[0]
            .clone();
        let mut without_marker = (*train).clone();
        without_marker.values.retain(|v| v.feature != main);

        let covariates_on = RunConfig {
            covariates: true,
            ..config.clone()
        };
        // The covariates-refusal legs use the BASE METHOD AS a `required`
        // method (bug 2: the shipped catalogue's `ctdna-tf-four-group` is
        // `none`, so the run-wide-flag era's refusals would silently move
        // into "runs without covariates"; the typed refusals now belong to a
        // method that REQUIRES covariates). The executor resolves facts from
        // `ctx.list`, so the list is cloned with the method's mode replaced
        // and both the preflight and the execution see the same facts.
        let mut required_list = (*crate::modules::method_list::builtin()).clone();
        for m in &mut required_list.catalogue.methods {
            if m.id == base {
                m.covariates = crate::modules::method_catalogue::types::CovariateMode::Required;
            }
        }
        let required_list = Arc::new(required_list);
        let required_facts =
            required_list.method(base).expect("the base method").clone();
        struct Case {
            name: &'static str,
            method: String,
            train: Arc<CanonicalBundle>,
            predict: Option<Arc<CanonicalBundle>>,
            config: RunConfig,
            min_draws: Option<u32>,
            expect: Option<&'static str>,
            /// The method runs as `required`-covariates (the list + facts
            /// above replace the shipped `none` mode).
            required: bool,
            /// How many calls the executor had made when a refusal hits it
            /// (0 = the bundle stage refuses before the first call; 1 = a
            /// fold-level error BETWEEN calls, after the main fit ran).
            refused_calls: usize,
        }
        let case = |name, method: &str, train: &Arc<CanonicalBundle>| Case {
            name,
            method: method.to_string(),
            train: train.clone(),
            predict: None,
            config: config.clone(),
            min_draws: None,
            expect: None,
            required: false,
            refused_calls: 0,
        };
        // A kind-B FOLD-LEVEL bundle error (F3): `bjm` is a fitted method
        // with NO conversion need (both survival probabilities native), so it
        // is kind B — the executor cross-fits it with the SAME per-fold
        // calls, and the preflight must check those fold bundles too. A
        // second marker for everyone but fold 0's patients keeps the MAIN
        // bundles buildable and the cross-check passing, then refuses fold
        // 0's test bundle `BUNDLE_TEST_MARKER_MISSING` BETWEEN calls —
        // preflight and executor must agree (the pick then never offers it).
        let mut kind_b_train = (*train).clone();
        {
            use crate::modules::file_validator::types::CanonicalFeature;
            for p in kind_b_train.patients.clone() {
                for day in [0.0, 28.0, 56.0] {
                    kind_b_train.values.push(CanonicalValue {
                        patient_id: p.patient_id.clone(),
                        day,
                        feature: "9999-0".to_string(),
                        value: Some(100.0 + day),
                        unit: Some("U/L".to_string()),
                    });
                }
            }
            kind_b_train.features.push(CanonicalFeature {
                feature: "9999-0".to_string(),
                unit: Some("U/L".to_string()),
                marker_id: Some("9999-0".to_string()),
                display_name: None,
                standard_ids: Vec::new(),
                is_detection_companion: false,
            });
        }
        let kind_b = "bjm";
        let kind_b_facts = crate::modules::method_list::builtin()
            .method(kind_b)
            .expect("facts");
        let (folds, _, _, kind_b_needs) = fixture_crosscheck(&kind_b_train, kind_b_facts);
        assert!(
            kind_b_needs.is_empty(),
            "{kind_b} is a kind-B method on this cohort (no conversion need)"
        );
        let fold0_ids: std::collections::BTreeSet<String> = kind_b_train
            .patients
            .iter()
            .map(|p| p.patient_id.clone())
            .enumerate()
            .filter(|(i, _)| folds[*i] == 0)
            .map(|(_, id)| id)
            .collect();
        assert!(!fold0_ids.is_empty(), "fold 0 has patients");
        kind_b_train
            .values
            .retain(|v| !(v.feature == "9999-0" && fold0_ids.contains(&v.patient_id)));
        let kind_b_train = Arc::new(kind_b_train);
        let cases = vec![
            case("the base method on the cohort", base, &train),
            Case {
                expect: Some(marker_code),
                ..case("the marker rule", &marker_refused.id, &train)
            },
            Case {
                min_draws: Some(10_000),
                expect: Some("BUNDLE_NO_TRAINING_PATIENT"),
                ..case("the draw minimum", base, &train)
            },
            Case {
                config: covariates_on.clone(),
                required: true,
                expect: Some("BUNDLE_COVARIATES_MISSING"),
                ..case(
                    "covariates without a covariate column",
                    base,
                    &no_covariates,
                )
            },
            Case {
                required: true,
                expect: Some("BUNDLE_COVARIATES_OFF"),
                ..case(
                    "a required method with the Extra inputs switch off",
                    base,
                    &with_covariates,
                )
            },
            Case {
                config: covariates_on.clone(),
                ..case(
                    "covariates over the cohort as the predict surface",
                    base,
                    &with_covariates,
                )
            },
            Case {
                predict: Some(with_covariates.clone()),
                config: covariates_on.clone(),
                required: true,
                expect: Some("BUNDLE_TEST_COVARIATES_MISSING"),
                ..case(
                    "covariates over a predict file without a patients table",
                    base,
                    &with_covariates,
                )
            },
            Case {
                predict: Some(with_covariates.clone()),
                config: covariates_on.clone(),
                ..case(
                    "a none-mode method over the same predict file runs without covariates",
                    base,
                    &with_covariates,
                )
            },
            Case {
                predict: Some(train.clone()),
                ..case("a predict file", base, &train)
            },
            Case {
                predict: Some(Arc::new(without_marker)),
                expect: Some("BUNDLE_TEST_MARKER_MISSING"),
                ..case("a predict file without the trained marker", base, &train)
            },
            Case {
                expect: Some("BUNDLE_CROSSCHECK_TOO_SMALL"),
                ..case(
                    "a cohort too small to cross-check",
                    "crbm",
                    &Arc::new(first_cohort_patients(&train, 12)),
                )
            },
            Case {
                expect: Some("BUNDLE_CROSSCHECK_TOO_SMALL"),
                ..case(
                    "a cohort too small for a fixed-rule method with a conversion need",
                    "ctdna-tf-four-group",
                    &Arc::new(first_cohort_patients(&train, 12)),
                )
            },
            Case {
                expect: Some("BUNDLE_TEST_MARKER_MISSING"),
                refused_calls: 1,
                ..case(
                    "a kind-B fold bundle marker missing (refused between calls)",
                    kind_b,
                    &kind_b_train,
                )
            },
        ];

        for (i, case) in cases.into_iter().enumerate() {
            let name = case.name;
            let facts = if case.required {
                required_facts.clone()
            } else {
                crate::modules::method_list::builtin()
                    .method(&case.method)
                    .expect("a catalogue method")
                    .clone()
            };
            let seam = FakeStackRunSeam::new();
            let exec = StackMethodExecutor::with_seam(pool.clone(), seam.clone());
            let run_dir = rootfs::data_root().join(format!("case-{i}"));
            make_method_dirs(&run_dir, &case.method);
            let (mut ctx, _cancel) = executor_ctx(
                &run_dir,
                &case.method,
                Some(case.train),
                case.predict,
                None,
                case.config.save_models,
                RunTarget::TrainMethod,
            );
            ctx.config = case.config;
            ctx.cpus = detect_cpus();
            if case.required {
                ctx.list = required_list.clone();
            }
            ctx.min_draws = case.min_draws.unwrap_or(facts.min_draws);
            let preflight = call_bundle_preflight(&ctx, &facts).expect("a train call's context");
            let outcome = exec.execute(ctx).await.expect("an executor verdict");
            let reason = outcome.reason.clone();
            match &preflight {
                Ok(()) => assert!(
                    reason
                        .as_ref()
                        .map_or(true, |r| !r.code.starts_with("BUNDLE_")),
                    "{name}: preflight Ok but the executor refused {reason:?}"
                ),
                Err(e) => {
                    assert_eq!(outcome.state, TxrMethodState::Failed, "{name}");
                    let r = reason.expect("a failure reason");
                    assert_eq!(
                        (r.code.as_str(), r.detail.clone()),
                        (e.code(), e.to_string()),
                        "{name}"
                    );
                }
            }
            assert_eq!(
                preflight.as_ref().err().map(|e| e.code()),
                case.expect,
                "{name}: the case reaches the leg it names"
            );
            let calls = seam.calls.lock().unwrap_or_else(|e| e.into_inner());
            if preflight.is_err() {
                // The too-small and every other bundle refusal happen BEFORE
                // any container call (for `fitted` methods the cross-check
                // replaced the old fold-bundle refusal, which sat between
                // calls) — EXCEPT a fold-level bundle error: the main fit has
                // run by then, so [refused_calls] names exactly the calls the
                // executor made (the preflight still refuses on the same
                // input, just before running anything).
                assert_eq!(
                    calls.len(),
                    case.refused_calls,
                    "{name}: the executor had made exactly the calls the case names"
                );
            }
        }
    }

    /// A context without a train side (e.g. a predict-only reuse call) is an
    /// internal error from the preflight, never a panic.
    #[tokio::test]
    async fn call_bundle_preflight_without_a_train_side_is_an_error() {
        let method = "ctdna-tf-four-group";
        let (ctx, _cancel) = executor_ctx(
            &test_data_dir("preflight-no-train"),
            method,
            None,
            None,
            None,
            false,
            RunTarget::TrainMethod,
        );
        let facts = crate::modules::method_list::builtin().method(method).expect("facts");
        let err = call_bundle_preflight(&ctx, facts).expect_err("no train side");
        assert_eq!(err.status_code(), 500, "{err}");
        assert!(err.to_string().contains("no train side"), "{err}");
    }

    // ── reuse: the data-carrying conversion builds a train call's bundles ──

    /// A Files-mode reuse request over the cohort (the run's own patients
    /// table + a predict file): the reuse call scores the predict file, and
    /// the conversion is re-fitted from the model's scores over the cohort.
    fn cohort_reuse_request(asset_dir: &Path, digest: &str, method_id: &str) -> CreateRunRequest {
        CreateRunRequest {
            mode: TxrRunMode::Reuse,
            input: TxrRunInput {
                patients: Some(cohort_patients_table()),
                measurements: cohort_measurements_table(),
                predict_measurements: Some(cohort_measurements_table()),
                joins: Vec::new(),
                mapping: Vec::new(),
                keep_copies: false,
            },
            config: RunConfig {
                at_a_time: 2,
                decision_day: 56.0,
                look_ahead_day: 238.0,
                ..Default::default()
            },
            method_ids: Vec::new(),
            model_ids: vec![crate::modules::execution_engine::types::TxrModelAsset {
                model_id: "m-1".to_string(),
                host_dir: asset_dir.display().to_string(),
                tree_sha256: digest.to_string(),
                method_id: method_id.to_string(),
                method_version: "2.0.0".to_string(),
                env: TxrMethodEnv::digests("c".repeat(64), "d".repeat(64)),
                contract: "2.0".to_string(),
                conversions: Default::default(),
                method_facts: None,
                decision_day: None,
                features: Vec::new(),
            }],
            method_list_sequence: None,
        }
    }

    /// A model asset tree under `run_dir` + its digest.
    /// A saved training conversion for the reuse fixtures' (progression,
    /// 238) column: a rising logistic map with numbers no cohort fit lands on.
    fn saved_logistic_map() -> predictions::Conversions {
        predictions::Conversions::from([(
            "progression@238".to_string(),
            predictions::Conversion {
                kind: "logistic".to_string(),
                a: -0.4,
                b: 1.7,
                mu: 0.9,
                sd: 0.35,
                n: 120,
                rate: Some(0.4),
            },
        )])
    }

    fn fixture_asset(run_dir: &Path) -> (PathBuf, String) {
        let asset_dir = run_dir.join("asset-model");
        std::fs::create_dir_all(&asset_dir).unwrap();
        std::fs::write(asset_dir.join("model.rds"), "fixture-model").unwrap();
        let digest = crate::modules::sandbox::stack::tree_sha256(&asset_dir).unwrap();
        (asset_dir, digest)
    }

    /// The reuse fixture's prepared sides with the predict file cut to the
    /// cohort's first 12 patients, so the predict surface and the cohort
    /// score different patient sets (the conversion's cohort call must score
    /// the cohort, never the predict file).
    fn reuse_sides_with_a_smaller_predict_file(
        prepared: &PreparedRun,
    ) -> (Arc<CanonicalBundle>, Arc<CanonicalBundle>) {
        let train = prepared
            .train
            .clone()
            .expect("a Files-mode reuse carries the cohort");
        let predict = prepared.predict.as_deref().expect("the predict file");
        // The predict file has no patients table; cut it by the cohort's ids.
        let mut ids: Vec<&str> = train
            .patients
            .iter()
            .map(|p| p.patient_id.as_str())
            .collect();
        ids.sort_unstable();
        let keep: std::collections::HashSet<&str> = ids.into_iter().take(12).collect();
        let predict = Arc::new(subset_canonical(predict, &keep));
        (train, predict)
    }

    /// [`cohort_patients_table`] cut to the first `n` patients (the
    /// small-cohort reuse tests).
    fn cohort_patients_table_n(n: usize) -> crate::modules::file_validator::types::ParsedTable {
        let mut t = cohort_patients_table();
        t.rows.truncate(n);
        t
    }

    /// [`cohort_measurements_table`] cut to the first `n` patients.
    fn cohort_measurements_table_n(n: usize) -> crate::modules::file_validator::types::ParsedTable {
        let mut t = cohort_measurements_table();
        t.rows.truncate(n * 3);
        t
    }

    /// [`cohort_reuse_request`] over the first `n` patients (a cohort below
    /// the cross-check minimum; Files-mode reuse reads the predict
    /// measurements as the run's own, so both sides are cut together).
    fn small_cohort_reuse_request(
        asset_dir: &Path,
        digest: &str,
        method_id: &str,
        n: usize,
    ) -> CreateRunRequest {
        let mut req = cohort_reuse_request(asset_dir, digest, method_id);
        req.input.patients = Some(cohort_patients_table_n(n));
        req.input.measurements = cohort_measurements_table_n(n);
        req.input.predict_measurements = Some(cohort_measurements_table_n(n));
        req
    }

    /// [`cohort_patients_table`] with the PFS columns replaced by the given
    /// per-patient `(time, event)` cells (an empty cell = no pfs value at
    /// all, so progression is not readable for that patient) — the OS columns
    /// keep the fixture's, so death stays the learnable second outcome. The
    /// ids stay the fixture's `C01..` so the predict-file subsetting matches.
    fn cohort_patients_with_pfs(
        pfs: &[(Option<&str>, Option<&str>)],
    ) -> crate::modules::file_validator::types::ParsedTable {
        let mut rows = Vec::new();
        for (i, (t, e)) in pfs.iter().enumerate() {
            let n = i + 1;
            rows.push(vec![
                Some(format!("C{n:02}")),
                t.map(|s| s.to_string()),
                e.map(|s| s.to_string()),
                Some((120 + n * 10).to_string()),
                Some(if n % 3 == 0 { "1" } else { "0" }.to_string()),
            ]);
        }
        crate::modules::file_validator::types::ParsedTable {
            source: crate::modules::file_validator::types::ParsedTableSource {
                name: "fixture.csv".to_string(),
                format: crate::modules::file_validator::types::TableFormat::Csv,
            },
            header_row: 1,
            columns: [
                "patient_id".to_string(),
                "pfs_days".to_string(),
                "pfs_event".to_string(),
                "os_days".to_string(),
                "os_event".to_string(),
            ]
            .to_vec(),
            rows,
        }
    }

    /// [`cohort_patients_table`] with EVERY outcome cell empty (the pfs and
    /// os columns are present — the required column set — but every cell is
    /// blank, and no response column exists): not one patient carries any
    /// outcome to learn, so the cohort's own train bundle refuses with
    /// [`bundle::BundleError::NoTrainingPatient`] at `min_draws`.
    fn cohort_patients_with_no_outcomes(
        n: usize,
    ) -> crate::modules::file_validator::types::ParsedTable {
        let rows = (0..n)
            .map(|i| {
                vec![
                    Some(format!("C{:02}", i + 1)),
                    None,
                    None,
                    None,
                    None,
                ]
            })
            .collect();
        crate::modules::file_validator::types::ParsedTable {
            source: crate::modules::file_validator::types::ParsedTableSource {
                name: "fixture.csv".to_string(),
                format: crate::modules::file_validator::types::TableFormat::Csv,
            },
            header_row: 1,
            columns: [
                "patient_id".to_string(),
                "pfs_days".to_string(),
                "pfs_event".to_string(),
                "os_days".to_string(),
                "os_event".to_string(),
            ]
            .to_vec(),
            rows,
        }
    }

    /// One data-carrying reuse of the risk-only fixture model over a CUSTOM
    /// cohort patients table (the run's own side; the predict measurements
    /// are the same patients'), with the asset carrying `conversions`: runs
    /// the executor against the scripted seam and returns the verdict, the
    /// run dir and the seam's calls.
    async fn cohort_reuse_with_patients(
        name: &str,
        patients: crate::modules::file_validator::types::ParsedTable,
        conversions: predictions::Conversions,
    ) -> (MethodOutcome, PathBuf, Vec<SeamCall>) {
        let _g = rootfs::scoped_data_root(test_data_dir(name));
        let pool = merged_pool().await;
        let seam = FakeStackRunSeam::new();
        let exec = StackMethodExecutor::with_seam(pool, seam.clone());
        let run_dir = rootfs::data_root();
        let (asset_dir, digest) = fixture_asset(&run_dir);
        make_method_dirs(&run_dir, "m-1");
        let mut req = cohort_reuse_request(&asset_dir, &digest, "ctdna-tf-four-group");
        req.input.patients = Some(patients.clone());
        req.input.measurements = cohort_measurements_table_n(patients.rows.len());
        req.input.predict_measurements = Some(cohort_measurements_table_n(patients.rows.len()));
        req.model_ids[0].conversions = conversions;
        let prepared = prepare_run(
            &req.input,
            &req.config,
            TxrRunMode::Reuse,
            &req.method_ids,
            &req.model_ids,
        )
        .expect("the custom-cohort reuse fixture validates");
        let (train, predict) = reuse_sides_with_a_smaller_predict_file(&prepared);
        let (mut ctx, _cancel) = executor_ctx(
            &run_dir,
            "m-1",
            Some(train),
            Some(predict),
            prepared.predict_patients.clone(),
            false,
            RunTarget::ReuseModel {
                asset: req.model_ids[0].clone(),
            },
        );
        ctx.config = req.config.clone();
        let outcome = exec.execute(ctx).await.expect("verdict");
        let calls = seam.calls.lock().unwrap_or_else(|e| e.into_inner()).clone();
        (outcome, run_dir, calls)
    }

    /// The shown chance column is the SAVED map applied to the predict
    /// surface's OWN risks (the scripted seam's per-call formula) — the
    /// predict-only arm's rule — so the test sees that no cohort call's rows
    /// were stitched in. A predict-surface patient the cut predict file never
    /// scored keeps its own skipped note (the fixture cuts the bundle to the
    /// first 12 cohort patients while the predict patients table keeps the
    /// whole cohort).
    fn assert_saved_conversion_chances(
        run_dir: &Path,
        predict_scored: &[String],
        conversion: &predictions::Conversion,
    ) {
        let rows = recorded_chances(run_dir);
        let scored: std::collections::BTreeSet<&str> =
            predict_scored.iter().map(String::as_str).collect();
        assert!(
            rows.len() >= predict_scored.len(),
            "the predict surface's rows (plus the skipped ones)"
        );
        for (id, p, note) in &rows {
            if scored.contains(id.as_str()) {
                let risk = seam_risk(predict_scored, id).expect("every surface patient is scored");
                let want = conversion.apply(Some(risk)).expect("a scored risk");
                assert_eq!(p, &format!("{want:.6}"), "{id}: the saved map of its own risk");
                assert!(note.is_empty(), "{id}");
            } else {
                assert!(p.is_empty(), "{id}: a skipped patient has no chance");
                assert!(!note.is_empty(), "{id}: the skipped reason is kept");
            }
        }
    }


    /// The reuse fixture's prepared sides with the predict file kept whole
    /// AND three patients the cohort never saw appended (X31..X33, the same
    /// 3-draw pattern as C01): the predict surface is a strict superset of
    /// the cohort, so the shown column has both a cohort patient's
    /// cross-checked chance and an outsider's full-conversion one.
    fn reuse_sides_with_outsider_patients(
        prepared: &PreparedRun,
    ) -> (Arc<CanonicalBundle>, Arc<CanonicalBundle>) {
        let train = prepared
            .train
            .clone()
            .expect("a Files-mode reuse carries the cohort");
        let predict = prepared.predict.as_deref().expect("the predict file");
        let src: Vec<&crate::modules::file_validator::types::CanonicalValue> = predict
            .values
            .iter()
            .filter(|v| v.patient_id == "C01")
            .collect();
        assert_eq!(
            src.len(),
            3,
            "the outsider fixture clones C01's three draws"
        );
        let mut values = predict.values.clone();
        for i in 31..=33 {
            for v in &src {
                let mut x = (*v).clone();
                x.patient_id = format!("X{i:02}");
                values.push(x);
            }
        }
        let predict = Arc::new(CanonicalBundle {
            values,
            ..predict.clone()
        });
        (train, predict)
    }

    /// The cross-check facts `execute_reuse` derives for a Files-mode reuse
    /// — ONE construction (method_bundles + needs_list + [`run_task`] +
    /// [`cohort_folds`]) with the REUSE path's own settings
    /// ([`method_bundle_settings`], NOT the train call's covariates-bearing
    /// ones, and the context's cpus/min_draws) — so a test recomputes
    /// exactly the folds, strata outcome and needs the executor used.
    fn reuse_fixture_crosscheck(
        train: &CanonicalBundle,
        facts: &Method,
        config: &RunConfig,
        cpus: u32,
        min_draws: u32,
    ) -> (Vec<usize>, bundle::TrainBundle) {
        let settings = method_bundle_settings(config, cpus);
        let bundles = method_bundles(train, None, facts, &settings, min_draws).expect("bundles");
        let needs = needs_list(facts, &bundles.train.outcomes, &settings);
        let displayed = run_task(facts, config.endpoint, settings.look_ahead_day);
        let folds = cohort_folds(&bundles.train, &needs, &displayed, &settings)
            .expect("the reuse cohort passes the cross-check");
        (folds, bundles.train)
    }

    /// The data-carrying reuse conversion builds the cohort's bundles with
    /// [`method_bundles`] (marker set → train bundle → test bundle over the
    /// cohort itself, no predict file): its cohort call receives exactly that
    /// train bundle's params and that test bundle's scored rows — the cohort's
    /// patients, not the (smaller) predict file's — and the conversion is
    /// re-fitted (Recalibrated).
    #[tokio::test]
    async fn executor_reuse_with_cohort_converts_over_the_train_call_bundles() {
        let _g = rootfs::scoped_data_root(test_data_dir("executor-reuse-cohort"));
        let pool = merged_pool().await;
        let seam = FakeStackRunSeam::new();
        let exec = StackMethodExecutor::with_seam(pool, seam.clone());
        let run_dir = rootfs::data_root();
        let (asset_dir, digest) = fixture_asset(&run_dir);
        make_method_dirs(&run_dir, "m-1");
        let method = "ctdna-tf-four-group";
        let mut req = cohort_reuse_request(&asset_dir, &digest, method);
        // The saved model also carries its training conversion: a run with
        // its own patients' outcomes still refits on them (the refit wins).
        let saved = saved_logistic_map();
        req.model_ids[0].conversions = saved.clone();
        let prepared = prepare_run(
            &req.input,
            &req.config,
            TxrRunMode::Reuse,
            &req.method_ids,
            &req.model_ids,
        )
        .expect("the reuse fixture validates");
        let (train, predict) = reuse_sides_with_a_smaller_predict_file(&prepared);
        let (mut ctx, _cancel) = executor_ctx(
            &run_dir,
            "m-1",
            Some(train.clone()),
            Some(predict.clone()),
            prepared.predict_patients.clone(),
            false,
            RunTarget::ReuseModel {
                asset: req.model_ids[0].clone(),
            },
        );
        ctx.config = req.config.clone();
        let facts = crate::modules::method_list::builtin().method(method).expect("facts");
        let expected = method_bundles(
            &train,
            None,
            facts,
            &method_bundle_settings(&ctx.config, ctx.cpus),
            ctx.min_draws,
        )
        .expect("the cohort's train call bundles build");
        let mut cohort_ids: Vec<String> = train
            .patients
            .iter()
            .map(|p| p.patient_id.clone())
            .collect();
        cohort_ids.sort();
        let mut predict_ids: Vec<String> = predict
            .values
            .iter()
            .map(|v| v.patient_id.clone())
            .collect();
        predict_ids.sort();
        predict_ids.dedup();
        assert!(
            predict_ids.len() < cohort_ids.len(),
            "the predict file is smaller"
        );

        let outcome = exec.execute(ctx).await.expect("verdict");
        assert_eq!(
            outcome.state,
            TxrMethodState::Finished,
            "{:?}",
            outcome.reason
        );
        assert_eq!(
            outcome.prob_source,
            Some(TxrProbSource::Recalibrated),
            "a risk-only reuse with the cohort re-fits the conversion"
        );
        let calls = seam.calls.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(calls.len(), 2, "the predict-surface call + the cohort call");
        assert!(calls.iter().all(|c| c.mode == MethodRunMode::ReuseModel));
        assert_eq!(calls[0].scored, predict_ids, "the predict surface");
        assert_eq!(
            calls[1].scored, cohort_ids,
            "the cohort, not the predict file"
        );
        assert_ne!(calls[1].scored, calls[0].scored);
        assert_eq!(
            calls[1].scored, expected.test.scored,
            "the cohort test bundle"
        );
        assert_eq!(
            calls[1].params, expected.train.params,
            "the cohort train bundle"
        );
        drop(calls);
        // The recorded map is the cohort refit, not the saved one.
        let recorded = predictions::read_conversions(&run_dir, "m-1").expect("recorded");
        assert_eq!(recorded.keys().collect::<Vec<_>>(), vec!["progression@238"]);
        assert_ne!(recorded, saved, "the cohort refit, not the saved training map");
    }

    /// Audit fix 7: a model WITHOUT recorded features (saved before they were
    /// kept) keeps today's selection on a one-marker predict file — the
    /// count rule over the file's main markers, for the predict surface and
    /// the cohort refit alike — never the recorded-features path.
    #[tokio::test]
    async fn executor_reuse_without_recorded_features_keeps_todays_selection() {
        let _g = rootfs::scoped_data_root(test_data_dir("executor-reuse-no-recorded"));
        let pool = merged_pool().await;
        let seam = FakeStackRunSeam::new();
        let exec = StackMethodExecutor::with_seam(pool, seam.clone());
        let run_dir = rootfs::data_root();
        let (asset_dir, digest) = fixture_asset(&run_dir);
        make_method_dirs(&run_dir, "m-1");
        let method = "ctdna-tf-four-group";
        let req = cohort_reuse_request(&asset_dir, &digest, method);
        assert!(
            req.model_ids[0].features.is_empty(),
            "the model was saved before features were recorded"
        );
        let prepared = prepare_run(
            &req.input,
            &req.config,
            TxrRunMode::Reuse,
            &req.method_ids,
            &req.model_ids,
        )
        .expect("the reuse fixture validates");
        let (train, predict) = reuse_sides_with_a_smaller_predict_file(&prepared);
        let (mut ctx, _cancel) = executor_ctx(
            &run_dir,
            "m-1",
            Some(train.clone()),
            Some(predict.clone()),
            prepared.predict_patients.clone(),
            false,
            RunTarget::ReuseModel {
                asset: req.model_ids[0].clone(),
            },
        );
        ctx.config = req.config.clone();

        let outcome = exec.execute(ctx).await.expect("verdict");
        assert_eq!(
            outcome.state,
            TxrMethodState::Finished,
            "{:?}",
            outcome.reason
        );
        let calls = seam.calls.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(calls.len(), 2, "the predict-surface call + the cohort refit call");
        // Today's selection on the one-marker file: every call's params carry
        // the file's main marker (the count rule), never an empty or
        // recorded-features set.
        for c in calls.iter() {
            assert_eq!(
                c.params["markers"],
                serde_json::json!(["14804-9"]),
                "{c:?}"
            );
        }
    }

    /// Audit fix 2: a model WITH recorded features — "LDH" recorded, the
    /// predict file measures "ldh" — resolves every recorded feature to the
    /// predict file's own marker name with the saved-model eligibility's
    /// matcher (case-insensitive), so eligibility "can run" and the run
    /// agree: the reuse run runs on the file's spelling instead of refusing
    /// `BUNDLE_TEST_MARKER_MISSING` with the recorded spelling.
    #[tokio::test]
    async fn executor_reuse_resolves_recorded_features_to_the_file_spelling() {
        fn lower_case_marker(table: &mut crate::modules::file_validator::types::ParsedTable) {
            for row in &mut table.rows {
                if let Some(cell) = row.get_mut(2) {
                    *cell = Some("ldh".to_string());
                }
            }
        }

        let _g = rootfs::scoped_data_root(test_data_dir("executor-reuse-recorded-lower"));
        let pool = merged_pool().await;
        let seam = FakeStackRunSeam::new();
        let exec = StackMethodExecutor::with_seam(pool, seam.clone());
        let run_dir = rootfs::data_root();
        let (asset_dir, digest) = fixture_asset(&run_dir);
        make_method_dirs(&run_dir, "m-1");
        let method = "ctdna-tf-four-group";
        let mut req = cohort_reuse_request(&asset_dir, &digest, method);
        req.model_ids[0].features = vec!["LDH".to_string()];
        lower_case_marker(&mut req.input.measurements);
        lower_case_marker(
            req.input
                .predict_measurements
                .as_mut()
                .expect("the reuse fixture carries a predict table"),
        );
        let prepared = prepare_run(
            &req.input,
            &req.config,
            TxrRunMode::Reuse,
            &req.method_ids,
            &req.model_ids,
        )
        .expect("the reuse fixture validates");
        let (train, predict) = reuse_sides_with_a_smaller_predict_file(&prepared);
        let (mut ctx, _cancel) = executor_ctx(
            &run_dir,
            "m-1",
            Some(train.clone()),
            Some(predict.clone()),
            prepared.predict_patients.clone(),
            false,
            RunTarget::ReuseModel {
                asset: req.model_ids[0].clone(),
            },
        );
        ctx.config = req.config.clone();

        let outcome = exec.execute(ctx).await.expect("verdict");
        assert_eq!(
            outcome.state,
            TxrMethodState::Finished,
            "{:?}",
            outcome.reason
        );
        let calls = seam.calls.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(calls.len(), 2, "the predict-surface call + the cohort refit call");
        for c in calls.iter() {
            assert_eq!(
                c.params["markers"],
                serde_json::json!(["ldh"]),
                "the recorded 'LDH' resolved to the file's 'ldh': {c:?}"
            );
        }
    }

    /// A refusal while building the reuse conversion's cohort bundles is
    /// [`method_bundles`]' refusal (no predict file), code and detail, and it
    /// comes BEFORE any container call (brief 4's order: the cohort stage is
    /// bundle-stage — a refusal never reaches the sandbox, the train path's
    /// rule). The case, with covariates on: the cohort's measurements carry a
    /// patient (`X99`) that its patients table does not, and the predict file
    /// is a smaller set of table patients. The cohort's test bundle — over
    /// the cohort with its own patients table — scores `X99` and is refused
    /// `BUNDLE_TEST_PATIENT_UNKNOWN`. A cohort test bundle built over the
    /// predict file instead would be refused differently (no predict patients
    /// table).
    #[tokio::test]
    async fn executor_reuse_cohort_refusal_is_the_train_call_bundle_refusal() {
        use crate::modules::file_validator::types::{CanonCell, CanonicalValue};

        let _g = rootfs::scoped_data_root(test_data_dir("executor-reuse-cohort-refusal"));
        let pool = merged_pool().await;
        let run_dir = rootfs::data_root();
        let (asset_dir, digest) = fixture_asset(&run_dir);
        make_method_dirs(&run_dir, "m-1");
        let method = "ctdna-tf-four-group";
        let req = cohort_reuse_request(&asset_dir, &digest, method);
        let prepared = prepare_run(
            &req.input,
            &req.config,
            TxrRunMode::Reuse,
            &req.method_ids,
            &req.model_ids,
        )
        .expect("the reuse fixture validates");
        let (train, predict) = reuse_sides_with_a_smaller_predict_file(&prepared);

        // Covariates on every table patient; X99 has draws but no table row.
        let mut cohort = (*train).clone();
        for (i, p) in cohort.patients.iter_mut().enumerate() {
            p.covariates = vec![("age".to_string(), CanonCell::Number(40.0 + i as f64))];
        }
        let first = cohort.patients[0].patient_id.clone();
        let unknown: Vec<CanonicalValue> = cohort
            .values
            .iter()
            .filter(|v| v.patient_id == first)
            .map(|v| CanonicalValue {
                patient_id: "X99".to_string(),
                ..v.clone()
            })
            .collect();
        cohort.values.extend(unknown);
        let predict_patients: Arc<[CanonicalPatient]> =
            Arc::from(cohort.patients.clone().into_boxed_slice());
        let cohort = Arc::new(cohort);

        let seam = FakeStackRunSeam::new();
        let exec = StackMethodExecutor::with_seam(pool, seam.clone());
        let (mut ctx, _cancel) = executor_ctx(
            &run_dir,
            "m-1",
            Some(cohort.clone()),
            Some(predict),
            Some(predict_patients),
            false,
            RunTarget::ReuseModel {
                asset: req.model_ids[0].clone(),
            },
        );
        ctx.config = RunConfig {
            covariates: true,
            ..req.config.clone()
        };
        let facts = crate::modules::method_list::builtin().method(method).expect("facts");
        let refusal = method_bundles(
            &cohort,
            None,
            facts,
            &method_bundle_settings(&ctx.config, ctx.cpus),
            ctx.min_draws,
        )
        .err()
        .expect("the cohort's test bundle refuses X99");
        assert_eq!(
            refusal,
            bundle::BundleError::TestPatientWithoutCovariateRow {
                patient_id: "X99".to_string()
            }
        );

        let outcome = exec.execute(ctx).await.expect("verdict");
        assert_eq!(outcome.state, TxrMethodState::Failed);
        let reason = outcome.reason.expect("a failure reason");
        assert_eq!(
            (reason.code.as_str(), reason.detail),
            (refusal.code(), refusal.to_string())
        );
        let calls = seam.calls.lock().unwrap_or_else(|e| e.into_inner());
        assert!(
            calls.is_empty(),
            "the cohort bundle refusal is before the first call — no call ran \
             (brief 4 moved the cohort stage ahead of the predict-surface call)"
        );
        drop(calls);
    }

    /// Brief 4: a data-carrying reuse cross-fits ITS conversion on the
    /// cohort folds ([`cohort_folds`], the train path's ONE construction) —
    /// with no extra method runs: a cohort patient's shown chance is
    /// conversion_k applied to its cohort score (fitted on the OTHER folds'
    /// scores + outcomes only), a predict-surface patient the cohort never
    /// saw keeps the full-cohort conversion, conversions.json keeps its one
    /// entry (the FULL conversion — the per-fold maps only shape the shown
    /// column), and the call count stays the two calls of before (predict
    /// surface + cohort).
    #[tokio::test]
    async fn executor_reuse_cross_fits_its_conversion() {
        let _g = rootfs::scoped_data_root(test_data_dir("executor-reuse-crossfit"));
        let pool = merged_pool().await;
        let seam = FakeStackRunSeam::new();
        let exec = StackMethodExecutor::with_seam(pool, seam.clone());
        let run_dir = rootfs::data_root();
        let (asset_dir, digest) = fixture_asset(&run_dir);
        make_method_dirs(&run_dir, "m-1");
        let method = "ctdna-tf-four-group";
        let mut req = cohort_reuse_request(&asset_dir, &digest, method);
        let saved = saved_logistic_map();
        req.model_ids[0].conversions = saved.clone();
        let prepared = prepare_run(
            &req.input,
            &req.config,
            TxrRunMode::Reuse,
            &req.method_ids,
            &req.model_ids,
        )
        .expect("the reuse fixture validates");
        let (train, predict) = reuse_sides_with_outsider_patients(&prepared);
        let facts = crate::modules::method_list::builtin()
            .method(method)
            .expect("facts");

        let (mut ctx, _cancel) = executor_ctx(
            &run_dir,
            "m-1",
            Some(train.clone()),
            Some(predict),
            prepared.predict_patients.clone(),
            false,
            RunTarget::ReuseModel {
                asset: req.model_ids[0].clone(),
            },
        );
        ctx.config = req.config.clone();
        let (config, cpus, min_draws) = (req.config.clone(), ctx.cpus, ctx.min_draws);
        let outcome = exec.execute(ctx).await.expect("verdict");
        assert_eq!(
            outcome.state,
            TxrMethodState::Finished,
            "{:?}",
            outcome.reason
        );
        assert_eq!(outcome.prob_source, Some(TxrProbSource::Recalibrated));
        assert_eq!(
            outcome.coverage.map(|c| (c.scored, c.eligible)),
            Some((33, 33)),
            "the column covers the whole predict surface"
        );

        let calls = seam.calls.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            calls.len(),
            2,
            "no new container calls: the predict surface + the cohort, as before"
        );
        assert!(calls.iter().all(|c| c.mode == MethodRunMode::ReuseModel));
        let full_scored = calls[0].scored.clone();
        let cohort_scored = calls[1].scored.clone();
        drop(calls);
        assert_eq!(full_scored.len(), 33, "the predict surface + the outsiders");
        assert_eq!(cohort_scored.len(), 30, "the cohort");
        let outsiders: Vec<&String> = full_scored
            .iter()
            .filter(|id| !cohort_scored.contains(id))
            .collect();
        assert_eq!(outsiders.len(), 3, "X31..X33 are never in the cohort");

        // Recompute the cross-check the executor used (the reuse path's own
        // settings/context) and the fold conversions from the seam's scores —
        // exactly the train-path tests' recomputation.
        let (folds, train_bundle) =
            reuse_fixture_crosscheck(&train, facts, &config, cpus, min_draws);
        let fold_of = fold_of_patients(&train_bundle, &folds);
        let outcomes_csv = bundle::parse_csv(
            &train_bundle
                .files
                .iter()
                .find(|f| f.name == "outcomes.csv")
                .expect("outcomes.csv")
                .csv,
        )
        .expect("the bundle's own CSV parses");
        let spec = predictions::PredictionSpec::new(facts);
        let cohort_map: BTreeMap<String, Option<f64>> = cohort_scored
            .iter()
            .map(|id| (id.clone(), seam_risk(&cohort_scored, id)))
            .collect();
        let full_conversion = predictions::fit_recalibration(
            &spec,
            &outcomes_csv,
            &cohort_map,
            "progression",
            Some(238.0),
        )
        .expect("the full conversion fits");
        let fold_conversions: Vec<_> = (0..predictions::CROSS_FIT_FOLDS)
            .map(|k| {
                let others: BTreeMap<String, Option<f64>> = cohort_map
                    .iter()
                    .filter(|(id, _)| fold_of.get(id.as_str()).copied() != Some(k))
                    .map(|(id, r)| (id.clone(), *r))
                    .collect();
                predictions::fit_recalibration(
                    &spec,
                    &fold_calibration_outcomes(&outcomes_csv, &fold_of, k),
                    &others,
                    "progression",
                    Some(238.0),
                )
                .expect("the fold conversion fits")
            })
            .collect();
        // conversions.json keeps its one entry, the FULL conversion on all
        // cohort scores (the per-fold maps only shape the shown column).
        let recorded = predictions::read_conversions(&run_dir, "m-1").expect("recorded");
        assert_eq!(
            recorded.keys().collect::<Vec<_>>(),
            vec!["progression@238"],
            "the recorded map's shape is unchanged"
        );
        assert_eq!(
            recorded["progression@238"], full_conversion,
            "conversions.json = the full cohort conversion"
        );
        assert_ne!(
            recorded, saved,
            "the cohort refit, not the saved training map"
        );

        // The shown column: the predict surface's rows in its order; a
        // cohort patient's chance = conversion_k applied to its COHORT
        // score, an outsider's = the full conversion applied to the
        // predict-call score.
        let chance = std::fs::read_to_string(run_dir.join("output/m-1/chance.csv")).unwrap();
        let chance = bundle::parse_csv(&chance).unwrap();
        let (ids, probs) = (
            chance.col("patient_id").unwrap(),
            chance.col("probability").unwrap(),
        );
        assert_eq!(ids.len(), 33, "every surface patient keeps its row");
        let mut differs = false;
        for (id, prob) in ids.iter().zip(probs) {
            let (risk, conversion, which) = if cohort_scored.contains(id) {
                let k = *fold_of.get(id.as_str()).expect("a cohort patient's fold");
                (
                    seam_risk(&cohort_scored, id).expect("a cohort score"),
                    &fold_conversions[k],
                    "the fold's own conversion",
                )
            } else {
                (
                    seam_risk(&full_scored, id).expect("an outsider score"),
                    &full_conversion,
                    "the full-cohort conversion (never in it)",
                )
            };
            let expected = conversion.apply(Some(risk)).expect("a scored risk");
            assert_eq!(prob, &format!("{expected:.6}"), "{id}: {which}");
            if (full_conversion.apply(Some(risk)).unwrap() - expected).abs() > 1e-9 {
                differs = true;
            }
        }
        assert!(
            differs,
            "the fold conversions differ from the full one on this cohort: the test must see it"
        );
    }

    /// Brief 1: a data-carrying reuse whose cohort is too small for the
    /// cross-check FALLS BACK to the model's SAVED conversion instead of
    /// refusing — this test REPLACES the old refusal pin
    /// `executor_reuse_refuses_a_cohort_too_small_for_the_crosscheck`, on the
    /// same 14-patient fixture (14 < 15 = [`bundle::CROSSCHECK_MIN_PATIENTS`]:
    /// the cohort's bundles still build — every outcome has 14 eligible
    /// patients, >= MIN_TRAINING_PATIENTS — but some fold's training part has
    /// only 14 - ceil(14/3) = 9 < 10 known labels, the train path's refusal,
    /// recomputed below to prove THIS test exercises condition (b)). The run
    /// now finishes Converted: the shown rows are the predict-surface ones
    /// with the saved map's chances, the ONLY container call is the
    /// predict-surface one (zero COHORT calls — the `BUNDLE_CROSSCHECK_TOO_
    /// SMALL` refusal came before any cohort call) and conversions.json is
    /// the saved map, exactly as a predict-only reuse records it.
    #[tokio::test]
    async fn executor_reuse_falls_back_to_the_saved_conversion_on_a_too_small_cohort() {
        let n = bundle::CROSSCHECK_MIN_PATIENTS - 1;
        let saved = saved_logistic_map();
        let (outcome, run_dir, calls) = cohort_reuse_with_patients(
            "executor-reuse-too-small",
            cohort_patients_table_n(n),
            saved.clone(),
        )
        .await;
        assert_eq!(outcome.state, TxrMethodState::Finished, "{:?}", outcome.reason);
        assert_eq!(outcome.prob_source, Some(TxrProbSource::Converted));
        assert_eq!(
            calls.len(),
            1,
            "the predict-surface call only — no cohort call (the too-small \
             refusal came before it)"
        );
        assert_eq!(calls[0].mode, MethodRunMode::ReuseModel);
        assert_saved_conversion_chances(&run_dir, &calls[0].scored, &saved["progression@238"]);
        assert_eq!(
            predictions::read_conversions(&run_dir, "m-1").expect("recorded"),
            saved,
            "the saved map, recorded as the predict-only arm records it"
        );
    }

    /// Brief 1 (condition b): a cohort AT or above
    /// [`bundle::CROSSCHECK_MIN_PATIENTS`] whose labels do NOT give both
    /// classes (only the label condition fails — the size is fine) falls back
    /// to the saved conversion instead of refusing: an all-censored-before-
    /// the-look-ahead cohort (every pfs follow-up ends before the horizon —
    /// no label at all) and a one-class cohort (every event by the
    /// look-ahead — nobody followed beyond it). Both finish Converted with
    /// the saved map's chances on the predict surface's rows, one call.
    #[tokio::test]
    async fn executor_reuse_falls_back_for_censored_and_one_class_cohorts() {
        let all_censored: Vec<(Option<&str>, Option<&str>)> =
            (0..30).map(|_| (Some("100"), Some("0"))).collect();
        let one_class: Vec<(Option<&str>, Option<&str>)> =
            (0..30).map(|_| (Some("100"), Some("1"))).collect();
        for (name, pfs) in [
            ("executor-reuse-censored", all_censored),
            ("executor-reuse-one-class", one_class),
        ] {
            let saved = saved_logistic_map();
            let (outcome, run_dir, calls) = cohort_reuse_with_patients(
                name,
                cohort_patients_with_pfs(&pfs),
                saved.clone(),
            )
            .await;
            assert_eq!(
                outcome.state,
                TxrMethodState::Finished,
                "{name}: {:?}",
                outcome.reason
            );
            assert_eq!(outcome.prob_source, Some(TxrProbSource::Converted), "{name}");
            assert_eq!(
                calls.len(),
                1,
                "{name}: the predict-surface call only — no cohort call"
            );
            assert_saved_conversion_chances(&run_dir, &calls[0].scored, &saved["progression@238"]);
            assert_eq!(
                predictions::read_conversions(&run_dir, "m-1").expect("recorded"),
                saved,
                "{name}: the saved map recorded"
            );
        }
    }

    /// Brief 1 (condition a): a cohort whose own train call has NO learnable
    /// outcome (every outcome's eligible patients are below
    /// [`bundle::MIN_TRAINING_PATIENTS`] — an effectively empty outcome
    /// column for learning) no longer refuses the method with
    /// `BUNDLE_NO_LEARNABLE_OUTCOME`: the run falls back to the saved
    /// conversion (Converted), with only the predict-surface call (no cohort
    /// call) and the saved map recorded.
    #[tokio::test]
    async fn executor_reuse_falls_back_when_no_outcome_is_learnable() {
        let n = bundle::MIN_TRAINING_PATIENTS - 1;
        let saved = saved_logistic_map();
        let (outcome, run_dir, calls) = cohort_reuse_with_patients(
            "executor-reuse-no-learnable",
            cohort_patients_table_n(n),
            saved.clone(),
        )
        .await;
        assert_eq!(outcome.state, TxrMethodState::Finished, "{:?}", outcome.reason);
        assert_eq!(outcome.prob_source, Some(TxrProbSource::Converted));
        assert_eq!(
            calls.len(),
            1,
            "the predict-surface call only — the cohort stage is skipped for \
             a cohort with no learnable outcome"
        );
        assert_saved_conversion_chances(&run_dir, &calls[0].scored, &saved["progression@238"]);
        assert_eq!(
            predictions::read_conversions(&run_dir, "m-1").expect("recorded"),
            saved
        );
    }

    /// Brief 1: the fallback with a saved model that has NO usable
    /// conversion (it kept none) — the same too-small cohort still succeeds:
    /// prob_source `none`, every scored row carries the existing predict-only
    /// note, no conversions.json is written, and the one predict-surface
    /// call runs (no cohort call).
    #[tokio::test]
    async fn executor_reuse_falls_back_with_no_usable_saved_conversion() {
        let n = bundle::CROSSCHECK_MIN_PATIENTS - 1;
        let (outcome, run_dir, calls) = cohort_reuse_with_patients(
            "executor-reuse-too-small-no-map",
            cohort_patients_table_n(n),
            predictions::Conversions::new(),
        )
        .await;
        assert_eq!(outcome.state, TxrMethodState::Finished, "{:?}", outcome.reason);
        assert_eq!(outcome.prob_source, Some(TxrProbSource::None));
        assert_eq!(outcome.coverage.as_ref().map(|c| c.scored), Some(0));
        let rows = recorded_chances(&run_dir);
        assert!(!rows.is_empty());
        let scored: std::collections::BTreeSet<&str> =
            calls[0].scored.iter().map(String::as_str).collect();
        for (id, p, note) in &rows {
            assert!(p.is_empty(), "{id}: no probability");
            if scored.contains(id.as_str()) {
                assert_eq!(
                    note,
                    "no native probability, and this saved model has no score-to-chance conversion (it was saved before the app kept one)"
                );
            } else {
                assert!(!note.is_empty(), "{id}: the skipped reason is kept");
            }
        }
        assert!(
            !run_dir
                .join("output/m-1")
                .join(predictions::CONVERSIONS_FILE)
                .exists(),
            "nothing was applied, nothing recorded"
        );
        assert_eq!(
            calls.len(),
            1,
            "the predict-surface call only — no cohort call"
        );
    }

    /// Brief 1 (condition c): a cohort that PASSES the cross-check (its
    /// strata outcome is the learned DEATH outcome — the run's shown
    /// progression column is empty, so the bundle learns only death; the
    /// strata and the fit therefore read different outcomes) but whose FULL
    /// conversion cannot be fitted (no usable progression (score, label)
    /// pair — n == 0) falls back AFTER the cohort call: the run finishes
    /// Converted, the shown rows are the predict surface's OWN rows (never
    /// the cohort call's stitched values) and conversions.json is the saved
    /// map.
    #[tokio::test]
    async fn executor_reuse_falls_back_when_the_cohort_fit_has_no_usable_pairs() {
        // pfs columns entirely empty: progression is not learned (the shown
        // outcome), death is (30 eligible) — the cross-check stratifies on
        // death and passes, then the full fit on progression has no pair.
        let empty: Vec<(Option<&str>, Option<&str>)> = (0..30).map(|_| (None, None)).collect();
        let saved = saved_logistic_map();
        let (outcome, run_dir, calls) = cohort_reuse_with_patients(
            "executor-reuse-fit-no-pairs",
            cohort_patients_with_pfs(&empty),
            saved.clone(),
        )
        .await;
        assert_eq!(outcome.state, TxrMethodState::Finished, "{:?}", outcome.reason);
        assert_eq!(outcome.prob_source, Some(TxrProbSource::Converted));
        assert_eq!(
            calls.len(),
            2,
            "the predict-surface call + the cohort call (the fit refusal comes \
             AFTER the cohort call)"
        );
        // The shown rows are the predict surface's OWN — its 12 patients with
        // the saved map's chances, never the cohort call's 30 stitched rows
        // (the helper proves the chance values come from the predict call's
        // risks); the count is the surface's 12 + the 18 predict-table
        // patients the cut bundle never scored.
        assert_saved_conversion_chances(&run_dir, &calls[0].scored, &saved["progression@238"]);
        let chance = bundle::parse_csv(
            &std::fs::read_to_string(run_dir.join("output/m-1/chance.csv")).unwrap(),
        )
        .unwrap();
        let ids = chance.col("patient_id").unwrap();
        assert_eq!(ids.len(), 30, "the predict surface + its skipped rows");
        assert_eq!(
            predictions::read_conversions(&run_dir, "m-1").expect("recorded"),
            saved,
            "the saved map recorded by the fallback"
        );
    }

    /// Brief 2 (the `BUNDLE_NO_TRAINING_PATIENT` arm of condition (a)): a
    /// cohort whose pfs, os AND response cells are ALL empty — not one
    /// patient carries any outcome to learn, so the first-stage train bundle
    /// gets no row at all — no longer refuses the method with
    /// `BUNDLE_NO_TRAINING_PATIENT`: it is the same "cannot fit" cause as
    /// [`bundle::BundleError::NoLearnableOutcome`], so the run falls back to
    /// the saved conversion (Converted), with only the predict-surface call
    /// (no cohort call — the fallback is marked before the cohort stage is
    /// even entered) and the saved map recorded.
    #[tokio::test]
    async fn executor_reuse_falls_back_when_the_cohort_has_no_outcome_data_at_all() {
        let saved = saved_logistic_map();
        let (outcome, run_dir, calls) = cohort_reuse_with_patients(
            "executor-reuse-no-outcome-data",
            cohort_patients_with_no_outcomes(30),
            saved.clone(),
        )
        .await;
        assert_eq!(outcome.state, TxrMethodState::Finished, "{:?}", outcome.reason);
        assert_eq!(outcome.prob_source, Some(TxrProbSource::Converted));
        assert_eq!(
            calls.len(),
            1,
            "the predict-surface call only — no cohort call (the \
             BUNDLE_NO_TRAINING_PATIENT cause is the first-stage mark)"
        );
        assert_saved_conversion_chances(&run_dir, &calls[0].scored, &saved["progression@238"]);
        assert_eq!(
            predictions::read_conversions(&run_dir, "m-1").expect("recorded"),
            saved,
            "the saved map, recorded as the predict-only arm records it"
        );
    }

    /// Brief 1 (condition c) at the FOLD level: a cohort that PASSES the
    /// cross-check AND whose FULL conversion can be fitted, but where ONE
    /// fold's training part (the OTHER folds' patients) carries no usable
    /// progression (score, label) pair — n == 0 there — falls back to the
    /// saved conversion AFTER the cohort call, exactly like the full-fit
    /// case. Construction: every patient keeps the fixture's DEATH follow-up
    /// (the cohort learns death only — a single progression pair stays below
    /// [`bundle::MIN_TRAINING_PATIENTS`], so the cross-check stratifies on
    /// death and passes while the conversion fits progression), and that ONE
    /// progression label belongs to a patient a probe places in fold 0 — so
    /// fold 0's training part has no progression label at all while the full
    /// fit (and the other two folds) have one.
    #[tokio::test]
    async fn executor_reuse_falls_back_when_one_fold_fit_has_no_usable_pairs() {
        let saved = saved_logistic_map();
        // Probe 1 (the no-progression cohort): the folds, which depend on the
        // DEATH strata alone — progression is not learned in either the blank
        // or the single-pair shape (0 or 1 eligible patients), so these are
        // the folds the real run uses.
        let blank: Vec<(Option<&str>, Option<&str>)> = (0..30).map(|_| (None, None)).collect();
        let kept_patient = {
            let _g = rootfs::scoped_data_root(test_data_dir("executor-reuse-fold-c-probe"));
            let run_dir = rootfs::data_root();
            let (asset_dir, digest) = fixture_asset(&run_dir);
            make_method_dirs(&run_dir, "m-1");
            let mut req = cohort_reuse_request(&asset_dir, &digest, "ctdna-tf-four-group");
            req.input.patients = Some(cohort_patients_with_pfs(&blank));
            req.input.measurements = cohort_measurements_table_n(30);
            req.input.predict_measurements = Some(cohort_measurements_table_n(30));
            req.model_ids[0].conversions = saved.clone();
            let prepared = prepare_run(
                &req.input,
                &req.config,
                TxrRunMode::Reuse,
                &req.method_ids,
                &req.model_ids,
            )
            .expect("the probe fixture validates");
            let train = prepared
                .train
                .clone()
                .expect("the Files-mode reuse carries the cohort");
            let facts = crate::modules::method_list::builtin()
                .method("ctdna-tf-four-group")
                .expect("facts");
            let (folds, train_bundle) = reuse_fixture_crosscheck(&train, facts, &req.config, 4, 2);
            train_bundle
                .patient_ids
                .iter()
                .zip(&folds)
                .find(|(_, f)| **f == 0)
                .map(|(id, _)| id.clone())
                .expect("fold 0 has a patient")
        };
        // The real cohort: every patient keeps the fixture's DEATH follow-up
        // (death is the one learned outcome — one progression pair stays
        // below [`bundle::MIN_TRAINING_PATIENTS`], so the cross-check
        // stratifies on death and passes) and the ONE progression pair,
        // followed BEYOND the look-ahead (label 0 — one usable pair for the
        // FULL fit), on the patient probe 1 placed in fold 0.
        let idx: usize = kept_patient[1..]
            .parse::<usize>()
            .expect("the C<nn> id is 1-based")
            .checked_sub(1)
            .expect("1-based id");
        let mut pfs: Vec<(Option<&str>, Option<&str>)> = vec![(None, None); 30];
        pfs[idx] = (Some("300"), Some("0"));
        let patients = cohort_patients_with_pfs(&pfs);

        // Probe 2 (the real cohort): the SAME bundle constructions the
        // executor uses — the cross-check passes; the FULL conversion fits
        // (its one (score, label) pair is usable, so this is NOT the full-fit
        // (c) case); and fold 0's training part — the OTHER folds' patients,
        // exactly the `other_ids` of the per-fold fit — has NO usable pair,
        // the fold-level (c) case. The cohort scores are the scripted seam's
        // deterministic per-row hazards over the cohort call's scored ids
        // (the test bundle over the cohort itself, SORTED — the same ids the
        // executor's cohort call writes).
        {
            let _g = rootfs::scoped_data_root(test_data_dir("executor-reuse-fold-c-probe2"));
            let run_dir = rootfs::data_root();
            let (asset_dir, digest) = fixture_asset(&run_dir);
            make_method_dirs(&run_dir, "m-1");
            let mut req = cohort_reuse_request(&asset_dir, &digest, "ctdna-tf-four-group");
            req.input.patients = Some(patients.clone());
            req.input.measurements = cohort_measurements_table_n(30);
            req.input.predict_measurements = Some(cohort_measurements_table_n(30));
            req.model_ids[0].conversions = saved.clone();
            let prepared = prepare_run(
                &req.input,
                &req.config,
                TxrRunMode::Reuse,
                &req.method_ids,
                &req.model_ids,
            )
            .expect("the real-cohort fixture validates");
            let train = prepared
                .train
                .clone()
                .expect("the Files-mode reuse carries the cohort");
            let facts = crate::modules::method_list::builtin()
                .method("ctdna-tf-four-group")
                .expect("facts");
            let (folds, train_bundle) = reuse_fixture_crosscheck(&train, facts, &req.config, 4, 2);
            let settings = method_bundle_settings(&req.config, 4);
            let bundles = method_bundles(&train, None, facts, &settings, 2).expect("bundles");
            assert_eq!(
                bundles.test.scored, train_bundle.patient_ids,
                "the cohort call scores the whole cohort, sorted"
            );
            let outcomes_csv = bundle::parse_csv(
                &train_bundle
                    .files
                    .iter()
                    .find(|f| f.name == "outcomes.csv")
                    .expect("outcomes.csv")
                    .csv,
            )
            .expect("the bundle's own CSV parses");
            let spec = predictions::PredictionSpec::new(facts);
            let cohort_map: std::collections::BTreeMap<String, Option<f64>> =
                train_bundle
                    .patient_ids
                    .iter()
                    .map(|id| (id.clone(), seam_risk(&bundles.test.scored, id)))
                    .collect();
            predictions::fit_recalibration(
                &spec,
                &outcomes_csv,
                &cohort_map,
                "progression",
                Some(238.0),
            )
            .expect("the FULL conversion fits — its one (score, label) pair is usable");
            let fold_of: std::collections::BTreeMap<String, usize> = train_bundle
                .patient_ids
                .iter()
                .zip(&folds)
                .map(|(id, k)| (id.clone(), *k))
                .collect();
            assert_eq!(
                fold_of[&kept_patient], 0,
                "probe 1 predicted the kept patient's fold"
            );
            let other_ids: std::collections::BTreeSet<String> = train_bundle
                .patient_ids
                .iter()
                .filter(|id| fold_of[id.as_str()] != 0)
                .cloned()
                .collect();
            let fold_outcomes = predictions::outcomes_for_patients(&outcomes_csv, &other_ids);
            let other_folds: std::collections::BTreeMap<String, Option<f64>> = cohort_map
                .iter()
                .filter(|(id, _)| other_ids.contains(id.as_str()))
                .map(|(id, r)| (id.clone(), *r))
                .collect();
            let fold_fit = predictions::fit_recalibration(
                &spec,
                &fold_outcomes,
                &other_folds,
                "progression",
                Some(238.0),
            );
            assert!(
                matches!(
                    fold_fit,
                    Err(predictions::CalibrationError::NoUsableTrainingData { .. })
                ),
                "fold 0's training part has no usable pair: {fold_fit:?}"
            );
        }

        // The run: the fallback fires in the per-fold fit, AFTER the cohort
        // call — Converted, the predict surface's own rows with the saved
        // map, and the saved map recorded.
        let (outcome, run_dir, calls) =
            cohort_reuse_with_patients("executor-reuse-fold-c", patients, saved.clone()).await;
        assert_eq!(outcome.state, TxrMethodState::Finished, "{:?}", outcome.reason);
        assert_eq!(outcome.prob_source, Some(TxrProbSource::Converted));
        assert_eq!(
            calls.len(),
            2,
            "the predict-surface call + the cohort call (the fold-level refusal \
             comes AFTER the cohort call, in the per-fold fit)"
        );
        assert_saved_conversion_chances(&run_dir, &calls[0].scored, &saved["progression@238"]);
        assert_eq!(
            predictions::read_conversions(&run_dir, "m-1").expect("recorded"),
            saved,
            "the saved map recorded by the fallback"
        );
    }

    /// Brief 2: the censored/one-class fallback with a saved model that has
    /// NO usable conversion (it kept none) — the same 30-patient
    /// all-censored-before-the-look-ahead and one-class cohorts still
    /// succeed: prob_source `none`, every scored row carries the predict-only
    /// "saved before the app kept one" note, no conversions.json is written,
    /// and the one predict-surface call runs (no cohort call).
    #[tokio::test]
    async fn executor_reuse_falls_back_with_no_saved_map_for_censored_and_one_class_cohorts() {
        let all_censored: Vec<(Option<&str>, Option<&str>)> =
            (0..30).map(|_| (Some("100"), Some("0"))).collect();
        let one_class: Vec<(Option<&str>, Option<&str>)> =
            (0..30).map(|_| (Some("100"), Some("1"))).collect();
        for (name, pfs) in [
            ("executor-reuse-censored-no-map", all_censored),
            ("executor-reuse-one-class-no-map", one_class),
        ] {
            let (outcome, run_dir, calls) = cohort_reuse_with_patients(
                name,
                cohort_patients_with_pfs(&pfs),
                predictions::Conversions::new(),
            )
            .await;
            assert_eq!(
                outcome.state,
                TxrMethodState::Finished,
                "{name}: {:?}",
                outcome.reason
            );
            assert_eq!(outcome.prob_source, Some(TxrProbSource::None), "{name}");
            assert_eq!(outcome.coverage.as_ref().map(|c| c.scored), Some(0), "{name}");
            let rows = recorded_chances(&run_dir);
            assert!(!rows.is_empty(), "{name}");
            let scored: std::collections::BTreeSet<&str> =
                calls[0].scored.iter().map(String::as_str).collect();
            for (id, p, note) in &rows {
                assert!(p.is_empty(), "{name} {id}: no probability");
                if scored.contains(id.as_str()) {
                    assert_eq!(
                        note,
                        "no native probability, and this saved model has no score-to-chance conversion (it was saved before the app kept one)",
                        "{name} {id}: the predict-only note"
                    );
                } else {
                    assert!(!note.is_empty(), "{name} {id}: the skipped reason is kept");
                }
            }
            assert!(
                !run_dir
                    .join("output/m-1")
                    .join(predictions::CONVERSIONS_FILE)
                    .exists(),
                "{name}: nothing was applied, nothing recorded"
            );
            assert_eq!(
                calls.len(),
                1,
                "{name}: the predict-surface call only — no cohort call"
            );
        }
    }

    /// Brief 1: a REAL container failure during the cohort path (the cohort
    /// call itself, the second call) still fails the method — it is not one
    /// of the "cannot fit" conditions, so no fallback happens: the executor
    /// surfaces the typed PREDICTION_INVALID failure (the drive records it as
    /// the method's failure), and no chance column is served.
    #[tokio::test]
    async fn executor_reuse_cohort_call_failure_still_fails_the_method() {
        let _g = rootfs::scoped_data_root(test_data_dir("executor-reuse-cohort-failure"));
        let pool = merged_pool().await;
        let seam = FakeStackRunSeam::new();
        *seam.fail_at.lock().unwrap_or_else(|e| e.into_inner()) = Some((1, 3, false));
        let exec = StackMethodExecutor::with_seam(pool, seam.clone());
        let run_dir = rootfs::data_root();
        let (asset_dir, digest) = fixture_asset(&run_dir);
        make_method_dirs(&run_dir, "m-1");
        let mut req = cohort_reuse_request(&asset_dir, &digest, "ctdna-tf-four-group");
        req.model_ids[0].conversions = saved_logistic_map();
        let prepared = prepare_run(
            &req.input,
            &req.config,
            TxrRunMode::Reuse,
            &req.method_ids,
            &req.model_ids,
        )
        .expect("the full-cohort reuse fixture validates");
        let (train, predict) = reuse_sides_with_a_smaller_predict_file(&prepared);
        let (mut ctx, _cancel) = executor_ctx(
            &run_dir,
            "m-1",
            Some(train),
            Some(predict),
            prepared.predict_patients.clone(),
            false,
            RunTarget::ReuseModel {
                asset: req.model_ids[0].clone(),
            },
        );
        ctx.config = req.config.clone();
        let err = exec
            .execute(ctx)
            .await
            .err()
            .expect("the cohort call failure is surfaced as an Err, never an Ok fallback verdict");
        assert_eq!(err.error_code(), "PREDICTION_INVALID");
        assert!(err.to_string().contains("exit code 3"), "{err}");
        let calls = seam.calls.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert_eq!(calls.len(), 2, "the predict-surface call + the failed cohort call");
        assert!(
            !run_dir.join("output/m-1/chance.csv").exists(),
            "no shown column when the cohort call failed"
        );
    }

    /// A native-probability saved model (landmark-cox-current declares
    /// p_progression_H*) over a small cohort is NEVER refused by the
    /// cross-check: its shown column is its own probability, there is no
    /// conversion to cross-fit, so the data-carrying branch is skipped
    /// entirely and the run finishes Native with the one predict-surface
    /// call (no cohort call).
    #[tokio::test]
    async fn executor_reuse_native_model_with_a_small_cohort_is_not_refused() {
        let _g = rootfs::scoped_data_root(test_data_dir("executor-reuse-native-small"));
        let pool = merged_pool().await;
        let seam = FakeStackRunSeam::new();
        let exec = StackMethodExecutor::with_seam(pool, seam.clone());
        let run_dir = rootfs::data_root();
        let (asset_dir, digest) = fixture_asset(&run_dir);
        make_method_dirs(&run_dir, "m-1");
        let method = "landmark-cox-current";
        let n = bundle::CROSSCHECK_MIN_PATIENTS - 1;
        let req = small_cohort_reuse_request(&asset_dir, &digest, method, n);
        let prepared = prepare_run(
            &req.input,
            &req.config,
            TxrRunMode::Reuse,
            &req.method_ids,
            &req.model_ids,
        )
        .expect("the native small-cohort reuse fixture validates");
        let (train, predict) = reuse_sides_with_a_smaller_predict_file(&prepared);
        let (mut ctx, _cancel) = executor_ctx(
            &run_dir,
            "m-1",
            Some(train),
            Some(predict),
            prepared.predict_patients.clone(),
            false,
            RunTarget::ReuseModel {
                asset: req.model_ids[0].clone(),
            },
        );
        ctx.config = req.config.clone();
        let outcome = exec.execute(ctx).await.expect("verdict");
        assert_eq!(
            outcome.state,
            TxrMethodState::Finished,
            "{:?}",
            outcome.reason
        );
        assert_eq!(outcome.prob_source, Some(TxrProbSource::Native));
        let calls = seam.calls.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            calls.len(),
            1,
            "the one predict-surface call — no cohort call, no cross-check"
        );
        assert_eq!(calls[0].mode, MethodRunMode::ReuseModel);
        drop(calls);
    }

    /// Round 2 (review fix 1), end to end: a data-carrying reuse run with
    /// the Extra inputs switch OFF and a saved model whose method REQUIRES
    /// covariates keeps today's behaviour — the cohort refit's shared
    /// [`method_bundles`] call, made AFTER the predict call has already
    /// written files, is NOT refused `BUNDLE_COVARIATES_OFF`; the run refits
    /// with the run-wide flag (no covariates, no covariates.csv) and
    /// finishes. The train-path refusal of the same method + switch is pinned
    /// by `required_method_with_the_switch_off_is_refused_on_the_train_path`.
    #[tokio::test]
    async fn executor_reuse_with_the_switch_off_and_a_required_method_is_not_refused() {
        use crate::modules::execution_engine::types::TxrMethodFacts;
        use crate::modules::method_catalogue::types::CovariateMode;

        let _g = rootfs::scoped_data_root(test_data_dir("executor-reuse-required-switch-off"));
        let pool = merged_pool().await;
        let seam = FakeStackRunSeam::new();
        let exec = StackMethodExecutor::with_seam(pool, seam.clone());
        let run_dir = rootfs::data_root();
        let (asset_dir, digest) = fixture_asset(&run_dir);
        make_method_dirs(&run_dir, "m-1");
        let method = "ctdna-tf-four-group";
        let mut req = cohort_reuse_request(&asset_dir, &digest, method);
        // The model kept run-shaping facts that REQUIRE covariates; the run's
        // Extra inputs switch stays off (the reuse request's default).
        let mut kept = TxrMethodFacts::from_method(
            crate::modules::method_list::builtin()
                .method(method)
                .expect("facts"),
        );
        kept.covariates = CovariateMode::Required;
        req.model_ids[0].method_facts = Some(kept);
        assert_eq!(
            req.model_ids[0].method_id, method,
            "the asset's method is the one whose facts require covariates"
        );
        assert!(!req.config.covariates, "the run's Extra inputs switch is off");
        let prepared = prepare_run(
            &req.input,
            &req.config,
            TxrRunMode::Reuse,
            &req.method_ids,
            &req.model_ids,
        )
        .expect("the reuse fixture validates");
        let (train, predict) = reuse_sides_with_a_smaller_predict_file(&prepared);
        let (mut ctx, _cancel) = executor_ctx(
            &run_dir,
            "m-1",
            Some(train),
            Some(predict),
            prepared.predict_patients.clone(),
            false,
            RunTarget::ReuseModel {
                asset: req.model_ids[0].clone(),
            },
        );
        ctx.config = req.config.clone();

        let outcome = exec.execute(ctx).await.expect("verdict");
        assert_eq!(
            outcome.state,
            TxrMethodState::Finished,
            "{:?}",
            outcome.reason
        );
        assert!(outcome.reason.is_none(), "no BUNDLE_COVARIATES_OFF in a reuse run");
        assert_eq!(
            outcome.prob_source,
            Some(TxrProbSource::Recalibrated),
            "the cohort refit ran, with the run-wide flag"
        );
        let calls = seam.calls.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(calls.len(), 2, "the predict-surface call + the cohort call");
        assert!(calls.iter().all(|c| c.mode == MethodRunMode::ReuseModel));
        assert_eq!(
            calls[1].params["covariates"],
            serde_json::json!(false),
            "the cohort call carries the run-wide flag, not a refusal"
        );
        drop(calls);
    }

    /// One predict-only reuse of the risk-only fixture model (no patients
    /// table: the run carries no outcomes) whose asset carries `conversions`;
    /// returns the verdict, the run dir and the seam's calls.
    async fn predict_only_reuse(
        name: &str,
        conversions: predictions::Conversions,
    ) -> (MethodOutcome, PathBuf, Vec<SeamCall>, String) {
        predict_only_reuse_for(name, conversions, types::TxrEndpoint::Pfs).await
    }

    /// [`predict_only_reuse`] for a run endpoint (the reuse run's own
    /// outcome; the look-ahead stays the fixture's 238).
    async fn predict_only_reuse_for(
        name: &str,
        conversions: predictions::Conversions,
        endpoint: types::TxrEndpoint,
    ) -> (MethodOutcome, PathBuf, Vec<SeamCall>, String) {
        let _g = rootfs::scoped_data_root(test_data_dir(name));
        let pool = merged_pool().await;
        let seam = FakeStackRunSeam::new();
        let exec = StackMethodExecutor::with_seam(pool, seam.clone());
        // The asset: a /model tree the fixture writes + digests (the verify-
        // before-bind digest of the request).
        let run_dir = rootfs::data_root();
        let (asset_dir, digest) = fixture_asset(&run_dir);
        make_method_dirs(&run_dir, "m-1");
        let mut req = cohort_reuse_request(&asset_dir, &digest, "ctdna-tf-four-group");
        req.input.patients = None;
        req.config.endpoint = endpoint;
        req.model_ids[0].conversions = conversions;
        assert_eq!(req.validate(), Ok(()), "the asset's conversions pass the request rules");
        let prepared = prepare_run(
            &req.input,
            &req.config,
            TxrRunMode::Reuse,
            &req.method_ids,
            &req.model_ids,
        )
        .expect("the reuse fixture validates");
        assert!(prepared.train.is_none(), "predict-only: no outcomes side");
        let (mut ctx, _cancel) = executor_ctx(
            &run_dir,
            "m-1",
            prepared.train,
            prepared.predict,
            prepared.predict_patients,
            false,
            RunTarget::ReuseModel {
                asset: req.model_ids[0].clone(),
            },
        );
        ctx.config = req.config.clone();
        let outcome = exec.execute(ctx).await.expect("verdict");
        let calls = seam.calls.lock().unwrap_or_else(|e| e.into_inner()).clone();
        (outcome, run_dir, calls, digest)
    }

    /// A saved model runs with the facts its training run used, not the
    /// catalogue's current row: here the row has changed since (another task,
    /// another draw rule, another group) and the plan and the call follow
    /// the model's own facts.
    #[tokio::test]
    async fn reuse_uses_stored_facts_after_the_catalogue_row_changed() {
        let _g = rootfs::scoped_data_root(test_data_dir("reuse-stored-facts"));
        let pool = merged_pool().await;
        let seam = FakeStackRunSeam::new();
        let exec = StackMethodExecutor::with_seam(pool, seam.clone());
        let run_dir = rootfs::data_root();
        let (asset_dir, digest) = fixture_asset(&run_dir);
        make_method_dirs(&run_dir, "m-1");
        let method = "ctdna-tf-four-group";
        let row = crate::modules::method_list::builtin().method(method).expect("a catalogue method");
        // The facts the model was trained with differ from today's row.
        let mut trained = types::TxrMethodFacts::from_method(row);
        trained.tasks = vec!["response".to_string()];
        trained.min_draws = row.min_draws + 1;
        trained.group = crate::modules::method_catalogue::types::MethodGroup::DynamicRisk;
        assert_ne!(row.group, trained.group);
        let mut req = cohort_reuse_request(&asset_dir, &digest, method);
        req.input.patients = None;
        req.model_ids[0].method_facts = Some(trained.clone());
        let prepared = prepare_run(
            &req.input,
            &req.config,
            TxrRunMode::Reuse,
            &req.method_ids,
            &req.model_ids,
        )
        .expect("the reuse fixture validates");
        let plan = &prepared.plans[0];
        assert!(!plan.cannot_run, "{:?}", plan.reason);
        assert_eq!(plan.min_draws, trained.min_draws, "the model's draw rule");
        assert_eq!(plan.group, "dynamic-risk", "the model's group");

        let (mut ctx, _cancel) = executor_ctx(
            &run_dir,
            "m-1",
            prepared.train,
            prepared.predict,
            prepared.predict_patients,
            false,
            RunTarget::ReuseModel {
                asset: req.model_ids[0].clone(),
            },
        );
        ctx.config = req.config.clone();
        ctx.min_draws = plan.min_draws;
        let outcome = exec.execute(ctx).await.expect("verdict");
        assert_eq!(
            outcome.task,
            Some(TxrTask::Response),
            "the model's task, not the row's survival task: {:?}",
            outcome.reason
        );
    }

    /// A model saved before the facts were kept runs on the current row only
    /// when the row is the model's version; at another version that model is
    /// refused with a clear sentence and the other models still run.
    #[tokio::test]
    async fn model_without_facts_uses_the_row_only_at_its_own_version() {
        let root = test_data_dir("reuse-facts-version");
        let _ = std::fs::remove_dir_all(&root);
        let _g = rootfs::scoped_data_root(root.clone());
        let pool = merged_pool().await;
        let env = Arc::new(FakeEnv::new(Duration::from_millis(10)));
        let executor = Arc::new(FakeExecutor::new(Duration::ZERO));
        let (host, _) = host_and_other_arch();
        let method = "landmark-cox-current";
        let row = crate::modules::method_list::builtin().method(method).expect("a catalogue method");
        let mut same = saved_model(&root, "m-same", method, &"1a".repeat(32), &"2b".repeat(32), Some(host));
        same.method_facts = None;
        same.method_version = row.version.clone();
        let mut other = saved_model(&root, "m-other", method, &"3c".repeat(32), &"2b".repeat(32), Some(host));
        other.method_facts = None;
        other.method_version = "0.0.1".to_string();
        let summary = start_run(
            pool.clone(),
            Arc::new(RunRuntime::new()),
            env,
            executor,
            owner(),
            reuse_request(vec![same, other]),
        )
        .await
        .expect("create");
        let repo = TxrRepository::new(pool.clone());
        let _ = wait_terminal(&repo, summary.id).await;
        let rows = repo.methods_for_run(summary.id).await.expect("methods");
        let by_id: std::collections::HashMap<_, _> =
            rows.iter().map(|r| (r.method_id.as_str(), r)).collect();
        assert_eq!(by_id["m-same"].state, "finished", "same version: the row's facts");
        let refused = by_id["m-other"];
        assert_eq!(refused.state, "cannot_run");
        assert_eq!(refused.reason_code.as_deref(), Some("NOT_RUNNABLE"));
        assert_eq!(
            refused.reason_detail.as_deref(),
            Some(
                format!(
                    "This saved model was trained with {method} 0.0.1, whose settings this app no \
                     longer has (it has {}); it was saved before models kept their settings",
                    row.version
                )
                .as_str()
            )
        );
    }

    /// The `m-1` reuse column as recorded: `(patient, probability, note)`.
    fn recorded_chances(run_dir: &Path) -> Vec<(String, String, String)> {
        let text = std::fs::read_to_string(run_dir.join("output/m-1/chance.csv")).unwrap();
        let t = bundle::parse_csv(&text).unwrap();
        let ids = t.col("patient_id").unwrap();
        let probs = t.col("probability").unwrap();
        let notes = t.col("note").unwrap();
        (0..ids.len())
            .map(|i| (ids[i].clone(), probs[i].clone(), notes[i].clone()))
            .collect()
    }

    /// A model saved before conversions were kept: no chances, and the note
    /// says why (never an invented number).
    #[tokio::test]
    async fn executor_reuse_predict_only_reports_prob_source_none() {
        let (outcome, run_dir, calls, digest) =
            predict_only_reuse("executor-reuse", predictions::Conversions::new()).await;
        assert_eq!(outcome.state, TxrMethodState::Finished);
        assert_eq!(
            outcome.prob_source,
            Some(TxrProbSource::None),
            "predict-only reuse of a model without a saved conversion has no chances"
        );
        assert_eq!(outcome.coverage.as_ref().map(|c| c.scored), Some(0));
        let rows = recorded_chances(&run_dir);
        assert!(!rows.is_empty());
        for (id, p, note) in &rows {
            assert!(p.is_empty(), "{id}: no probability");
            assert_eq!(
                note,
                "no native probability, and this saved model has no score-to-chance conversion (it was saved before the app kept one)"
            );
        }
        assert!(
            !run_dir.join("output/m-1").join(predictions::CONVERSIONS_FILE).exists(),
            "nothing was applied, nothing recorded"
        );
        // No chance, but the saved model's own results ARE recorded: what the
        // model itself returned for these patients stays visible.
        let native = predictions::read_native_column(&run_dir, "m-1")
            .expect("native.csv recorded for a predict-only reuse");
        assert_eq!(native.rows.len(), rows.len(), "one row per chance row");
        let raw = bundle::parse_csv(
            &std::fs::read_to_string(run_dir.join("output/m-1/predictions.csv")).unwrap(),
        )
        .unwrap();
        let raw_ids = raw.col("patient_id").unwrap();
        let raw_risk = raw.col("risk").unwrap();
        for (i, id) in raw_ids.iter().enumerate() {
            let row = native.rows.iter().find(|n| &n.patient_id == id).expect("every scored patient");
            assert_eq!(row.score, bundle::parse_number(&raw_risk[i]));
            assert!(row.score.is_some(), "{id}: a score although there is no chance");
        }
        assert_eq!(calls.len(), 1, "one reuse call");
        assert_eq!(calls[0].mode, MethodRunMode::ReuseModel);
        assert_eq!(
            calls[0].mount.as_ref().map(|(_, d)| d.as_str()),
            Some(digest.as_str())
        );
    }

    /// The package's `predict()`: a predict-only reuse applies the saved
    /// model's training conversion for the run's (outcome, horizon) —
    /// `converted`, every scored patient's chance = map(risk), the applied
    /// map recorded beside the column — with no extra call.
    #[tokio::test]
    async fn executor_reuse_predict_only_applies_the_saved_conversion() {
        let saved = saved_logistic_map();
        let (outcome, run_dir, calls, _) =
            predict_only_reuse("executor-reuse-saved", saved.clone()).await;
        assert_eq!(outcome.state, TxrMethodState::Finished, "{:?}", outcome.reason);
        assert_eq!(outcome.prob_source, Some(TxrProbSource::Converted));
        let cov = outcome.coverage.expect("coverage");
        assert_eq!(cov.scored, cov.eligible, "every scored patient has a chance");
        assert!(cov.scored > 0);
        let raw = std::fs::read_to_string(run_dir.join("output/m-1/predictions.csv")).unwrap();
        let raw = bundle::parse_csv(&raw).unwrap();
        let risk_of: std::collections::BTreeMap<&str, &str> = raw
            .col("patient_id")
            .unwrap()
            .iter()
            .map(String::as_str)
            .zip(raw.col("risk").unwrap().iter().map(String::as_str))
            .collect();
        let c = &saved["progression@238"];
        for (id, p, note) in recorded_chances(&run_dir) {
            let want = c.apply(bundle::parse_number(risk_of[id.as_str()])).unwrap();
            assert_eq!(p, format!("{want:.6}"), "{id}: the saved map of its risk");
            assert!(note.is_empty());
        }
        assert_eq!(
            predictions::read_conversions(&run_dir, "m-1"),
            Ok(saved),
            "the applied map is recorded beside the column"
        );
        assert_eq!(calls.len(), 1, "no extra call: the map is the saved one");
    }

    /// A saved conversion for another outcome/day is never applied: no
    /// chances, and the note names both.
    #[tokio::test]
    async fn executor_reuse_predict_only_names_a_mismatched_conversion() {
        let other = predictions::Conversions::from([(
            "death@365".to_string(),
            saved_logistic_map()["progression@238"].clone(),
        )]);
        let (outcome, run_dir, _, _) = predict_only_reuse("executor-reuse-other", other).await;
        assert_eq!(outcome.state, TxrMethodState::Finished);
        assert_eq!(outcome.prob_source, Some(TxrProbSource::None));
        for (id, p, note) in recorded_chances(&run_dir) {
            assert!(p.is_empty(), "{id}");
            assert_eq!(
                note,
                "no native probability, and this saved model's score-to-chance conversion is for death at 365 days, not progression at 238 days"
            );
        }
    }

    /// A saved model carries one map per need its training covered: a reuse
    /// for ANOTHER covered outcome (death, while the model was shown for
    /// progression) applies that outcome's own training map.
    #[tokio::test]
    async fn executor_reuse_predict_only_applies_another_covered_outcome() {
        let progression = saved_logistic_map()["progression@238"].clone();
        let death = predictions::Conversion {
            a: 0.3,
            b: 0.6,
            mu: 0.5,
            sd: 0.2,
            ..progression.clone()
        };
        let map = predictions::Conversions::from([
            ("progression@238".to_string(), progression),
            ("death@238".to_string(), death.clone()),
        ]);
        let (outcome, run_dir, calls, _) =
            predict_only_reuse_for("executor-reuse-death", map, types::TxrEndpoint::Os).await;
        assert_eq!(outcome.state, TxrMethodState::Finished, "{:?}", outcome.reason);
        assert_eq!(outcome.task, Some(TxrTask::Os));
        assert_eq!(outcome.prob_source, Some(TxrProbSource::Converted));
        let raw = std::fs::read_to_string(run_dir.join("output/m-1/predictions.csv")).unwrap();
        let raw = bundle::parse_csv(&raw).unwrap();
        let risk_of: std::collections::BTreeMap<&str, &str> = raw
            .col("patient_id")
            .unwrap()
            .iter()
            .map(String::as_str)
            .zip(raw.col("risk").unwrap().iter().map(String::as_str))
            .collect();
        let rows = recorded_chances(&run_dir);
        assert!(!rows.is_empty());
        for (id, p, _) in rows {
            let want = death.apply(bundle::parse_number(risk_of[id.as_str()])).unwrap();
            assert_eq!(p, format!("{want:.6}"), "{id}: the death map, not the progression one");
        }
        assert_eq!(
            predictions::read_conversions(&run_dir, "m-1").expect("recorded"),
            predictions::Conversions::from([("death@238".to_string(), death)]),
            "the reuse run records the one map it applied"
        );
        assert_eq!(calls.len(), 1);
    }

    #[tokio::test]
    async fn executor_timeout_and_exit_failures_are_typed() {
        let _g = rootfs::scoped_data_root(test_data_dir("executor-timeout"));
        let pool = merged_pool().await;

        // The timeout arm: JOB_TIMEOUT, BEFORE any output is read.
        let seam = FakeStackRunSeam::new();
        *seam.fail.lock().unwrap_or_else(|e| e.into_inner()) = Some((0, true));
        let exec = StackMethodExecutor::with_seam(pool.clone(), seam.clone());
        let prepared = executor_prepared("ctdna-tf-four-group").await;
        let run_dir = rootfs::data_root();
        make_method_dirs(&run_dir, "ctdna-tf-four-group");
        let (ctx, _cancel) = executor_ctx(
            &run_dir,
            "ctdna-tf-four-group",
            prepared.train,
            None,
            None,
            true,
            RunTarget::TrainMethod,
        );
        let outcome = exec.execute(ctx).await.expect("verdict");
        assert_eq!(outcome.state, TxrMethodState::Failed);
        assert_eq!(
            outcome.reason.as_ref().map(|r| r.code.as_str()),
            Some("JOB_TIMEOUT")
        );
        let calls = seam.calls.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(calls.len(), 1, "the fit call times out — nothing after");
        drop(calls);

        // The non-zero exit arm: PREDICTION_INVALID + the stderr tail.
        let seam2 = FakeStackRunSeam::new();
        *seam2.fail.lock().unwrap_or_else(|e| e.into_inner()) = Some((3, false));
        let exec2 = StackMethodExecutor::with_seam(pool, seam2);
        let prepared2 = executor_prepared("ctdna-tf-four-group").await;
        let run_dir2 = rootfs::data_root();
        make_method_dirs(&run_dir2, "ctdna-tf-four-group");
        let (ctx2, _cancel2) = executor_ctx(
            &run_dir2,
            "ctdna-tf-four-group",
            prepared2.train,
            None,
            None,
            true,
            RunTarget::TrainMethod,
        );
        let outcome2 = exec2.execute(ctx2).await.expect("verdict");
        assert_eq!(outcome2.state, TxrMethodState::Failed);
        let reason = outcome2.reason.expect("reason");
        assert_eq!(reason.code, "PREDICTION_INVALID");
        assert!(reason.detail.contains("exit code 3"), "{}", reason.detail);
        assert!(
            reason.detail.contains("fixture boom"),
            "stderr tail in the detail"
        );
    }

    #[tokio::test]
    async fn executor_bundle_refusal_is_typed_before_any_call() {
        let _g = rootfs::scoped_data_root(test_data_dir("executor-refusal"));
        let pool = merged_pool().await;
        let seam = FakeStackRunSeam::new();
        let exec = StackMethodExecutor::with_seam(pool, seam.clone());
        // A marker-count mismatch: a single-marker method over the two-marker
        // cohort (the fixture's one LOINC + the method's single rule expects
        // exactly one) → BUNDLE_MARKER_COUNT_UNMET before any sandbox call.
        let prepared = executor_prepared("landmark-cox-current").await;
        let run_dir = rootfs::data_root();
        make_method_dirs(&run_dir, "landmark-cox-current");

        // Force the mismatch: the cohort carries ONE main marker, so pick a
        // method whose selection rule cannot be met — the fixture's marker is
        // a single LOINC id, and `marker kind single` + a required list it
        // does not match still yields the count refusal.
        let (ctx, _cancel) = executor_ctx(
            &run_dir,
            "ca125-auc-cutoff",
            prepared.train,
            None,
            None,
            false,
            RunTarget::TrainMethod,
        );
        let outcome = exec.execute(ctx).await.expect("verdict");
        assert_eq!(outcome.state, TxrMethodState::Failed);
        assert_eq!(
            outcome.reason.as_ref().map(|r| r.code.as_str()),
            Some("BUNDLE_MARKER_COUNT_UNMET")
        );
        let calls = seam.calls.lock().unwrap_or_else(|e| e.into_inner());
        assert!(
            calls.is_empty(),
            "a bundle refusal never reaches the sandbox"
        );
        drop(calls);
    }

    #[tokio::test]
    async fn run_input_record_round_trips_and_rerun_clones_it() {
        let _g = rootfs::scoped_data_root(test_data_dir("rerun"));
        let pool = merged_pool().await;
        let runtime = Arc::new(RunRuntime::new());
        let env = Arc::new(FakeEnv::new(Duration::from_millis(10)));
        let executor = Arc::new(FakeExecutor::new(Duration::ZERO));
        let req = cohort_run_request(&["ctdna-tf-four-group"], 2, false);
        let first = start_run(
            pool.clone(),
            runtime.clone(),
            env.clone(),
            executor.clone(),
            owner(),
            req.clone(),
        )
        .await
        .expect("create");
        let repo = TxrRepository::new(pool.clone());
        let _ = wait_terminal(&repo, first.id).await;

        // The record file exists + round-trips the request (the validator
        // accepted the SAME tables — the clone never re-parses CSVs).
        let record_path = Path::new(&first.dir).join("input").join("run-input.json");
        let bytes = std::fs::read(&record_path).expect("run-input.json written");
        let record: types::RunInputRecord = serde_json::from_slice(&bytes).expect("record parses");
        assert_eq!(record.mode, TxrRunMode::Train);
        assert_eq!(record.method_ids, vec!["ctdna-tf-four-group".to_string()]);
        assert!(record.rerun_of.is_none());
        assert_eq!(record.config.decision_day, 56.0);
        assert_eq!(
            record.input.patients.as_ref().map(|p| p.rows.len()),
            Some(30)
        );

        // rerun_run: a NEW run whose record carries the source link.
        let second = rerun_run(pool.clone(), runtime, env, executor, owner(), first.id)
            .await
            .expect("rerun");
        assert_ne!(second.id, first.id);
        let second_record: types::RunInputRecord = serde_json::from_slice(
            &std::fs::read(Path::new(&second.dir).join("input").join("run-input.json"))
                .expect("second record"),
        )
        .expect("parses");
        assert_eq!(second_record.rerun_of, Some(first.id));
        assert_eq!(second_record.method_ids, req.method_ids);

        // prune: not-found is fine; a real dir goes away.
        prune_run_dir(Path::new("/no/such/run-dir")).expect("missing dir is success");
        let _ = wait_terminal(&repo, second.id).await;
        prune_run_dir(Path::new(&second.dir)).expect("prune removes the tree");
        assert!(!Path::new(&second.dir).exists());
        prune_run_dir(Path::new(&second.dir)).expect("idempotent");
    }

    #[tokio::test]
    async fn estimate_facts_are_stored_on_the_run_row() {
        let _g = rootfs::scoped_data_root(test_data_dir("estimate"));
        let pool = merged_pool().await;
        let runtime = Arc::new(RunRuntime::new());
        let env = Arc::new(FakeEnv::new(Duration::from_millis(10)));
        let executor = Arc::new(FakeExecutor::new(Duration::ZERO));
        let req = cohort_run_request(&["ctdna-tf-four-group"], 2, false);
        let summary = start_run(pool.clone(), runtime, env, executor, owner(), req)
            .await
            .expect("create");
        let repo = TxrRepository::new(pool.clone());
        let row = repo.get_run(summary.id).await.expect("get").expect("row");
        let estimate = row.estimate().expect("estimate parses").expect("stored");
        assert!(
            estimate.total_seconds > 0.0,
            "the FIFO of the catalogue estimate"
        );
        assert!(estimate.schedule_seconds > 0.0);
        let _ = wait_terminal(&repo, summary.id).await;
    }

    #[tokio::test]
    async fn drive_uses_the_real_executor_with_the_sink_drainer() {
        let _g = rootfs::scoped_data_root(test_data_dir("drive-executor"));
        let pool = merged_pool().await;
        let runtime = Arc::new(RunRuntime::new());
        let env = Arc::new(FakeEnv::new(Duration::from_millis(10)));
        let seam = FakeStackRunSeam::new();
        let exec = StackMethodExecutor::with_seam(pool.clone(), seam.clone());
        let req = cohort_run_request(&["ctdna-tf-four-group"], 2, true);
        let summary = start_run(
            pool.clone(),
            runtime.clone(),
            env,
            Arc::new(exec),
            owner(),
            req,
        )
        .await
        .expect("create");
        let repo = TxrRepository::new(pool.clone());
        let row = wait_terminal(&repo, summary.id).await;
        assert_eq!(row.status().expect("parses"), TxrRunStatus::Finished);

        let methods = repo.methods_for_run(summary.id).await.expect("methods");
        assert_eq!(methods.len(), 1);
        let m = &methods[0];
        assert_eq!(m.state, "finished", "{}", m.method_id);
        assert_eq!(m.prob_source.as_deref(), Some("recalibrated"));
        assert_eq!(m.coverage_scored, Some(30));
        assert!(m.model_out_digest.as_deref().is_some_and(|d| d.len() == 64));
        assert_eq!(m.trained_on_patients, Some(30));
        assert!(m.exit_code == Some(0), "{m:?}");

        // The drainer moved the seam's log line + milestone into the log rows
        // and the phase patch (the frames the sink carried to the drive).
        let (logs, _, _) = repo
            .logs_page(summary.id, Some("ctdna-tf-four-group"), 0, 100)
            .await
            .expect("logs");
        assert!(
            logs.iter()
                .any(|l| l.stream == "stdout" && l.content.contains("fixture says hi")),
            "the sandbox log line landed in txr_run_logs"
        );
        let m2 = repo
            .get_method(summary.id, &m.method_id)
            .await
            .expect("get")
            .expect("row");
        assert_eq!(
            m2.phase.as_deref(),
            Some("predict"),
            "the milestone patched the phase"
        );
    }

    #[tokio::test]
    async fn crossfit_fod_model_dirs_never_overwrite_the_produced_tree() {
        let _g = rootfs::scoped_data_root(test_data_dir("executor-crossfit-dirs"));
        let pool = merged_pool().await;
        let seam = FakeStackRunSeam::new();
        let exec = StackMethodExecutor::with_seam(pool, seam.clone());
        let prepared = executor_prepared("cox-cutpoint-risk").await;
        let run_dir = rootfs::data_root();
        let (_, outputs, models) = make_method_dirs(&run_dir, "cox-cutpoint-risk");
        let (ctx, _cancel) = executor_ctx(
            &run_dir,
            "cox-cutpoint-risk",
            prepared.train,
            None,
            None,
            false,
            RunTarget::TrainMethod,
        );
        let outcome = exec.execute(ctx).await.expect("verdict");
        assert_eq!(outcome.state, TxrMethodState::Finished);
        assert!(
            models.join("model.rds").exists(),
            "the MAIN fit's tree stays"
        );
        for k in 0..predictions::CROSS_FIT_FOLDS {
            let fold_dir = outputs.join(".crossfit").join(k.to_string());
            assert!(
                fold_dir.join("model.rds").exists(),
                "fold {k} has its own tree"
            );
        }
        let calls = seam.calls.lock().unwrap_or_else(|e| e.into_inner());
        assert!(
            calls.len() >= 3 * 2,
            "fit + 3×(fit + predict) for a fitted method"
        );
        drop(calls);
    }

    // ── ITEM-10: the control surface (PROV-EE-6) + the 409 guards ──────────

    /// A run row + method rows inserted DIRECTLY (no drive registered — the
    /// DB-fallback path's precondition).
    async fn seed_live_run(
        pool: &SqlitePool,
        states: &[(&str, TxrMethodState)],
        status: TxrRunStatus,
    ) -> uuid::Uuid {
        let repo = TxrRepository::new(pool.clone());
        let id = uuid::Uuid::new_v4();
        let dir = run_dir_root().join(run_dir_name(Utc::now(), id));
        repo.insert_run(&NewRun {
            id,
            created_at: None,
            status,
            mode: TxrRunMode::Train,
            config: RunConfig::default(),
            input_summary: TxrRunInputSummary {
                patients: Some(4),
                predict_patients: None,
                markers: 2,
                events: Some(1),
                file_names: TxrRunFileNames {
                    patients: Some("patients.csv".to_string()),
                    measurements: "measurements.csv".to_string(),
                    predict_measurements: None,
                },
            },
            model_ids: Vec::new(),
            method_count: states.len() as u32,
            counts: TxrRunCounts {
                finished: 0,
                failed: 0,
                stopped: 0,
                skipped: 0,
                cannot_run: 0,
                running: 0,
                downloading: 0,
                waiting: 0,
            },
            dir: dir.display().to_string(),
            memory_total_bytes: None,
            cpus: Some(4),
            seed: 1,
            estimate: None,
            method_list_sequence: None,
        })
        .await
        .expect("run inserts");
        for (mid, state) in states {
            repo.insert_method(&NewMethod {
                id: uuid::Uuid::new_v4(),
                run_id: id,
                method_id: mid.to_string(),
                label: mid.to_string(),
                version: "2.0.1".to_string(),
                group: "dynamic_risk".to_string(),
                state: *state,
                bytes_total: Some(0),
            })
            .await
            .expect("method inserts");
        }
        id
    }

    #[tokio::test]
    async fn create_and_rerun_are_refused_while_an_active_run_exists() {
        let _g = rootfs::scoped_data_root(test_data_dir("active-409"));
        let pool = merged_pool().await;
        let runtime = Arc::new(RunRuntime::new());
        let env = Arc::new(FakeEnv::new(Duration::from_millis(50)));
        let executor = Arc::new(FakeExecutor::new(Duration::from_millis(50)));
        let req = cohort_run_request(&["ctdna-tf-four-group"], 2, false);
        let first = start_run(
            pool.clone(),
            runtime.clone(),
            env.clone(),
            executor.clone(),
            owner(),
            req.clone(),
        )
        .await
        .expect("create");

        let second = start_run(
            pool.clone(),
            runtime.clone(),
            env.clone(),
            executor.clone(),
            owner(),
            req,
        )
        .await;
        let err = second.expect_err("a second create while one is active");
        assert_eq!(err.error_code(), "RUN_ALREADY_ACTIVE");
        assert_eq!(err.status_code(), 409);

        // The rerun path inherits the guard (rerunning a STILL-ACTIVE run
        // would spawn a second fleet).
        let rerun = rerun_run(
            pool.clone(),
            runtime.clone(),
            env.clone(),
            executor.clone(),
            owner(),
            first.id,
        )
        .await;
        let err = rerun.expect_err("rerun of an active run");
        assert_eq!(err.error_code(), "RUN_ALREADY_ACTIVE");

        // After the run turns terminal the same rerun succeeds.
        let repo = TxrRepository::new(pool.clone());
        let _ = wait_terminal(&repo, first.id).await;
        let rerun = rerun_run(pool, runtime, env, executor, owner(), first.id)
            .await
            .expect("rerun of a terminal run");
        let _ = wait_terminal(&repo, rerun.id).await;
    }

    #[tokio::test]
    async fn stop_all_db_path_marks_methods_and_finalizes_stopped() {
        let pool = merged_pool().await;
        let runtime = Arc::new(RunRuntime::new());
        let run_id = seed_live_run(
            &pool,
            &[
                ("m-running", TxrMethodState::Running),
                ("m-waiting", TxrMethodState::Waiting),
                ("m-downloading", TxrMethodState::Downloading),
            ],
            TxrRunStatus::Running,
        )
        .await;

        stop_run(pool.clone(), runtime.clone(), run_id)
            .await
            .expect("stop all");

        let repo = TxrRepository::new(pool.clone());
        let row = repo.get_run(run_id).await.expect("get").expect("row");
        assert_eq!(row.status().expect("parses"), TxrRunStatus::Stopped);
        let methods = repo.methods_for_run(run_id).await.expect("methods");
        let by_id: std::collections::HashMap<_, _> = methods
            .into_iter()
            .map(|m| (m.method_id.clone(), m))
            .collect();
        assert_eq!(by_id["m-running"].state, "stopped");
        assert_eq!(
            by_id["m-running"].reason_code.as_deref(),
            Some("ABORTED"),
            "running → stopped + ABORTED (PROV-EE-6)"
        );
        assert_eq!(by_id["m-waiting"].state, "skipped");
        assert_eq!(by_id["m-downloading"].state, "skipped");
        let (logs, _, _) = repo.logs_page(run_id, None, 0, 10).await.expect("logs");
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].content, "stopped by the user");

        // Idempotent stop of the stopped run.
        stop_run(pool.clone(), runtime.clone(), run_id)
            .await
            .expect("stop again is a no-op success");
        // Stop of a FINISHED run is 409 RUN_NOT_ACTIVE.
        repo.finish_run(
            run_id,
            TxrRunStatus::Finished,
            1,
            &repo.method_counts(run_id).await.expect("counts"),
            false,
            None,
        )
        .await
        .expect("finish");
        let err = stop_run(pool, runtime, run_id).await.expect_err("terminal stop");
        assert_eq!(err.error_code(), "RUN_NOT_ACTIVE");
        assert_eq!(err.status_code(), 409);
    }

    #[tokio::test]
    async fn stop_skip_method_db_paths_and_their_refusals() {
        let pool = merged_pool().await;
        let runtime = Arc::new(RunRuntime::new());
        let run_id = seed_live_run(
            &pool,
            &[
                ("m-running", TxrMethodState::Running),
                ("m-waiting", TxrMethodState::Waiting),
                ("m-done", TxrMethodState::Finished),
            ],
            TxrRunStatus::Running,
        )
        .await;
        let repo = TxrRepository::new(pool.clone());

        // Skip of a waiting method → skipped; skip of a RUNNING method is
        // refused (it must be stopped first).
        skip_method(pool.clone(), run_id, "m-waiting")
            .await
            .expect("skip waiting");
        let m = repo
            .get_method(run_id, "m-waiting")
            .await
            .expect("get")
            .expect("row");
        assert_eq!(m.state, "skipped");
        let err = skip_method(pool.clone(), run_id, "m-running")
            .await
            .expect_err("skip running");
        assert_eq!(err.error_code(), "METHOD_NOT_SKIPPABLE");
        assert_eq!(err.status_code(), 409);
        let err = skip_method(pool.clone(), run_id, "m-done")
            .await
            .expect_err("skip finished");
        assert_eq!(err.error_code(), "METHOD_NOT_SKIPPABLE");

        // Stop of the running method → stopped + ABORTED; stop of a finished
        // method is refused.
        stop_method(pool.clone(), run_id, "m-running")
            .await
            .expect("stop running");
        let m = repo
            .get_method(run_id, "m-running")
            .await
            .expect("get")
            .expect("row");
        assert_eq!(m.state, "stopped");
        assert_eq!(m.reason_code.as_deref(), Some("ABORTED"));
        let err = stop_method(pool.clone(), run_id, "m-done")
            .await
            .expect_err("stop finished");
        assert_eq!(err.error_code(), "METHOD_NOT_ACTIVE");

        // Unknown method / run answers 404.
        let err = stop_method(pool.clone(), run_id, "nope")
            .await
            .expect_err("unknown method");
        assert_eq!(err.error_code(), "METHOD_NOT_FOUND");
        assert_eq!(err.status_code(), 404);
        let err = skip_method(pool.clone(), uuid::Uuid::new_v4(), "m-running")
            .await
            .expect_err("unknown run");
        assert_eq!(err.error_code(), "RUN_NOT_FOUND");
    }

    #[tokio::test]
    async fn at_a_time_is_gated_and_updates_the_persisted_config() {
        let pool = merged_pool().await;
        let runtime = Arc::new(RunRuntime::new());
        let run_id = seed_live_run(&pool, &[("m-waiting", TxrMethodState::Waiting)], TxrRunStatus::Running)
            .await;

        let err = set_at_a_time_run(pool.clone(), run_id, 0)
            .await
            .expect_err("below the floor");
        assert_eq!(err.error_code(), "INVALID_AT_A_TIME");
        assert_eq!(err.status_code(), 400);

        let summary = set_at_a_time_run(pool.clone(), run_id, 5)
            .await
            .expect("lane change");
        assert_eq!(summary.config.at_a_time, 5);
        let m = TxrRepository::new(pool.clone())
            .get_run(run_id)
            .await
            .expect("get")
            .expect("row");
        assert_eq!(
            TxrRepository::new(pool.clone())
                .get_run_summary(run_id)
                .await
                .expect("summary")
                .expect("row")
                .config
                .at_a_time,
            5,
            "the persisted config serves the change"
        );

        // A terminal run is 409 RUN_NOT_ACTIVE.
        TxrRepository::new(pool.clone())
            .finish_run(
                run_id,
                TxrRunStatus::Finished,
                1,
                &TxrRepository::new(pool.clone())
                    .method_counts(run_id)
                    .await
                    .expect("counts"),
                false,
                None,
            )
            .await
            .expect("finish");
        let err = set_at_a_time_run(pool, run_id, 3)
            .await
            .expect_err("terminal lane change");
        assert_eq!(err.error_code(), "RUN_NOT_ACTIVE");
    }

    // ── one method list per run ──────────────────────────────────────────

    /// The built-in list as another list: `sequence`, every image entry
    /// published for this computer's chip type (so a plan finds one on any
    /// host), and a base record per language so the base comes from the
    /// list too. Not `current()`: the tests below prove the run reads the
    /// list it was given.
    fn list_for_host(sequence: u64) -> Arc<MethodList> {
        let host = envmanifest::EnvArch::host().expect("a supported host");
        let mut list = crate::modules::method_list::builtin().clone();
        list.sequence = sequence;
        list.sha256 = format!("{sequence:064x}");
        list.images.envs.retain(|e| e.arch == envmanifest::EnvArch::Amd64);
        let mut bases = Vec::new();
        for e in &mut list.images.envs {
            e.arch = host;
            let base_id = e.language.base_id();
            if !bases.iter().any(|b: &envmanifest::BaseArtifact| b.base_id == base_id) {
                let file = format!("{}{sequence:063x}", if base_id == "base-r" { "a" } else { "b" });
                bases.push(envmanifest::BaseArtifact {
                    base_id: base_id.to_string(),
                    arch: host,
                    oci_ref: TXR_BASE_REGISTRY_PREFIX.to_string(),
                    tag: format!("{base_id}-2.0-{}-{}", host.as_str(), &file[..12]),
                    digest: format!("sha256:{}", "e".repeat(64)),
                    squashfs_sha256: file,
                    size_bytes: 1,
                    source_ref: e.base_ref.clone(),
                    source_digest: e.base_digest.clone(),
                    contract: "2.0".to_string(),
                });
            }
        }
        list.images.bases = Some(bases);
        Arc::new(list)
    }

    #[test]
    fn plan_building_reads_the_run_snapshot_not_current() {
        let list = list_for_host(4242);
        let entry = list
            .env_for("landmark-cox-current")
            .expect("the run's list has the method for this computer")
            .clone();
        // The 30-patient cohort fixture (a ≥10 ranking-patient learn file —
        // the run's plan is a valid ranking, so the no-list method is
        // classified runnable; the 6-patient run_request fixture would refuse
        // it under the ranking rule).
        let req = cohort_run_request(&["landmark-cox-current"], 1, false);
        let prepared = prepare_run_with(
            &list,
            &req.input,
            &req.config,
            req.mode,
            &req.method_ids,
            &[],
        )
        .expect("prepares");
        let plan = &prepared.plans[0];
        assert!(!plan.cannot_run, "{:?}", plan.reason);
        let env = plan.env.as_ref().expect("an environment from the run's list");
        assert_eq!(env.source, super::super::envimage::PlanEnvSource::List { sequence: 4242 });
        assert_eq!(env.layer.digest, entry.layer_sha256);
        assert_eq!(env.layer.tag.as_deref(), Some(entry.tag.as_str()));
        // The current list is another one (the built-in, sequence 0): the
        // plan is not built from it.
        assert_ne!(crate::modules::method_list::current().sequence, 4242);
    }

    #[test]
    fn base_and_layer_from_same_snapshot() {
        let list = list_for_host(77);
        let req = cohort_run_request(&["landmark-cox-current"], 1, false);
        let prepared =
            prepare_run_with(&list, &req.input, &req.config, req.mode, &req.method_ids, &[])
                .expect("prepares");
        let env = prepared.plans[0].env.as_ref().expect("planned");
        let entry = list.env_for("landmark-cox-current").expect("entry");
        let base = list.base_artifact_for(entry).expect("the list's base record");
        assert_eq!(env.base.digest, base.squashfs_sha256, "the base file of the same list");
        assert_eq!(env.base.tag.as_deref(), Some(base.tag.as_str()));
        assert_eq!(env.layer.digest, entry.layer_sha256, "the layer of the same list");
        assert_eq!(env.image.base_tag.as_deref(), Some(base.tag.as_str()));
    }

    #[test]
    fn reuse_keeps_recorded_digests_under_a_newer_list() {
        // The model was trained in files X (layer) and Y (base); a newer list
        // names other files for the method. The plan binds X and Y, by file
        // address, never the newer list's entry.
        let list = list_for_host(900);
        let (host, _) = host_and_other_arch();
        let recorded_layer = "d".repeat(64);
        let recorded_base = "c".repeat(64);
        let entry = list.env_for("landmark-cox-current").expect("the newer list names the method");
        assert_ne!(entry.layer_sha256, recorded_layer);
        let mut env = TxrMethodEnv::digests(recorded_base.clone(), recorded_layer.clone());
        env.arch = Some(host.to_string());
        let asset = crate::modules::execution_engine::types::TxrModelAsset {
            model_id: "model-old".to_string(),
            host_dir: test_data_dir("reuse-recorded-no-tree").display().to_string(),
            tree_sha256: "bb".repeat(32),
            method_id: "landmark-cox-current".to_string(),
            method_version: list.method("landmark-cox-current").unwrap().version.clone(),
            env,
            contract: "2.0".to_string(),
            conversions: Default::default(),
            method_facts: None,
            decision_day: None,
            features: Vec::new(),
        };
        let req = CreateRunRequest {
            mode: TxrRunMode::Reuse,
            input: TxrRunInput {
                patients: None,
                measurements: measurements_table(),
                predict_measurements: None,
                joins: Vec::new(),
                mapping: Vec::new(),
                keep_copies: false,
            },
            config: RunConfig::default(),
            method_ids: Vec::new(),
            model_ids: vec![asset],
            method_list_sequence: None,
        };
        let prepared = prepare_run_with(
            &list,
            &req.input,
            &req.config,
            req.mode,
            &req.method_ids,
            &req.model_ids,
        )
        .expect("prepares");
        let plan_env = prepared.plans[0].env.as_ref().expect("planned in its recorded files");
        assert_eq!(plan_env.layer.digest, recorded_layer);
        assert_eq!(
            plan_env.layer.oci_ref,
            format!("{}@sha256:{recorded_layer}", crate::modules::sandbox::stack::TXR_LAYER_REGISTRY_PREFIX),
            "the recorded file, fetched by its own address"
        );
        assert_eq!(plan_env.base.digest, recorded_base);
        assert_eq!(
            plan_env.source,
            super::super::envimage::PlanEnvSource::SavedModel {
                model_id: "model-old".to_string()
            }
        );
    }

    /// TO CONFIRM (the user has not decided): a method RETIRED by a newer
    /// list (`runnable: false`, its row kept) still runs its existing SAVED
    /// models; only new training is refused. Pinned so a change is deliberate.
    #[test]
    fn a_retired_method_keeps_its_saved_models_and_refuses_training() {
        let mut list = (*list_for_host(500)).clone();
        let method = "landmark-cox-current";
        for m in &mut list.catalogue.methods {
            if m.id == method {
                m.runnable = false;
            }
        }
        // Training: the eligibility verdict refuses it.
        let req = run_request(&[method], 1, false);
        let prepared =
            prepare_run_with(&list, &req.input, &req.config, req.mode, &req.method_ids, &[])
                .expect("prepares");
        assert!(prepared.plans[0].cannot_run, "a retired method is not trained");
        // A saved model of it (a real, verified tree) is planned in its own image.
        let dir = test_data_dir("retired-method-saved-model");
        let _ = std::fs::remove_dir_all(&dir);
        let (asset_dir, digest) = fixture_asset(&dir);
        let (host, _) = host_and_other_arch();
        let mut env = TxrMethodEnv::digests("c".repeat(64), "d".repeat(64));
        env.arch = Some(host.to_string());
        let asset = crate::modules::execution_engine::types::TxrModelAsset {
            model_id: "model-of-a-retired-method".to_string(),
            host_dir: asset_dir.display().to_string(),
            tree_sha256: digest,
            method_id: method.to_string(),
            method_version: list.method(method).unwrap().version.clone(),
            env,
            contract: "2.0".to_string(),
            conversions: Default::default(),
            method_facts: None,
            decision_day: None,
            features: Vec::new(),
        };
        let reuse = CreateRunRequest {
            mode: TxrRunMode::Reuse,
            input: TxrRunInput {
                patients: None,
                measurements: measurements_table(),
                predict_measurements: None,
                joins: Vec::new(),
                mapping: Vec::new(),
                keep_copies: false,
            },
            config: RunConfig::default(),
            method_ids: Vec::new(),
            model_ids: vec![asset],
            method_list_sequence: None,
        };
        let prepared = prepare_run_with(
            &list,
            &reuse.input,
            &reuse.config,
            reuse.mode,
            &reuse.method_ids,
            &reuse.model_ids,
        )
        .expect("prepares");
        let plan = &prepared.plans[0];
        assert!(!plan.cannot_run, "the saved model still runs: {:?}", plan.reason);
        assert!(plan.env.is_some());
    }

    #[test]
    fn stale_sequence_is_409_method_list_changed() {
        let list = list_for_host(12);
        let mut req = run_request(&["landmark-cox-current"], 1, false);
        req.method_list_sequence = Some(11);
        let err = check_method_list_sequence(&req, &list).expect_err("another list");
        assert_eq!(err.error_code(), "METHOD_LIST_CHANGED");
        assert_eq!(err.status_code(), 409);
        req.method_list_sequence = Some(12);
        check_method_list_sequence(&req, &list).expect("the same list");
        req.method_list_sequence = None;
        check_method_list_sequence(&req, &list).expect("no sequence sent: no check");
    }

    #[tokio::test]
    async fn stale_sequence_refuses_the_run_before_any_row() {
        let _g = rootfs::scoped_data_root(test_data_dir("stale-list"));
        let pool = merged_pool().await;
        let mut req = run_request(&["landmark-cox-current"], 1, false);
        req.method_list_sequence = Some(3);
        let err = start_run_inner(
            pool.clone(),
            Arc::new(RunRuntime::new()),
            Arc::new(FakeEnv::new(Duration::from_millis(10))),
            Arc::new(FakeExecutor::new(Duration::ZERO)),
            owner(),
            req,
            None,
            list_for_host(4),
        )
        .await
        .expect_err("a screen of list #3, a run on list #4");
        assert_eq!(err.error_code(), "METHOD_LIST_CHANGED");
        let (rows, total) = TxrRepository::new(pool).list_runs(10, 0).await.expect("runs");
        assert!(rows.is_empty() && total == 0, "no run row was made");
    }

    /// An executor that records the list each method's context carried, then waits until
    /// the gate opens (so the test can swap the list while the run is going). The gate is a
    /// watch flag: once opened it stays open for every later method.
    struct GatedListRecorder {
        seen: Arc<Mutex<Vec<(String, u64)>>>,
        gate: watch::Receiver<bool>,
    }

    #[async_trait]
    impl MethodExecutor for GatedListRecorder {
        async fn execute(&self, ctx: MethodRunContext) -> Result<MethodOutcome, AppError> {
            self.seen
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((ctx.method_id.clone(), ctx.list.sequence));
            let mut gate = self.gate.clone();
            gate.wait_for(|open| *open).await.expect("the test holds the gate's sender");
            Ok(finish_outcome())
        }
    }

    /// A registry holding at most one published list.
    #[derive(Default)]
    struct OneListRegistry {
        published: Mutex<Option<(String, crate::modules::method_list::fetch::Fetched)>>,
    }

    impl crate::modules::method_list::fetch::ListSource for OneListRegistry {
        fn describe(&self) -> String {
            "a test registry".to_string()
        }
        fn resolve(&self, _: Duration) -> Result<String, crate::modules::method_list::fetch::FetchError> {
            self.published
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .map(|(d, _)| d.clone())
                .ok_or(crate::modules::method_list::fetch::FetchError::Unreachable {
                    detail: "nothing published".to_string(),
                })
        }
        fn pull(
            &self,
            _: &str,
            _: Duration,
        ) -> Result<crate::modules::method_list::fetch::Fetched, crate::modules::method_list::fetch::FetchError> {
            Ok(self
                .published
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .expect("resolved first")
                .1
                .clone())
        }
    }

    #[tokio::test]
    async fn run_keeps_its_list_after_swap() {
        // A run starts on list #31 (the current list of a runtime). While its first method
        // runs, a newer list (#32) is published and taken: the runtime serves #32, and the
        // run keeps #31 for every method, the one running and the one still waiting.
        use crate::modules::method_list::runtime::{ListRuntime, RuntimeSeams};
        let data = test_data_dir("run-keeps-list");
        let _ = std::fs::remove_dir_all(&data);
        let _g = rootfs::scoped_data_root(data.clone());
        let pool = merged_pool().await;
        let registry = Arc::new(OneListRegistry::default());
        let keys = crate::modules::method_list::keys::TrustedKeys::from_json(include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../scripts/method-list/fixtures/fixture-keys.json"
        )))
        .expect("fixture keys");
        // The list in use has no `bases`, like the list published below (taken from the
        // built-in file): a newer list may not drop the bases of the one in use.
        let mut in_use = (*list_for_host(31)).clone();
        in_use.images.bases = None;
        let lists = Arc::new(ListRuntime::new(
            Arc::new(in_use),
            RuntimeSeams {
                data_root: data.join("app-data"),
                source: Some(registry.clone()),
                off_reason: None,
                keys,
                coalesce: Duration::ZERO,
            },
        ));
        let start = lists.current();
        assert_eq!(start.sequence, 31);

        let seen = Arc::new(Mutex::new(Vec::new()));
        let (open_gate, gate) = watch::channel(false);
        let executor = Arc::new(GatedListRecorder {
            seen: seen.clone(),
            gate,
        });
        let summary = start_run_inner(
            pool.clone(),
            Arc::new(RunRuntime::new()),
            Arc::new(FakeEnv::new(Duration::from_millis(10))),
            executor,
            owner(),
            cohort_run_request(
                &["landmark-cox-current", "ctdna-tf-four-group"],
                1,
                false,
            ),
            None,
            lists.current(),
        )
        .await
        .expect("create");
        // The first method is running (inside the executor), the second waits for its lane.
        for _ in 0..500 {
            if !seen.lock().unwrap_or_else(|e| e.into_inner()).is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let drive = drive_for(summary.id).expect("the run is going");
        assert!(Arc::ptr_eq(&drive.list, &start), "the drive holds the start's list");

        // A newer list is published and taken while the run is going.
        let mut doc: serde_json::Value = serde_json::from_slice(include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../data/method-list/method-list.json"
        )))
        .expect("the built-in list");
        doc["sequence"] = 32.into();
        let bytes = serde_json::to_vec(&doc).expect("serializes");
        let signature = crate::modules::method_list::test_sign::TestSigner::fixture()
            .sign_list(&bytes)
            .into_bytes();
        *registry.published.lock().unwrap_or_else(|e| e.into_inner()) = Some((
            format!("sha256:{}", "3".repeat(64)),
            crate::modules::method_list::fetch::Fetched {
                list: bytes,
                signature,
            },
        ));
        let status = lists.check_now().await;
        assert_eq!(status.sequence, 32, "{status:?}");
        assert_eq!(lists.current().sequence, 32, "the runtime serves the newer list");
        assert!(Arc::ptr_eq(&drive.list, &start), "the running run keeps its own");

        open_gate.send(true).expect("the executor holds a receiver");
        let repo = TxrRepository::new(pool.clone());
        let row = wait_terminal(&repo, summary.id).await;
        assert_eq!(row.status().expect("parses"), TxrRunStatus::Finished);
        let seen = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert!(seen.iter().all(|(_, s)| *s == 31), "every method ran on #31: {seen:?}");
        assert_eq!(repo.run_method_list_sequence(summary.id).await.expect("read"), Some(31));
    }

    #[tokio::test]
    async fn run_row_records_list_sequence() {
        let _g = rootfs::scoped_data_root(test_data_dir("run-row-list"));
        let pool = merged_pool().await;
        let summary = start_run_inner(
            pool.clone(),
            Arc::new(RunRuntime::new()),
            Arc::new(FakeEnv::new(Duration::from_millis(10))),
            Arc::new(FakeExecutor::new(Duration::ZERO)),
            owner(),
            run_request(&["landmark-cox-current"], 1, false),
            None,
            list_for_host(58),
        )
        .await
        .expect("create");
        let repo = TxrRepository::new(pool.clone());
        let _ = wait_terminal(&repo, summary.id).await;
        assert_eq!(repo.run_method_list_sequence(summary.id).await.expect("read"), Some(58));
        // A row not made by a run start records none.
        assert_eq!(repo.run_method_list_sequence(Uuid::new_v4()).await.expect("read"), None);
    }

    // ── single-marker-choice round 1a — the run's marker-choice record ──────

    fn marker_plan_fixture(
        choice: crate::modules::execution_engine::marker_rank::SingleMarkerChoice,
        error: Option<crate::modules::execution_engine::marker_rank::RankingError>,
    ) -> crate::modules::execution_engine::marker_rank::MarkerPlan {
        use crate::modules::execution_engine::marker_rank::{
            MarkerPlan, MarkerRanking, RankedMarker,
        };
        let ranking = MarkerRanking {
            ranking: vec![
                RankedMarker { marker: "LDH".to_string(), score: 0.5, n: 12, coverage: 1.0 },
                RankedMarker { marker: "CEA".to_string(), score: 0.4, n: 12, coverage: 1.0 },
                RankedMarker { marker: "CA199".to_string(), score: 0.3, n: 12, coverage: 1.0 },
            ],
            offered: vec!["LDH".to_string(), "CEA".to_string(), "CA199".to_string()],
            top: vec!["LDH".to_string(), "CEA".to_string(), "CA199".to_string()],
            ranking_patients: 12,
        };
        MarkerPlan {
            choice,
            endpoint: crate::modules::execution_engine::types::TxrEndpoint::Pfs,
            decision_day: 56.0,
            baseline_max_day: 0.0,
            result: match error {
                Some(e) => Err(e),
                None => Ok(ranking),
            },
        }
    }

    /// A minimal canonical learn side whose value rows carry the fixture's
    /// three main markers (LDH, CEA, CA199 — `main_marker_count` reads the
    /// value rows' features, so this is the train side the marker-choice
    /// record tests hand to `write_marker_choice`).
    fn three_marker_train() -> std::sync::Arc<crate::modules::file_validator::types::CanonicalBundle> {
        use crate::modules::file_validator::types::{CanonicalBundle, CanonicalValue};
        let values: Vec<CanonicalValue> = ["LDH", "CEA", "CA199"]
            .iter()
            .flat_map(|marker| {
                ["p1", "p2"].iter().map(move |id| CanonicalValue {
                    patient_id: id.to_string(),
                    day: 0.0,
                    feature: marker.to_string(),
                    value: Some(1.0),
                    unit: None,
                })
            })
            .collect();
        std::sync::Arc::new(CanonicalBundle {
            patients: Vec::new(),
            values,
            features: Vec::new(),
        })
    }

    #[test]
    fn marker_choice_json_writes_the_run_facts_beside_the_run_input() {
        let _g = rootfs::scoped_data_root(test_data_dir("marker-choice-record"));
        let list = crate::modules::method_list::builtin();
        let dir = run_dir_root().join("marker-choice-record");
        std::fs::create_dir_all(dir.join("input")).unwrap();

        let plan = marker_plan_fixture(
            crate::modules::execution_engine::marker_rank::SingleMarkerChoice::Ranked,
            None,
        );
        let plans = vec![
            MethodPlan {
                method_id: "cox-baseline-delta".to_string(),
                label: "cox-baseline-delta".to_string(),
                version: "1.0.1".to_string(),
                group: "static-risk".to_string(),
                min_draws: 2,
                env: None,
                target: RunTarget::TrainMethod,
                cannot_run: true,
                reason: None,
            },
            MethodPlan {
                method_id: "asm-best-change-rule".to_string(),
                label: "asm-best-change-rule".to_string(),
                version: "1.0.0".to_string(),
                group: "static-risk".to_string(),
                min_draws: 2,
                env: None,
                target: RunTarget::TrainMethod,
                cannot_run: true,
                reason: None,
            },
        ];
        let prepared = PreparedRun {
            mode: TxrRunMode::Train,
            train: Some(three_marker_train()),
            predict: None,
            predict_patients: None,
            predict_patient_count: None,
            plans,
            markers: 3,
            marker_plan: None,
        };
        let req = run_request(&["cox-baseline-delta", "asm-best-change-rule"], 2, true);
        write_marker_choice(&dir, &req, &list, &prepared, Some(&plan)).expect("write");

        let record: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join("input").join("marker_choice.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(record["rule"], "ranked");
        assert_eq!(record["endpoint"], "pfs");
        assert_eq!(record["decision_day"], 56.0);
        assert_eq!(record["baseline_max_day"], 0.0);
        assert_eq!(record["ranking_patients"], 12);
        assert_eq!(record["error"], serde_json::Value::Null);
        assert_eq!(record["ranking"].as_array().unwrap().len(), 3);
        assert_eq!(record["ranking"][0]["marker"], "LDH");
        assert!((record["ranking"][0]["score"].as_f64().unwrap() - 0.5).abs() < 1e-9);
        assert_eq!(record["ranking"][0]["n"], 12);
        assert_eq!(record["offered"], serde_json::json!(["LDH", "CEA", "CA199"]));
        assert_eq!(record["top"], serde_json::json!(["LDH", "CEA", "CA199"]));
        // The no-list method's markers; the fixed-list method is absent.
        assert_eq!(
            record["methods"],
            serde_json::json!({"cox-baseline-delta": ["LDH", "CEA", "CA199"]})
        );
        // The benchmark-source facts: file, date (data.py has none) and sha256.
        let sources = record["source"].as_array().unwrap();
        assert_eq!(sources.len(), 3);
        assert_eq!(sources[0]["file"], "ranking.py");
        assert_eq!(sources[0]["date"], "2026-10-20 18:05 -0400");
        assert_eq!(
            sources[0]["sha256"],
            "b5e78188dd8ff363749c70ed9d3060c37a9a92d6b342f3eeac3f5aef3575418f"
        );
        assert!(sources[1]["date"].is_string());
        assert!(sources[2]["date"].is_null(), "data.py's date is not recorded");

        // Chosen: the chosen marker leads and the record says so.
        let dir2 = run_dir_root().join("marker-choice-record-chosen");
        std::fs::create_dir_all(dir2.join("input")).unwrap();
        let plan2 = marker_plan_fixture(
            crate::modules::execution_engine::marker_rank::SingleMarkerChoice::Chosen {
                marker: "CA199".to_string(),
            },
            None,
        );
        write_marker_choice(&dir2, &req, &list, &prepared, Some(&plan2)).expect("write");
        let record2: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir2.join("input").join("marker_choice.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(record2["rule"], "chosen");
        assert_eq!(
            record2["methods"],
            serde_json::json!({"cox-baseline-delta": ["CA199", "LDH", "CEA"]})
        );

        // A ranking error is recorded with its code, no facts.
        let dir3 = run_dir_root().join("marker-choice-record-error");
        std::fs::create_dir_all(dir3.join("input")).unwrap();
        let plan3 = marker_plan_fixture(
            crate::modules::execution_engine::marker_rank::SingleMarkerChoice::Ranked,
            Some(crate::modules::execution_engine::marker_rank::RankingError::TooFew { n: 6 }),
        );
        write_marker_choice(&dir3, &req, &list, &prepared, Some(&plan3)).expect("write");
        let record3: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir3.join("input").join("marker_choice.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(record3["error"], "BUNDLE_MARKER_RANKING_TOO_FEW");
        assert_eq!(record3["ranking_patients"], 6);
        assert_eq!(record3["ranking"], serde_json::json!([]));
        assert_eq!(
            record3["methods"],
            serde_json::json!({"cox-baseline-delta": []})
        );

        // LeaveOut (marker-choice-leave-out): the question refusals — the
        // no-list single method gets NO markers; the no-list any method is
        // NOT in the question and keeps the ranked slice, exactly as the run
        // engine plans it. The fixed-list method stays absent.
        let dir4 = run_dir_root().join("marker-choice-record-left-out");
        std::fs::create_dir_all(dir4.join("input")).unwrap();
        let prepared_with_single = PreparedRun {
            mode: TxrRunMode::Train,
            train: Some(three_marker_train()),
            predict: None,
            predict_patients: None,
            predict_patient_count: None,
            plans: vec![
                MethodPlan {
                    method_id: "cox-baseline-delta".to_string(),
                    label: "cox-baseline-delta".to_string(),
                    version: "1.0.1".to_string(),
                    group: "static-risk".to_string(),
                    min_draws: 2,
                    env: None,
                    target: RunTarget::TrainMethod,
                    cannot_run: true,
                    reason: None,
                },
                MethodPlan {
                    method_id: "landmark-cox-current".to_string(),
                    label: "landmark-cox-current".to_string(),
                    version: "1.0.0".to_string(),
                    group: "static-risk".to_string(),
                    min_draws: 1,
                    env: None,
                    target: RunTarget::TrainMethod,
                    cannot_run: true,
                    reason: None,
                },
                MethodPlan {
                    method_id: "asm-best-change-rule".to_string(),
                    label: "asm-best-change-rule".to_string(),
                    version: "1.0.0".to_string(),
                    group: "static-risk".to_string(),
                    min_draws: 2,
                    env: None,
                    target: RunTarget::TrainMethod,
                    cannot_run: true,
                    reason: None,
                },
            ],
            markers: 3,
            marker_plan: None,
        };
        let plan4 = marker_plan_fixture(
            crate::modules::execution_engine::marker_rank::SingleMarkerChoice::LeaveOut,
            None,
        );
        write_marker_choice(&dir4, &req, &list, &prepared_with_single, Some(&plan4)).expect("write");
        let record4: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir4.join("input").join("marker_choice.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(record4["rule"], "leave_out");
        assert_eq!(
            record4["methods"],
            serde_json::json!({
                "cox-baseline-delta": ["LDH", "CEA", "CA199"],
                "landmark-cox-current": []
            })
        );

        // A run with NO no-list method writes no record.
        let dir5 = run_dir_root().join("marker-choice-record-none");
        std::fs::create_dir_all(dir5.join("input")).unwrap();
        let prepared_fixed = PreparedRun {
            mode: TxrRunMode::Train,
            train: Some(three_marker_train()),
            plans: vec![MethodPlan {
                method_id: "asm-best-change-rule".to_string(),
                label: "asm-best-change-rule".to_string(),
                version: "1.0.0".to_string(),
                group: "static-risk".to_string(),
                min_draws: 2,
                env: None,
                target: RunTarget::TrainMethod,
                cannot_run: true,
                reason: None,
            }],
            predict: None,
            predict_patients: None,
            predict_patient_count: None,
            markers: 3,
            marker_plan: None,
        };
        let req_fixed = run_request(&["asm-best-change-rule"], 2, true);
        write_marker_choice(&dir5, &req_fixed, &list, &prepared_fixed, Some(&plan)).expect("write");
        assert!(
            !dir5.join("input").join("marker_choice.json").exists(),
            "no no-list method -> no record"
        );

        // A reuse run writes no record even with no-list methods selected.
        let mut req_reuse = run_request(&["cox-baseline-delta"], 2, true);
        req_reuse.mode = TxrRunMode::Reuse;
        write_marker_choice(&dir5, &req_reuse, &list, &prepared, Some(&plan)).expect("write");
        assert!(
            !dir5.join("input").join("marker_choice.json").exists(),
            "reuse runs are not learn runs"
        );
    }

    // ── single-marker-choice round 1b — the step-4 ranking route's core ─────

    /// Round 1b review fix 2: the bundle preflight carries the run's marker
    /// plan into its settings, exactly like the train executor does — a
    /// single no-list method on a 3-marker file is refused by the preflight
    /// WITHOUT the plan (the count rule) and admitted WITH it (the top 1).
    /// The 30-patient fixture (15 events by the 238-day look-ahead, 15
    /// followed beyond it) also clears the cross-check minimum, so the plan
    /// verdict is the ONE leg the assertions read.
    #[test]
    fn call_bundle_preflight_carries_the_marker_plan() {
        use crate::modules::execution_engine::marker_rank::{
            MarkerPlan, MarkerRanking, RankedMarker, SingleMarkerChoice,
        };
        use crate::modules::file_validator::types::{CanonicalBundle, CanonicalPatient, CanonicalValue};
        let mut patients = Vec::new();
        let mut values = Vec::new();
        for i in 0..30 {
            let id = format!("P{i:02}");
            patients.push(CanonicalPatient {
                patient_id: id.clone(),
                pfs_days: Some(if i % 2 == 0 { 70.0 } else { 400.0 }),
                pfs_event: Some(if i % 2 == 0 { 1 } else { 0 }),
                os_days: None,
                os_event: None,
                responder: None,
                response_day: None,
                covariates: Vec::new(),
            });
            for (marker, base) in [("LDH", 100.0), ("CEA", 10.0), ("CA199", 2.0)] {
                values.push(CanonicalValue {
                    patient_id: id.clone(),
                    day: 0.0,
                    feature: marker.to_string(),
                    value: Some(base + i as f64),
                    unit: None,
                });
                values.push(CanonicalValue {
                    patient_id: id.clone(),
                    day: 28.0,
                    feature: marker.to_string(),
                    value: Some(base + 40.0 + i as f64),
                    unit: None,
                });
            }
        }
        let bundle = CanonicalBundle {
            patients,
            values,
            features: Vec::new(),
        };
        let facts =
            crate::modules::method_list::builtin().method("landmark-cox-current").expect("facts");
        let (mut ctx, _cancel) = executor_ctx(
            &test_data_dir("preflight-marker-plan"),
            "landmark-cox-current",
            Some(Arc::new(bundle)),
            None,
            None,
            false,
            RunTarget::TrainMethod,
        );
        let preflight_err = call_bundle_preflight(&ctx, facts).expect("preflight runs");
        assert!(matches!(
            preflight_err,
            Err(bundle::BundleError::MarkerCountUnmet { .. }),
        ));
        ctx.marker_plan = Some(MarkerPlan {
            choice: SingleMarkerChoice::Ranked,
            endpoint: crate::modules::execution_engine::types::TxrEndpoint::Pfs,
            decision_day: 56.0,
            baseline_max_day: 0.0,
            result: Ok(MarkerRanking {
                ranking: vec![
                    RankedMarker { marker: "LDH".to_string(), score: 0.5, n: 30, coverage: 1.0 },
                    RankedMarker { marker: "CEA".to_string(), score: 0.4, n: 30, coverage: 1.0 },
                    RankedMarker { marker: "CA199".to_string(), score: 0.3, n: 30, coverage: 1.0 },
                ],
                offered: vec!["LDH".to_string(), "CEA".to_string(), "CA199".to_string()],
                top: vec!["LDH".to_string(), "CEA".to_string(), "CA199".to_string()],
                ranking_patients: 30,
            }),
        });
        let preflight = call_bundle_preflight(&ctx, facts).expect("with the plan");
        assert_eq!(preflight, Ok(()), "the planned top 1 is admitted");
    }

    /// A ranking request over a 12-patient, 3-marker long-format fixture
    /// (LDH/CEA mapped to the vocabulary's ids, CA199 by its own name): every
    /// patient baselines at day 0 and draws at day 28, with a finite pfs
    /// time/event after the decision day — the ranking cohorts all count.
    fn ranking_request(
        endpoint: crate::modules::execution_engine::types::TxrEndpoint,
    ) -> crate::modules::execution_engine::types::MarkerRankingRequest {
        use crate::modules::execution_engine::types::MarkerRankingRequest;
        let mut p_rows: Vec<Vec<String>> = Vec::new();
        let mut m_rows: Vec<Vec<String>> = Vec::new();
        for i in 0..12 {
            let id = format!("P{i:02}");
            let event = if i % 2 == 0 { "1" } else { "0" };
            let pfs = if i % 2 == 0 { "70" } else { "90" };
            p_rows.push(vec![id.clone(), pfs.to_string(), event.to_string()]);
            for (marker, base) in [("LDH", "100"), ("CEA", "10"), ("CA199", "2")] {
                let v: u32 = base.parse::<u32>().unwrap() + i;
                m_rows.push(vec![
                    id.clone(),
                    "0".to_string(),
                    marker.to_string(),
                    v.to_string(),
                ]);
                m_rows.push(vec![
                    id.clone(),
                    "28".to_string(),
                    marker.to_string(),
                    (v + 40).to_string(),
                ]);
            }
        }
        let p_refs: Vec<Vec<&str>> = p_rows.iter().map(|r| r.iter().map(|s| s.as_str()).collect()).collect();
        let rows_ref: Vec<&[&str]> = p_refs.iter().map(|r| r.as_slice()).collect();
        let patients = table(&["patient_id", "pfs_days", "pfs_event"], &rows_ref);
        let m_refs: Vec<Vec<&str>> = m_rows.iter().map(|r| r.iter().map(|s| s.as_str()).collect()).collect();
        let m_rows_ref: Vec<&[&str]> = m_refs.iter().map(|r| r.as_slice()).collect();
        let measurements = table(
            &["patient_id", "day", "marker", "value"],
            &m_rows_ref,
        );
        MarkerRankingRequest {
            input: crate::modules::execution_engine::types::TxrRunInput {
                patients: Some(patients),
                measurements,
                predict_measurements: None,
                joins: Vec::new(),
                mapping: vec![
                    crate::modules::execution_engine::types::TxrMapping { key: "LDH".to_string(), marker_id: "14804-9".to_string() },
                    crate::modules::execution_engine::types::TxrMapping { key: "CEA".to_string(), marker_id: "2039-6".to_string() },
                ],
                keep_copies: false,
            },
            endpoint,
            decision_day: 56.0,
            single_marker: None,
        }
    }

    #[test]
    fn marker_ranking_route_core_ranks_a_three_marker_file() {
        let answer = marker_ranking_answer(&ranking_request(crate::modules::execution_engine::types::TxrEndpoint::Pfs)).expect("answer");
        assert!(answer.error.is_none(), "{:?}", answer.error);
        assert_eq!(answer.ranking_patients, 12);
        assert_eq!(answer.ranking.len(), 3, "every main marker is ranked: {:?}", answer.ranking);
        assert_eq!(answer.offered.len(), 3, "the 80 % cut offers all three");
        assert_eq!(answer.top.len(), 3);
        // The ranking is sorted: score desc, n desc, name asc.
        for pair in answer.ranking.windows(2) {
            assert!(pair[0].score >= pair[1].score, "{:?}", answer.ranking);
        }
        // The choice's per-kind facts: single → 1, any → top, multi k → top k
        // for EVERY k the catalogue's no-list multi methods declare.
        assert_eq!(answer.markers_by_kind.single.len(), 1);
        assert_eq!(answer.markers_by_kind.any.len(), answer.top.len());
        assert_eq!(answer.markers_by_kind.single[0], answer.top[0]);
        for (k, markers) in &answer.markers_by_kind.multi {
            assert_eq!(markers.len(), (*k as usize).min(answer.offered.len()));
            assert_eq!(markers[0], answer.top[0]);
            assert_eq!(markers, &answer.offered[..markers.len()], "multi k takes the top k");
        }

        // The person's choice: a chosen marker leads, then the ranking
        // without it.
        let mut chosen = ranking_request(crate::modules::execution_engine::types::TxrEndpoint::Pfs);
        chosen.single_marker = Some(crate::modules::execution_engine::marker_rank::SingleMarkerChoice::Chosen {
            marker: answer.top[2].clone(),
        });
        let answer2 = marker_ranking_answer(&chosen).expect("answer");
        assert_eq!(answer2.markers_by_kind.single, vec![answer.top[2].clone()]);
        assert_eq!(answer2.markers_by_kind.any[0], answer.top[2]);
        assert_eq!(
            answer2.markers_by_kind.any,
            vec![answer.top[2].clone()]
                .into_iter()
                .chain(answer.top.iter().filter(|m| **m != answer.top[2]).cloned())
                .collect::<Vec<_>>()
        );

        // marker-choice-leave-out: leave_out gives the EMPTY list only to the
        // kinds the question names (a no-list single/multi taking FEWER
        // markers than the file has — single and multi-2 on this 3-marker
        // file); an exactly-k multi and any keep the ranked slice, exactly as
        // the run plans them.
        let mut left = ranking_request(crate::modules::execution_engine::types::TxrEndpoint::Pfs);
        left.single_marker = Some(crate::modules::execution_engine::marker_rank::SingleMarkerChoice::LeaveOut);
        let answer3 = marker_ranking_answer(&left).expect("answer");
        assert_eq!(answer3.markers_by_kind.single, Vec::<String>::new());
        assert_eq!(answer3.markers_by_kind.any, answer.top);
        assert_eq!(answer3.markers_by_kind.multi.get(&2), Some(&Vec::<String>::new()));
        assert_eq!(answer3.markers_by_kind.multi.get(&3), Some(&answer.top[..].to_vec()));
    }

    #[test]
    fn marker_ranking_route_core_reports_the_three_ranking_errors() {
        // Too few ranking patients: only 4 patients carry the draws.
        let mut small = ranking_request(crate::modules::execution_engine::types::TxrEndpoint::Pfs);
        small.input.measurements.rows.truncate(24);
        let answer = marker_ranking_answer(&small).expect("answer");
        assert_eq!(
            answer.error.as_ref().map(|e| e.code.as_str()),
            Some("MARKER_RANKING_TOO_FEW")
        );
        assert_eq!(answer.ranking_patients, 4);
        assert!(answer.ranking.is_empty() && answer.offered.is_empty());

        // No outcome column for the endpoint (pfs asked, only os present).
        let mut no_outcome = ranking_request(crate::modules::execution_engine::types::TxrEndpoint::Pfs);
        no_outcome.input.patients = Some(table(
            &["patient_id", "os_days", "os_event"],
            &[&["P00", "140", "0"], &["P01", "150", "0"], &["P02", "160", "0"]],
        ));
        let answer = marker_ranking_answer(&no_outcome).expect("answer");
        assert_eq!(
            answer.error.as_ref().map(|e| e.code.as_str()),
            Some("MARKER_RANKING_NO_OUTCOME")
        );
        assert!(answer
            .error
            .as_ref()
            .unwrap()
            .message
            .contains("progression or death"));
    }

    // ── single-marker-choice round 1c — the audit fixes ─────────────────────

    /// Audit fix 1 (the main bug): the run-create / prepare path computes the
    /// learn run's ONE marker plan BEFORE the classification, attaches the
    /// same plan block to the inventory the eligibility engine judges, and
    /// carries THAT plan to the run (no second computation). On a 3-marker
    /// file a no-list single method is then classified runnable and gets the
    /// ranked top marker; with `leave_out` it is left out (not run); with a
    /// ranking error it is cannot-run with the ranking reason.
    #[test]
    fn run_create_classifies_the_no_list_methods_by_the_runs_own_plan() {
        use crate::modules::execution_engine::marker_rank::SingleMarkerChoice;
        use crate::modules::method_catalogue::types::{MarkerKind, ReasonCode};
        use crate::modules::execution_engine::types::{RunConfig, TxrRunMode};

        // The 12-patient 3-marker fixture (the ranking route's own): every
        // patient has a day-0 (baseline) and a day-28 draw and a finite pfs
        // pair after the decision day → 12 ranking patients, all three main
        // markers offered.
        let ranking = ranking_request(crate::modules::execution_engine::types::TxrEndpoint::Pfs);
        let base_input = ranking.input.clone();
        let config = RunConfig {
            at_a_time: 1,
            decision_day: ranking.decision_day,
            endpoint: ranking.endpoint,
            ..Default::default()
        };
        let method = "landmark-cox-current";

        // Ranked (the default): the no-list single method is classified
        // runnable and receives the top-ranked marker — the classification
        // and the run agree (today's count rule would have refused it).
        let prepared = prepare_run(
            &base_input,
            &config,
            TxrRunMode::Train,
            &[method.to_string()],
            &[],
        )
        .expect("the 3-marker file validates + classifies");
        let plan = prepared
            .marker_plan
            .as_ref()
            .expect("the prepare pass computed the learn run's plan ONCE");
        let ranking_result = plan.result.as_ref().expect("the fixture ranks");
        assert_eq!(ranking_result.ranking_patients, 12);
        assert!(ranking_result.offered.len() == 3, "{ranking_result:?}");
        let top = ranking_result.top[0].clone();
        assert_eq!(
            crate::modules::execution_engine::marker_rank::markers_for(
                MarkerKind::Single,
                1,
                plan
            ),
            vec![top.clone()],
            "the single method runs on the ranked top marker"
        );
        assert!(!prepared.plans[0].cannot_run, "{:?}", prepared.plans[0].reason);
        assert!(prepared.plans[0].env.is_some(), "queued with its environment");

        // LeaveOut: the same method is classified left out (not run) — the
        // plan's refusal is the row's reason.
        let mut left_config = config.clone();
        left_config.single_marker = Some(SingleMarkerChoice::LeaveOut);
        let prepared = prepare_run(
            &base_input,
            &left_config,
            TxrRunMode::Train,
            &[method.to_string()],
            &[],
        )
        .expect("classifies");
        assert!(prepared.plans[0].cannot_run, "left out");
        assert_eq!(
            prepared.plans[0].reason.as_ref().map(|r| r.code.as_str()),
            Some(ReasonCode::MarkersLeftOut.as_str()),
            "{:?}",
            prepared.plans[0].reason
        );

        // marker-choice-leave-out: LeaveOut refuses ONLY the methods the
        // question names. An any method on the same 3-marker file is NOT in
        // the question and is planned exactly like Ranked — the run still
        // queues it (a run with leave_out keeps the exact-k / any methods).
        let prepared = prepare_run(
            &base_input,
            &left_config,
            TxrRunMode::Train,
            &["cox-baseline-delta".to_string()],
            &[],
        )
        .expect("classifies");
        assert!(!prepared.plans[0].cannot_run, "{:?}", prepared.plans[0].reason);
        let left_plan = prepared.marker_plan.as_ref().expect("the plan");
        assert_eq!(
            crate::modules::execution_engine::marker_rank::markers_for(MarkerKind::Any, 0, left_plan),
            crate::modules::execution_engine::marker_rank::markers_for(MarkerKind::Any, 0, plan),
            "any gets the ranked slice under leave_out too"
        );

        // A ranking error (4 patients with draws < 10): cannot run with the
        // ranking reason, exactly like the run would refuse it.
        let mut small_input = base_input.clone();
        small_input.measurements.rows.truncate(24);
        let prepared = prepare_run(
            &small_input,
            &config,
            TxrRunMode::Train,
            &[method.to_string()],
            &[],
        )
        .expect("classifies");
        assert!(prepared.plans[0].cannot_run, "no ranking → cannot run");
        let reason = prepared.plans[0].reason.as_ref().expect("the ranking reason");
        assert_eq!(
            reason.code.as_str(),
            ReasonCode::MarkerRankingUnavailable.as_str(),
            "{reason:?}"
        );
        assert!(
            reason.detail.contains("MARKER_RANKING_TOO_FEW"),
            "{reason:?}"
        );
    }

    /// Audit fix 6: the step-4 ranking route applies the SAME decision-day
    /// validation run create applies — the same error code for NaN, zero and
    /// negative.
    #[test]
    fn marker_ranking_route_core_refuses_the_bad_decision_day() {
        let good = ranking_request(crate::modules::execution_engine::types::TxrEndpoint::Pfs);
        let base_tables = good.input.clone();
        let bad_day = |day: f64| {
            let mut req = crate::modules::execution_engine::types::MarkerRankingRequest {
                input: base_tables.clone(),
                endpoint: crate::modules::execution_engine::types::TxrEndpoint::Pfs,
                decision_day: good.decision_day,
                single_marker: None,
            };
            req.decision_day = day;
            req
        };
        for day in [0.0, -1.0, f64::NAN] {
            let err = marker_ranking_answer(&bad_day(day)).expect_err("a bad decision day");
            assert_eq!(err.error_code(), "INVALID_DECISION_DAY", "day={day}");
            assert_eq!(err.status_code(), 400, "day={day}");
        }
    }
}
