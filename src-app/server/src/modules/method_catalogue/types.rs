//! The `method_catalogue` type contract — the serde + JsonSchema surface of every
//! request and response the module owns (in-process `Catalogue` model, the
//! method-list/detail/vocabulary projections, the eligibility request/response,
//! the estimate request/response).
//!
//! The catalogue data model mirrors `data/method-catalogue/catalogue.json` (schema
//! version 2, emitted by `scripts/method-catalogue/gen_method_catalogue.py`)
//! EXACTLY: a field the generator emits is a field here, and the whole model is
//! `deny_unknown_fields` so a catalogue that disagrees with the code is a boot
//! failure (first-party data posture, `catalogue.rs`), never a silent mismatch.
//!
//! Enumerated vocabularies in this file are the CLOSED lists the generator emits
//! today; a new value from a future generator run fails the parse loudly so the
//! schema bump is a code change, not a silent fall-through. The one deliberately
//! open string is `required_markers[].id_system` — the registry carries raw
//! system spellings (`HGNC`, `LOINC`, `UniProt`, `other`) and the matching engine
//! treats them case-insensitively (ITEM-3), so no closed list is asserted here.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The catalogue schema version this module understands. A different value at
/// boot is a named refusal (see `catalogue::CatalogueLoadError`).
pub const CATALOGUE_SCHEMA_VERSION: u32 = 2;

/// The default per-job CPU count assumed when an estimate request omits `cpus`
/// (the app's standard per-job cap; DEC-7).
pub const DEFAULT_ESTIMATE_CPUS: u32 = 4;

/// The default run-N-at-a-time lane count assumed when an estimate request omits
/// `at_a_time` (DEC-7 / the bottom-bar schedule).
pub const DEFAULT_ESTIMATE_AT_A_TIME: u32 = 3;

/// The human-name field caps (qa-fixes3 ITEM-1; the generator derives the
/// values under the SAME constants — `scripts/method-catalogue/gen_method_catalogue.py`).
pub const MAX_METHOD_TITLE_CHARS: usize = 60;
pub const MAX_METHOD_SUMMARY_CHARS: usize = 170;

// ─────────────────────────────────────────────────────────────────────────────
// Catalogue data model (PROV-MC-1)
// ─────────────────────────────────────────────────────────────────────────────

/// The root of `data/method-catalogue/catalogue.json` (schema version 2).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Catalogue {
    /// The catalogue schema version (= [`CATALOGUE_SCHEMA_VERSION`] at boot).
    pub schema_version: u32,
    /// Build-time provenance of the committed file (registry name + repo HEADs +
    /// generation date). A date, not a state.
    pub generated_from: GeneratedFrom,
    /// The runnable method set (method-level facts; no per-patient or per-dataset
    /// content — INV-6).
    pub methods: Vec<Method>,
    /// The marker vocabulary (every standard-id marker the methods reference,
    /// with alias and group mapping).
    pub markers: Vec<VocabularyMarker>,
    /// The 7 board marker groups (screen B checkboxes).
    pub groups: Vec<MarkerGroup>,
    /// The `filter_options` vocabulary the filters read: the disease categories
    /// (with the diseases and their children a method's `disease.groups` may
    /// name) and the treatment classes.
    pub filter_options: FilterOptions,
}

impl Catalogue {
    /// Look a method up by its stable package slug.
    pub fn method(&self, id: &str) -> Option<&Method> {
        self.methods.iter().find(|m| m.id == id)
    }

    /// Look a marker group up by its board id.
    pub fn group(&self, id: &str) -> Option<&MarkerGroup> {
        self.groups.iter().find(|g| g.id == id)
    }
}

/// Build-time provenance record. `generated_at` is a date the generator wrote
/// (not a freshness state); the commits are the benchmark-tree HEADs the file
/// was generated from.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GeneratedFrom {
    /// The registry name (`txresbench-methods`, or the fixture marker in the
    /// synthetic fixture run).
    pub registry_name: String,
    /// The `methods` repo HEAD the facts were read from.
    pub methods_commit: String,
    /// The sigtrans repo HEAD (registry + benchmark results) the facts were read
    /// from.
    pub manifest_commit: String,
    /// The results-repo HEAD (`runs.csv` / `scores.csv`) the aggregates were read
    /// from.
    pub results_commit: String,
    /// The generation timestamp (`SOURCE_DATE_EPOCH`-pinned for reproducibility).
    pub generated_at: String,
}

/// The four benchmark method groups (the group chips on the list screen).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum MethodGroup {
    /// A rule/statistic that calls response vs no response at the decision day.
    ResponseCall,
    /// A model of response probability at the decision day.
    ResponseProbability,
    /// A risk score from baseline values.
    StaticRisk,
    /// A landmark / joint / dynamic model of risk over time.
    DynamicRisk,
}

impl MethodGroup {
    /// The wire spelling (the serde derive's kebab-case — the single form the
    /// HTTP consumers and the run rows' `group` column store; added for the
    /// execution engine's row insert, which takes the catalogue id as a
    /// string rather than the enum).
    pub fn as_str(self) -> &'static str {
        match self {
            MethodGroup::ResponseCall => "response-call",
            MethodGroup::ResponseProbability => "response-probability",
            MethodGroup::StaticRisk => "static-risk",
            MethodGroup::DynamicRisk => "dynamic-risk",
        }
    }
}

/// Whether a method's inputs include patient covariates beyond the markers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CovariateMode {
    None,
    Optional,
    Required,
}

/// How much measurement history a method consumes. The manifest vocabulary is
/// `landmark | full` (the plan's `none` never occurs in the registry — DRIFT-1
/// ITEM-1); `full` renders as "uses all available history".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UsesHistory {
    Landmark,
    Full,
}

/// The marker-input shape of a method: `any` (marker-agnostic; `count` 0 =
/// unbounded), `single` (1 marker), `panel` (N named markers from a fixed list),
/// `multi` (N markers, no fixed list).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MarkerKind {
    Any,
    Single,
    Panel,
    Multi,
}

/// The marker identifier system of a vocabulary marker (the registry's systems;
/// the matching engine also knows the `other`-system fallback as an open string).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "UPPERCASE")]
pub enum MarkerSystem {
    Loinc,
    Hgnc,
    Uniprot,
    Hmdb,
    Mirbase,
    Other,
}

impl MarkerSystem {
    /// The wire form of the system.
    pub fn as_str(self) -> &'static str {
        match self {
            MarkerSystem::Loinc => "LOINC",
            MarkerSystem::Hgnc => "HGNC",
            MarkerSystem::Uniprot => "UNIPROT",
            MarkerSystem::Hmdb => "HMDB",
            MarkerSystem::Mirbase => "MIRBASE",
            MarkerSystem::Other => "OTHER",
        }
    }
}

/// The unit family a marker's values are measured in — the unit-compatibility
/// vocabulary of the eligibility engine (a file column in one family never
/// satisfies a method needing another).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UnitFamily {
    ConcentrationMass,
    ConcentrationMolar,
    Count,
    Percent,
    Ratio,
    Detection,
    None,
}

/// Timing fact quality: `measured` from the benchmark's stored per-fold seconds,
/// `estimate` from the language-based fallback default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TimingQuality {
    Measured,
    Estimate,
}

/// The `required_markers` match mode (the data.py port's `match:` field).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MatchMode {
    All,
    MinFraction,
}

/// The method's wrapper gate record (methods/gates/<id>.json).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Gate {
    pub pass: bool,
    pub report_name: String,
}

/// The benchmark container-image reference the catalogue carries as DATA (the
/// runtime `EnvRef` is built from `method-env-images.json` — a different
/// artifact; see the PLAN's env note). The image string carries no scheme and is
/// never fetched by this module.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CatalogueEnv {
    /// `ghcr.io/tinnlab/txresbench-<method-id>:<method-version>`.
    pub image: String,
    /// The gate's image digest.
    pub digest: String,
    /// The benchmark container contract version (e.g. "2.0").
    pub contract: String,
}

/// The shape a consumer (the execution engine's env picker) reads back for one
/// method — the runtime env reference assembled from the catalogue facts
/// (PROV-MC-7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MethodEnv {
    pub image: String,
    pub version: String,
    pub digest: String,
    pub contract: String,
}

/// A method's marker-input summary (`markers{kind,count}`).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MethodMarkers {
    pub kind: MarkerKind,
    pub count: u32,
}

/// One required standard-id marker of a method (`required_markers.markers[]`).
/// `id_system` is the raw registry spelling (matches the RULE, case-insensitively,
/// in the engine port).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RequiredMarker {
    pub name: String,
    pub id_system: String,
    pub id: String,
}

/// A method's required-marker rule (the port of data.py's `required_marker_match`
/// input): the fixed marker list + the `all | min_fraction` mode + the source
/// citation the curated rule came from.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RequiredMarkers {
    pub markers: Vec<RequiredMarker>,
    /// The JSON field is `match` — a Rust keyword, hence the rename.
    #[serde(rename = "match")]
    pub match_mode: MatchMode,
    pub min_fraction: f64,
    pub list_source: String,
}

/// A method's per-fold time estimate fact (median of the benchmark's `status==ok`
/// per-fold seconds, or the language fallback with `quality: estimate`).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Timing {
    pub base_seconds_per_fold: f64,
    pub benchmarked_units: u32,
    pub quality: TimingQuality,
}

/// Method-level performance aggregates (medians over the benchmark's primary
/// units on other cohorts — the model/card fact; no per-patient or per-dataset
/// content, INV-6).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Performance {
    pub c_index_median: f64,
    /// Present when the benchmark evaluated the AUC call rule for the method.
    pub auc_rule_median: Option<f64>,
    pub n_units: u32,
    pub n_datasets: u32,
}

/// A method's software declaration (`software{language, packages}`).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Software {
    pub language: String,
    pub packages: BTreeMap<String, String>,
}

/// One method's full fact set — the `methods[]` entry of the committed catalogue
/// and the `GET /api/methods/{id}` payload (PROV-MC-3's MethodDetail is exactly
/// this entry).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Method {
    /// The stable package slug (identity of the method in the app).
    pub id: String,
    pub version: String,
    pub group: MethodGroup,
    pub group_label: String,
    /// The short human name (qa-fixes3 ITEM-1): the generator derives it from
    /// the description's lead phrase, capped at [`MAX_METHOD_TITLE_CHARS`],
    /// falling back to the prettified id — never empty.
    pub title: String,
    /// The one-sentence summary (the description's first sentence, capped at
    /// [`MAX_METHOD_SUMMARY_CHARS`]) — never empty.
    pub summary: String,
    /// The primary paper's published title when the benchmark tree knows it
    /// (built from the literature store at generation time); `None` when
    /// unknown — the list row shows the derived `title`, never this blank.
    pub paper_title: Option<String>,
    pub journal: String,
    pub year: u32,
    pub citations: u32,
    pub language: String,
    pub paper_doi: String,
    pub spec_status: String,
    pub frozen_model: bool,
    pub container: bool,
    pub runnable: bool,
    pub gate: Gate,
    pub env: CatalogueEnv,
    pub markers: MethodMarkers,
    pub covariates: CovariateMode,
    pub min_draws: u32,
    pub needs_baseline: bool,
    pub uses_history: UsesHistory,
    pub fitted: bool,
    pub saves_model: bool,
    pub own_outputs: Vec<String>,
    pub tasks: Vec<String>,
    pub required_markers: Option<RequiredMarkers>,
    pub needs_detection_call: bool,
    pub marker_groups_required: Vec<String>,
    /// The disease(s) the method applies to (schema 2): a scope, or the named
    /// diseases/children under [`Catalogue::filter_options`].
    pub disease: MethodDisease,
    /// The treatment classes the method applies to, and how that was stated
    /// (schema 2; class ids are ids of
    /// [`Catalogue::filter_options`]'s treatment classes).
    pub treatment: MethodTreatment,
    pub description: String,
    pub timing: Timing,
    pub performance: Option<Performance>,
    pub embeds_training_data: bool,
    pub software: Software,
    pub licence: String,
    pub references: Vec<String>,
    pub params: BTreeMap<String, serde_json::Value>,
}

/// One vocabulary marker — the `markers[]` entry of the catalogue and the
/// vocabulary surface for the upload screen's marker-join offer.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct VocabularyMarker {
    /// The marker id within `system` (e.g. a LOINC code or an HGNC symbol).
    pub id: String,
    pub system: MarkerSystem,
    pub display_name: String,
    pub aliases: Vec<String>,
    /// Board-group ids this marker belongs to (curated `marker-groups.tsv`).
    pub groups: Vec<String>,
    pub unit_family: UnitFamily,
    pub canonical_unit: String,
    /// How many runnable methods reference this marker.
    pub n_methods: u32,
}

/// One of the 7 board marker groups (screen B checkbox row).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MarkerGroup {
    pub id: String,
    pub display_name: String,
}

// ─────────────────────────────────────────────────────────────────────────────
// The `filter_options` vocabulary + the per-method disease/treatment facts
// (schema version 2)
// ─────────────────────────────────────────────────────────────────────────────

/// The disease categories `filter_options.disease_categories[]` — each category
/// lists the diseases under it, and each disease lists its child disease names
/// (the strings a method's `disease.groups` may name directly).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DiseaseCategory {
    /// The category id (e.g. `Solid tumours`).
    pub id: String,
    pub diseases: Vec<DiseaseEntry>,
}

/// One disease of a category: its id and the child disease names under it
/// (`children` empty when the disease has none).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DiseaseEntry {
    pub id: String,
    pub children: Vec<String>,
}

/// One treatment class (`filter_options.treatment_classes[]`): the base id a
/// method's `treatment.classes` names plus the display label.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TreatmentClass {
    pub id: String,
    pub label: String,
}

/// `filter_options` — the fixed `filter_options` vocabulary at the catalogue's top
/// level: the disease categories (disease + child levels) and the treatment
/// classes every method row references.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FilterOptions {
    pub disease_categories: Vec<DiseaseCategory>,
    pub treatment_classes: Vec<TreatmentClass>,
}

/// The scope of a method's disease fact. `group` names specific diseases
/// ([`MethodDisease::groups`]); the coarser scopes stand for every disease.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum DiseaseScope {
    /// Specific diseases, named in [`MethodDisease::groups`].
    Group,
    /// Any disease of any type.
    Any,
    /// Any solid tumour.
    AnySolidTumour,
    /// Any cancer.
    AnyCancer,
}

impl DiseaseScope {
    /// The wire form of the scope (the serde derive's kebab-case), for the
    /// loader's named refusals.
    pub fn as_str(self) -> &'static str {
        match self {
            DiseaseScope::Group => "group",
            DiseaseScope::Any => "any",
            DiseaseScope::AnySolidTumour => "any-solid-tumour",
            DiseaseScope::AnyCancer => "any-cancer",
        }
    }
}

/// A method's `disease` fact: a scope and, exactly when the scope is `group`,
/// the disease/child names it applies to (non-empty; empty for the coarser
/// scopes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MethodDisease {
    pub scope: DiseaseScope,
    pub groups: Vec<String>,
}

/// The confidence a method's treatment classes were stated with. `not-stated`
/// carries an empty [`MethodTreatment::classes`]; `stated`/`inferred` carry the
/// classes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum TreatmentConfidence {
    Stated,
    Inferred,
    NotStated,
}

impl TreatmentConfidence {
    /// The wire form of the confidence, for the loader's named refusals.
    pub fn as_str(self) -> &'static str {
        match self {
            TreatmentConfidence::Stated => "stated",
            TreatmentConfidence::Inferred => "inferred",
            TreatmentConfidence::NotStated => "not-stated",
        }
    }
}

/// A method's `treatment` fact: the base-class ids it applies to (empty when
/// nothing is stated) and how that was established.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MethodTreatment {
    pub classes: Vec<String>,
    pub confidence: TreatmentConfidence,
}

// ─────────────────────────────────────────────────────────────────────────────
// PROV-MC-2 — GET /api/methods
// ─────────────────────────────────────────────────────────────────────────────

/// The list-row projection — the full PROV-MC-1 fact set minus the
/// detail-only fields (description/software/licence/references/params and the
/// internal-ish gate/env/fitted/saves_model/own_outputs facts). Named explicitly
/// so a consumer binds the exact row vocabulary (the E-row performance text and
/// the models-dialog warning bind named fields here).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct MethodSummary {
    pub id: String,
    pub group: MethodGroup,
    pub group_label: String,
    pub title: String,
    pub summary: String,
    pub paper_title: Option<String>,
    pub year: u32,
    pub language: String,
    pub journal: String,
    pub paper_doi: String,
    pub frozen_model: bool,
    pub runnable: bool,
    pub container: bool,
    pub spec_status: String,
    pub markers: MethodMarkers,
    pub covariates: CovariateMode,
    pub min_draws: u32,
    pub needs_detection_call: bool,
    pub uses_history: UsesHistory,
    pub tasks: Vec<String>,
    pub marker_groups_required: Vec<String>,
    pub required_markers: Option<RequiredMarkers>,
    pub needs_baseline: bool,
    /// The disease(s) the method applies to — the same fact as the full row's,
    /// so the list row and the detail never disagree.
    pub disease: MethodDisease,
    /// The treatment classes the method applies to — the same fact as the full
    /// row's.
    pub treatment: MethodTreatment,
    pub embeds_training_data: bool,
    pub timing: Timing,
    pub performance: Option<Performance>,
}

impl MethodSummary {
    /// Project a summary from a full catalogue entry.
    pub fn from_method(m: &Method) -> Self {
        Self {
            id: m.id.clone(),
            group: m.group,
            group_label: m.group_label.clone(),
            title: m.title.clone(),
            summary: m.summary.clone(),
            paper_title: m.paper_title.clone(),
            year: m.year,
            language: m.language.clone(),
            journal: m.journal.clone(),
            paper_doi: m.paper_doi.clone(),
            frozen_model: m.frozen_model,
            runnable: m.runnable,
            container: m.container,
            spec_status: m.spec_status.clone(),
            markers: m.markers,
            covariates: m.covariates,
            min_draws: m.min_draws,
            needs_detection_call: m.needs_detection_call,
            uses_history: m.uses_history,
            tasks: m.tasks.clone(),
            marker_groups_required: m.marker_groups_required.clone(),
            required_markers: m.required_markers.clone(),
            needs_baseline: m.needs_baseline,
            disease: m.disease.clone(),
            treatment: m.treatment.clone(),
            embeds_training_data: m.embeds_training_data,
            timing: m.timing,
            performance: m.performance,
        }
    }
}

/// The `GET /api/methods` response — the full (unpaged) runnable set, bounded at
/// roughly 400 rows; the list screen filters client-side (DEC-11).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct MethodListResponse {
    pub methods: Vec<MethodSummary>,
    pub total: u32,
    /// The sequence of the method list these rows come from: a screen sends it back
    /// when it starts a run, and a run started from an older list is refused
    /// (`409 METHOD_LIST_CHANGED`).
    pub method_list_sequence: u64,
}

// ─────────────────────────────────────────────────────────────────────────────
// PROV-MC-3 — GET /api/methods/{method_id}
// ─────────────────────────────────────────────────────────────────────────────

/// The method detail payload: the full catalogue entry (the About dialog + list
/// row facts). `GET /api/methods/{id}` is typed with this name in the route docs.
pub type MethodDetail = Method;

// ─────────────────────────────────────────────────────────────────────────────
// PROV-MC-4 — GET /api/markers
// ─────────────────────────────────────────────────────────────────────────────

/// The marker-vocabulary response (the join-offer + the B-screen group-panel
/// vocabulary; the checkbox set is built from `groups`).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct MarkerVocabularyResponse {
    pub markers: Vec<VocabularyMarker>,
    pub groups: Vec<MarkerGroup>,
}

// ─────────────────────────────────────────────────────────────────────────────
// PROV-MC-5 — POST /api/methods/eligibility
// ─────────────────────────────────────────────────────────────────────────────

/// The filters block of an eligibility request: what the user's filters are
/// (the disease, the treatment classes, what to predict). Every field is
/// OPTIONAL — an absent answer (or an empty treatment class list) means "any":
/// no filter, exactly the verdicts a request without the block gives. The
/// inventory request carries this block as its `filters` object; the preview
/// request carries the SAME three fields flattened (top-level), so one struct
/// is the shape of both.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MethodFilters {
    /// The answered disease node id: a disease, one of its children (a
    /// sub-group), or a CATEGORY id ("another <category> disease, not listed"),
    /// as named by [`Catalogue::filter_options`]. Absent = any disease. An id
    /// outside the catalogue is an error (`UNKNOWN_DISEASE_GROUP`), never a
    /// silent "any".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disease_group: Option<String>,
    /// The ticked base treatment-class ids (the filters' treatment classes, the
    /// ids of `filter_options.treatment_classes`). Absent OR empty = any
    /// treatment. An id outside the catalogue is an error
    /// (`UNKNOWN_TREATMENT_CLASS`), never a silent "any".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub treatment_classes: Option<Vec<String>>,
    /// What the filters' run should predict (`response-call |
    /// response-probability | static-risk | dynamic-risk` — the
    /// [`MethodGroup`] wire spelling of the method rows' `group`). Absent =
    /// any method group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method_group: Option<MethodGroup>,
}

/// Screen B's preview body: which marker groups the user picked, the
/// draw-schedule answers (before-treatment values, draws during treatment, last
/// draw day) and the method filters (disease, treatment classes, what to
/// predict). Every schedule and filter field is OPTIONAL (R3-intake-2): an
/// unanswered question is absent, and the preview treats an absent answer as
/// "any" — it never assumes a value the user did not give (the old client sent
/// the board's first options when unanswered, so an untouched question narrowed
/// the fit count). The method filters are the THREE top-level fields of
/// [`MethodFilters`], flattened into this body (`disease_group`,
/// `treatment_classes`, `method_group`).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PreviewEligibilityRequest {
    /// group id → checked. Absent groups count as unchecked.
    pub marker_groups: BTreeMap<String, bool>,
    /// `always` | `sometimes` (whether the treating clinician always has a
    /// before-treatment sample). Absent = not answered = no constraint.
    pub before_treatment: Option<String>,
    /// The number of on-treatment draws the user will record (1|2|4).
    /// Absent = not answered = any draw count (the minimum-draws verdict is
    /// not applied).
    pub draws_during_treatment: Option<u32>,
    /// The last draw day the schedule reaches (28|42|56|84).
    pub last_draw_day: Option<f64>,
    /// The method filters (see [`MethodFilters`]) — flattened, so the three
    /// fields are top-level in the preview JSON.
    #[serde(flatten)]
    pub filters: MethodFilters,
    /// The validated file inventory (single-marker-choice round 1b): with it
    /// (and the `marker_plan`), the preview's marker verdicts are the
    /// inventory path's — the marker count on the planned markers, the
    /// plan's refusal — without any draw coverage. Absent = exactly today.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inventory: Option<InventoryEligibilityRequest>,
    /// The run's marker plan (copied from the ranking route's result; used
    /// with the `inventory` block). Absent = today's count rule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marker_plan: Option<crate::modules::execution_engine::marker_rank::PlanBlock>,
}

/// A standard identifier of a file marker column (`(system, id)`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StandardId {
    pub system: String,
    pub id: String,
}

/// One patient's marker coverage (baseline + on-treatment draw counts).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PatientDrawCounts {
    pub patient_key: String,
    pub baseline_draws: u32,
    pub ontreatment_draws: u32,
}

/// One marker column of the file inventory.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct InventoryMarker {
    /// The file column key (the validator's stable key).
    pub key: String,
    pub display_name: String,
    pub unit_family: UnitFamily,
    pub standard_ids: Vec<StandardId>,
    /// The column is a detection call (present/absent, not a measured value).
    pub is_detection_call: bool,
    /// The column has a `__detected`/`__lod` companion (data.py's companion
    /// semantics — companions never rank or match).
    pub has_detection_companion: bool,
    pub n_patients_with_value: u32,
    pub n_patients_with_baseline: u32,
    pub n_patients_with_ontreatment: u32,
    /// Per-patient draw counts; OMITTED when the validator does not carry them
    /// (coverage then falls back to the patient-level counts above).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub per_patient: Option<Vec<PatientDrawCounts>>,
}

/// One covariate column of the file inventory.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct InventoryCovariate {
    /// The file column key (the validator's stable key).
    pub key: String,
    pub display_name: String,
    pub unit_family: UnitFamily,
    pub standard_ids: Vec<StandardId>,
}

/// The file's outcome-column facts — the availability of the four outcome
/// column kinds the validator resolves (`responder`/`response_day` for the
/// response task, `pfs_*`/`os_*` event + time for the survival task). The
/// engine needs them to emit the three outcome-availability verdicts
/// (`RESPONSE_LABEL_MISSING`, `SURVIVAL_OUTCOME_MISSING`,
/// `TASK_INCOMPATIBLE` — PROV-MC-5's grown vocabulary); they are facts the
/// validator knows and puts on the inventory it posts.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FileOutcomes {
    /// The file carries a `responder` column (per patient).
    pub has_responder: bool,
    /// The file carries a `response_day` column (per patient).
    pub has_response_day: bool,
    /// The file carries a survival event column (`pfs_event`/`os_event`).
    pub has_event: bool,
    /// The file carries a survival time column (`pfs_days`/`os_days`).
    pub has_survival_day: bool,
}

/// The file-inventory body (screens C/N/E — the consumer that holds the file
/// posts it).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct InventoryEligibilityRequest {
    pub patients: u32,
    pub decision_day: f64,
    pub baseline_max_day: f64,
    pub markers: Vec<InventoryMarker>,
    pub covariates: Vec<InventoryCovariate>,
    /// The outcome-column facts of the file, when the consumer knows them
    /// (absence skips the outcome-availability checks — a request without them
    /// is not misclassified by the engine).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcomes: Option<FileOutcomes>,
    /// The method filters (see [`MethodFilters`]). Absent = no method filter —
    /// exactly the verdicts a request without the block gives; an unknown
    /// answer id is a 422 (`UNKNOWN_DISEASE_GROUP` /
    /// `UNKNOWN_TREATMENT_CLASS`), never a silent "any".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filters: Option<MethodFilters>,
    /// The run's marker plan (the step-4 ranking route's result, copied by the
    /// UI — single-marker-choice round 1b): with it, a no-list method
    /// (`single` / `multi` k / `any` with no fixed list) is evaluated on its
    /// PLANNED markers, the plan's refusal (`leave_out` / a ranking error / a
    /// chosen marker the file lacks) is the verdict's reason, and the
    /// coverage/draw checks use those markers. Absent = exactly today's
    /// verdicts (the count rule over the file's markers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marker_plan: Option<crate::modules::execution_engine::marker_rank::PlanBlock>,
    /// The run kind the rows' `estimated_seconds` are for (see
    /// [`EstimateRequest::mode`]): `train` on the method-chosen screen (a
    /// learning run — a row for a method that learns AND returns its own
    /// chance carries the cross-check time factor; a fitted score-only or
    /// fixed-rule method keeps today's number), `reuse` or absent = today's
    /// numbers exactly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<EstimateMode>,
}

/// The eligibility request body — a tagged union carrying exactly one of the two
/// request kinds (`{"preview": …}` or `{"inventory": …}`).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum EligibilityRequest {
    Preview {
        preview: PreviewEligibilityRequest,
    },
    Inventory {
        inventory: InventoryEligibilityRequest,
    },
}

/// The three-method eligibility verdict vocabulary (the board's "Can run / Can
/// run for some patients / Cannot run").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EligibilityStatus {
    CanRun,
    CanRunSome,
    CannotRun,
}

/// The eligibility reason-code vocabulary — the FIXED, structured set of 21
/// codes a method verdict can carry. Display text is the consumer's; a renderer
/// switches on the code, so the set is closed and documented here (PROV-MC-5's
/// acceptance: every emitted code is one of these — consumers can never meet an
/// undocumented code).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum ReasonCode {
    /// A required standard-id marker is absent from the inventory.
    #[serde(rename = "REQUIRED_MARKER_MISSING")]
    RequiredMarkerMissing,
    /// A required board marker group is unchecked (preview body only).
    #[serde(rename = "MARKER_GROUP_MISSING")]
    MarkerGroupMissing,
    /// The method needs a detection call and the inventory has none.
    #[serde(rename = "DETECTION_CALL_MISSING")]
    DetectionCallMissing,
    /// Too few patients meet the method's minimum-draws rule.
    #[serde(rename = "MIN_DRAWS_UNMET")]
    MinDrawsUnmet,
    /// A covariate the method needs is absent from the inventory.
    #[serde(rename = "COVARIATE_MISSING")]
    CovariateMissing,
    /// A required covariate is absent (methods with `covariates: required`).
    #[serde(rename = "COVARIATE_REQUIRED_UNMET")]
    CovariateRequiredUnmet,
    /// A present marker's unit family differs from the method's.
    #[serde(rename = "UNIT_MISMATCH")]
    UnitMismatch,
    /// The last available draw falls after the decision day.
    #[serde(rename = "DECISION_DAY_UNMET")]
    DecisionDayUnmet,
    /// The method carries no runnable env image.
    #[serde(rename = "NOT_RUNNABLE")]
    NotRunnable,
    /// The method has no published environment image available (the
    /// app's env manifest carries no host-arch entry) — the run would fail at
    /// start, so the verdict names it in advance and the run row carries the
    /// SAME code (one vocabulary, CONS-EE-10; the catalogue still lists the
    /// method — the environment is the missing half).
    #[serde(rename = "ENV_IMAGE_MISSING")]
    EnvImageMissing,
    /// No method can run: the method runner is not available (Windows: WSL
    /// 2 is missing, too old, turned off by policy, or the app's WSL runtime
    /// is missing) — the run would fail at start with
    /// `SANDBOX_WSL_UNAVAILABLE`, so every method is marked in
    /// advance and the run row carries the SAME code (the run-start stage,
    /// like [`EnvImageMissing`]).
    #[serde(rename = "RUNNER_UNAVAILABLE")]
    RunnerUnavailable,
    /// The method's task needs an outcome column the file lacks.
    #[serde(rename = "TASK_INCOMPATIBLE")]
    TaskIncompatible,
    /// A response method without `responder` / `response_day` columns.
    #[serde(rename = "RESPONSE_LABEL_MISSING")]
    ResponseLabelMissing,
    /// A survival method without event / survival-day columns.
    #[serde(rename = "SURVIVAL_OUTCOME_MISSING")]
    SurvivalOutcomeMissing,
    /// The method takes an exact number of markers (one, or its panel's
    /// count) and the file gives it a different number: the run engine's
    /// marker rule (`bundle::method_marker_set`) would refuse the run with
    /// `BUNDLE_MARKER_COUNT_UNMET`, so the verdict hides the method instead.
    /// Params: `expected`, `found`, `file_markers` (the file's own main-marker
    /// count, companions excluded), `markers` (the file markers it would get).
    #[serde(rename = "MARKER_COUNT_UNMET")]
    MarkerCountUnmet,
    /// The method's disease fact excludes the filters' answered disease node
    /// (the filter-answer filter; a HARD reason — the verdict is `cannot_run`).
    /// Params: `made_for` (the method's disease groups joined, or its scope
    /// when the scope is coarser than `group`), `answer` (the answered node id).
    #[serde(rename = "DISEASE_NOT_MATCHED")]
    DiseaseNotMatched,
    /// The method's stated or inferred treatment classes share NO class with
    /// the filters' ticked classes (the filter-answer filter; a HARD reason).
    /// A `not-stated` method never gets this reason. Params: `made_for` (the
    /// method's classes joined), `answer` (the ticked classes joined).
    #[serde(rename = "TREATMENT_NOT_MATCHED")]
    TreatmentNotMatched,
    /// The method is not offered under the filters' answered group: its own
    /// group differs from the answered choice AND no output it declares serves
    /// the choice (the filter-answer filter; a HARD reason). Params:
    /// `predicts` (the method's group), `answer` (the answered group).
    #[serde(rename = "OUTCOME_NOT_MATCHED")]
    OutcomeNotMatched,
    /// The person chose to leave the no-list methods out (the step-3 choice
    /// `leave_out`): a method that picks its markers from the file is not
    /// run at all. Params: none.
    #[serde(rename = "MARKERS_LEFT_OUT")]
    MarkersLeftOut,
    /// The file's markers cannot be ranked for the run (fewer than 10 ranking
    /// patients / no 80 % coverage / no outcome column), so a no-list method
    /// cannot run on this file. Params: `code` (the ranking code,
    /// `MARKER_RANKING_TOO_FEW` / `MARKER_RANKING_NO_COVERAGE` /
    /// `MARKER_RANKING_NO_OUTCOME`) and `message` (the ranking error's text).
    #[serde(rename = "MARKER_RANKING_UNAVAILABLE")]
    MarkerRankingUnavailable,
    /// The chosen marker is not one of the file's main markers (absent, or a
    /// detection companion) — the run engine refuses the selection
    /// (`BUNDLE_MARKER_NOT_IN_FILE`), so the verdict says so. Params:
    /// `marker` (the chosen name).
    #[serde(rename = "MARKER_NOT_IN_FILE")]
    MarkerNotInFile,
}

impl ReasonCode {
    /// The closed code vocabulary, in documentation order — the compile-time
    /// constant the vocabulary test pins (TEST-MC-27).
    pub const ALL: [ReasonCode; 21] = [
        ReasonCode::RequiredMarkerMissing,
        ReasonCode::MarkerGroupMissing,
        ReasonCode::DetectionCallMissing,
        ReasonCode::MinDrawsUnmet,
        ReasonCode::CovariateMissing,
        ReasonCode::CovariateRequiredUnmet,
        ReasonCode::UnitMismatch,
        ReasonCode::DecisionDayUnmet,
        ReasonCode::NotRunnable,
        ReasonCode::EnvImageMissing,
        ReasonCode::RunnerUnavailable,
        ReasonCode::TaskIncompatible,
        ReasonCode::ResponseLabelMissing,
        ReasonCode::SurvivalOutcomeMissing,
        ReasonCode::MarkerCountUnmet,
        ReasonCode::DiseaseNotMatched,
        ReasonCode::TreatmentNotMatched,
        ReasonCode::OutcomeNotMatched,
        ReasonCode::MarkersLeftOut,
        ReasonCode::MarkerRankingUnavailable,
        ReasonCode::MarkerNotInFile,
    ];

    /// The code's wire string.
    pub fn as_str(self) -> &'static str {
        match self {
            ReasonCode::RequiredMarkerMissing => "REQUIRED_MARKER_MISSING",
            ReasonCode::MarkerGroupMissing => "MARKER_GROUP_MISSING",
            ReasonCode::DetectionCallMissing => "DETECTION_CALL_MISSING",
            ReasonCode::MinDrawsUnmet => "MIN_DRAWS_UNMET",
            ReasonCode::CovariateMissing => "COVARIATE_MISSING",
            ReasonCode::CovariateRequiredUnmet => "COVARIATE_REQUIRED_UNMET",
            ReasonCode::UnitMismatch => "UNIT_MISMATCH",
            ReasonCode::DecisionDayUnmet => "DECISION_DAY_UNMET",
            ReasonCode::NotRunnable => "NOT_RUNNABLE",
            ReasonCode::EnvImageMissing => "ENV_IMAGE_MISSING",
            ReasonCode::RunnerUnavailable => "RUNNER_UNAVAILABLE",
            ReasonCode::TaskIncompatible => "TASK_INCOMPATIBLE",
            ReasonCode::ResponseLabelMissing => "RESPONSE_LABEL_MISSING",
            ReasonCode::SurvivalOutcomeMissing => "SURVIVAL_OUTCOME_MISSING",
            ReasonCode::MarkerCountUnmet => "MARKER_COUNT_UNMET",
            ReasonCode::DiseaseNotMatched => "DISEASE_NOT_MATCHED",
            ReasonCode::TreatmentNotMatched => "TREATMENT_NOT_MATCHED",
            ReasonCode::OutcomeNotMatched => "OUTCOME_NOT_MATCHED",
            ReasonCode::MarkersLeftOut => "MARKERS_LEFT_OUT",
            ReasonCode::MarkerRankingUnavailable => "MARKER_RANKING_UNAVAILABLE",
            ReasonCode::MarkerNotInFile => "MARKER_NOT_IN_FILE",
        }
    }
}

/// One structured reason of a method verdict — code + per-code params (the
/// display strings are built from these by the consumer; the params keys are
/// per-code and rendered by the consumer's copy).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Reason {
    pub code: ReasonCode,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, serde_json::Value>,
    /// The board group the reason belongs to, when the reason is group-scoped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
}

/// A required marker the inventory lacks (listed with its group for the B-screen
/// reason list and the per-marker decision-day reasons).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct MissingMarker {
    pub id: String,
    pub id_system: String,
    pub display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
}

/// A board group a method needs and the file/preview does not provide.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct MissingGroup {
    pub group_id: String,
    pub display_name: String,
}

/// Per-patient coverage aggregate (no per-patient payload in the response —
/// coverage facts only).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
pub struct Coverage {
    pub eligible: u32,
    pub total: u32,
    pub fraction: f64,
}

/// The minimum-draws verdict for a method (the board's "needs N draws; M of K
/// have them").
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
pub struct MinDraws {
    pub required: u32,
    pub met: u32,
    pub unmet_patients: u32,
}

/// One method's eligibility verdict.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct MethodEligibility {
    pub id: String,
    pub status: EligibilityStatus,
    pub reasons: Vec<Reason>,
    pub missing_markers: Vec<MissingMarker>,
    pub missing_groups: Vec<MissingGroup>,
    pub coverage: Coverage,
    pub min_draws: MinDraws,
    pub estimated_seconds: f64,
    pub estimate_quality: TimingQuality,
}

/// The eligibility response — per-method verdicts plus the screen-B totals.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct EligibilityResponse {
    pub methods: Vec<MethodEligibility>,
    pub total_fit: u32,
    pub total_some: u32,
    pub total_cannot: u32,
    /// The `cannot_run` methods whose reason is
    /// [`ReasonCode::EnvImageMissing`] or [`ReasonCode::RunnerUnavailable`] —
    /// the count of catalogue methods that cannot start (no published
    /// environment available, or no method runner: Windows, WSL 2), each
    /// method counted once, so the list header can say how many exist while
    /// still listing them.
    pub total_no_env: u32,
    /// The sequence of the method list the verdicts come from (the HTTP surface
    /// fills it; the pure engine leaves it out). A screen sends it back when it
    /// starts a run (`409 METHOD_LIST_CHANGED` on another list).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method_list_sequence: Option<u64>,
}

// ─────────────────────────────────────────────────────────────────────────────
// PROV-MC-6 — POST /api/methods/estimate
// ─────────────────────────────────────────────────────────────────────────────

/// The run kind an estimate concerns — the only input the cross-check time
/// factor depends on. `train` is a learning run (the method is fitted on the
/// uploaded cohort and the shown chances are cross-checked); `reuse` is a
/// saved-model predict (no fit, no cross-check).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EstimateMode {
    /// A learning run: a method that learns from the cohort AND returns its
    /// own chance runs its fit four times — once on all patients and three
    /// more times on a fold's training part — to check its chances, so its
    /// estimate carries [`calibration::CROSSCHECK_TIME_FACTOR`] when the app
    /// has not measured it. A fitted method that returns only a score (no
    /// own chance) and every fixed-rule method keep today's number — their
    /// cost did not change with the cross-check.
    Train,
    /// A saved-model reuse run: the model predicts with no fit — the
    /// estimate is the pre-cross-check numbers, exactly as before.
    Reuse,
}

/// The estimate request: which methods, on how many patients, on how many
/// CPUs, running `at_a_time` lanes.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct EstimateRequest {
    pub method_ids: Vec<String>,
    pub patients: u32,
    /// The CPU count an estimate is scaled to. Absent (or `null`) means the
    /// run's own resolution — the host's detected CPUs ([`estimate::host_cpus`],
    /// the ONE implementation the execution engine's run-start detection also
    /// calls), so the bar and the running header always employ the same count.
    /// A present value is used as posted (0 is rejected).
    #[serde(default)]
    pub cpus: Option<u32>,
    /// Defaults to [`DEFAULT_ESTIMATE_AT_A_TIME`] when omitted.
    #[serde(default = "default_estimate_at_a_time")]
    pub at_a_time: u32,
    /// The run kind the numbers are estimated for: `train` (a learning run —
    /// a method that learns AND returns its own chance is cross-fitted, see
    /// [`calibration::CROSSCHECK_TIME_FACTOR`]; a fitted score-only or
    /// fixed-rule method keeps today's number) or `reuse` (a saved-model
    /// predict). Absent (or `null`) is exactly today's estimate — no
    /// cross-check factor and the full calibration snapshot — so existing
    /// callers keep their numbers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<EstimateMode>,
}

fn default_estimate_at_a_time() -> u32 {
    DEFAULT_ESTIMATE_AT_A_TIME
}

/// One method's estimate.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct MethodEstimate {
    pub id: String,
    pub estimated_seconds: f64,
    pub estimate_quality: TimingQuality,
}

/// The estimate response: per-method seconds, the plain sum, and the
/// longest-processing-time schedule total over the `at_a_time` lanes (the
/// bottom-bar "about X minutes in total"). `cpus` is the
/// count actually used (the posted value, or the run's own resolution —
/// [`estimate::host_cpus`] — when omitted), so the consumer can show the
/// number the estimate was scaled to.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct EstimateResponse {
    pub methods: Vec<MethodEstimate>,
    pub total_seconds: f64,
    pub schedule_seconds: f64,
    pub at_a_time: u32,
    pub cpus: u32,
}

/// The wire contracts stay generate-able: every request/response schema is
/// emitted into the openapi spec by the regen, so a schemars limitation (e.g.
/// on the untagged union) must surface HERE, not at the first regen that
/// references the types. The enum wire strings are asserted out of the
/// generated schema — the strings consumers switch on are those listed in the
/// vocabulary (the serde side is pinned by the catalogue-load tests).
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_types_generate_schemas() {
        let _ = schemars::schema_for!(MethodListResponse);
        let _ = schemars::schema_for!(MethodDetail);
        let _ = schemars::schema_for!(MarkerVocabularyResponse);
        let _ = schemars::schema_for!(PreviewEligibilityRequest);
        let _ = schemars::schema_for!(InventoryEligibilityRequest);
        let _ = schemars::schema_for!(MethodFilters);
        let _ = schemars::schema_for!(EligibilityRequest);
        let _ = schemars::schema_for!(EligibilityResponse);
        let _ = schemars::schema_for!(EstimateRequest);
        let _ = schemars::schema_for!(EstimateResponse);
        let _ = schemars::schema_for!(ReasonCode);
    }

    /// TEST-MC-27 (unit half): the reason-code vocabulary is a CLOSED compile-
    /// time set — exactly the 21 documented codes, each with a distinct wire
    /// string, so a consumer's per-code renderer can never meet an
    /// undocumented code and the serde side can never emit duplicates.
    #[test]
    fn reason_code_vocabulary_is_closed_and_distinct() {
        assert_eq!(ReasonCode::ALL.len(), 21, "the 21 documented codes");
        let mut wires: Vec<&str> = ReasonCode::ALL.iter().map(|c| c.as_str()).collect();
        wires.sort_unstable();
        wires.dedup();
        assert_eq!(wires.len(), 21, "wire strings are distinct");
        for code in ReasonCode::ALL {
            // The round-trip: serialize → deserialize must yield the same code
            // (the serde renames are the wire strings the engine emits).
            let json = serde_json::to_value(code).expect("serialize");
            let back: ReasonCode = serde_json::from_value(json.clone()).expect("deserialize");
            assert_eq!(back, code, "round-trip of {}", code.as_str());
            assert_eq!(json.as_str().expect("string"), code.as_str());
        }
    }

    #[test]
    fn enum_wire_strings_are_the_schema_strings() {        let s =
            serde_json::to_value(schemars::schema_for!(EligibilityStatus)).expect("serializable");
        let s = format!("{s}");
        assert!(
            s.contains("\"can_run\"")
                && s.contains("\"can_run_some\"")
                && s.contains("\"cannot_run\"")
        );

        let s = serde_json::to_value(schemars::schema_for!(ReasonCode)).expect("serializable");
        let s = format!("{s}");
        for code in ReasonCode::ALL {
            assert!(
                s.contains(code.as_str()),
                "schema must carry {}",
                code.as_str()
            );
        }

        let s = serde_json::to_value(schemars::schema_for!(MarkerSystem)).expect("serializable");
        let s = format!("{s}");
        assert!(s.contains("\"HGNC\"") && s.contains("\"UNIPROT\""));

        let s = serde_json::to_value(schemars::schema_for!(MethodGroup)).expect("serializable");
        let s = format!("{s}");
        assert!(s.contains("\"dynamic-risk\"") && s.contains("\"response-call\""));
    }

    /// The schema-2 `filter_options` enums are the closed kebab-case wire
    /// vocabulary (the strings the catalogue data and the filter client use).
    #[test]
    fn filter_option_wires_are_the_documented_kebab_case_strings() {
        let disease_cases: &[(DiseaseScope, &str)] = &[
            (DiseaseScope::Group, "group"),
            (DiseaseScope::Any, "any"),
            (DiseaseScope::AnySolidTumour, "any-solid-tumour"),
            (DiseaseScope::AnyCancer, "any-cancer"),
        ];
        for (value, wire) in disease_cases {
            assert_eq!(serde_json::to_value(*value).unwrap(), serde_json::json!(wire));
            let back: DiseaseScope = serde_json::from_value(serde_json::json!(wire)).expect(wire);
            assert_eq!(back, *value, "{wire}");
        }
        let treatment_cases: &[(TreatmentConfidence, &str)] = &[
            (TreatmentConfidence::Stated, "stated"),
            (TreatmentConfidence::Inferred, "inferred"),
            (TreatmentConfidence::NotStated, "not-stated"),
        ];
        for (value, wire) in treatment_cases {
            assert_eq!(serde_json::to_value(*value).unwrap(), serde_json::json!(wire));
            let back: TreatmentConfidence = serde_json::from_value(serde_json::json!(wire)).expect(wire);
            assert_eq!(back, *value, "{wire}");
        }
    }

    /// The estimate request's `mode` is OPTIONAL on the wire (absent = today's
    /// numbers exactly — old callers do not change) and spells `train`/`reuse`.
    #[test]
    fn estimate_mode_is_optional_and_wire_spelled() {
        let req = EstimateRequest {
            method_ids: vec!["m".to_string()],
            patients: 1,
            cpus: None,
            at_a_time: 3,
            mode: None,
        };
        let json = serde_json::to_value(&req).expect("serialize");
        assert!(json.get("mode").is_none(), "absent mode is OMITTED, never null");
        let back: EstimateRequest = serde_json::from_value(json).expect("deserialize");
        assert_eq!(back.mode, None);

        let req = EstimateRequest {
            mode: Some(EstimateMode::Train),
            ..req
        };
        let json = serde_json::to_value(&req).expect("serialize");
        assert_eq!(json["mode"], "train");
        let back: EstimateRequest = serde_json::from_value(json.clone()).expect("deserialize");
        assert_eq!(back.mode, Some(EstimateMode::Train));
        // A posted reuse stays reuse; an old client without the field still
        // parses (serde default).
        let json = serde_json::from_value::<EstimateRequest>(serde_json::json!({
            "method_ids": ["m"], "patients": 1
        }))
        .expect("an old body parses");
        assert_eq!(json.mode, None);
        let req = EstimateRequest {
            mode: Some(EstimateMode::Reuse),
            ..req
        };
        let json = serde_json::to_value(&req).expect("serialize");
        assert_eq!(json["mode"], "reuse");
    }

    /// The preview carries the method filters as THREE TOP-LEVEL fields (the
    /// flattening of [`MethodFilters`]); absent answers are skipped and parse
    /// back to `None`.
    #[test]
    fn preview_filters_are_three_top_level_fields() {
        let preview = PreviewEligibilityRequest {
            marker_groups: BTreeMap::new(),
            before_treatment: None,
            draws_during_treatment: None,
            last_draw_day: None,
            filters: MethodFilters {
                disease_group: Some("lung cancer".to_string()),
                treatment_classes: Some(vec!["chemotherapy".to_string()]),
                method_group: Some(MethodGroup::ResponseCall),
            },
            inventory: None,
            marker_plan: None,
        };
        let json = serde_json::to_value(&preview).expect("serialize");
        assert_eq!(json["disease_group"], "lung cancer");
        assert_eq!(json["treatment_classes"], serde_json::json!(["chemotherapy"]));
        assert_eq!(json["method_group"], "response-call");
        let back: PreviewEligibilityRequest = serde_json::from_value(json).expect("deserialize");
        assert_eq!(back.filters, preview.filters);

        // An unanswered filters block is ABSENT (never an assumed value), and
        // deserializes back to all-None.
        let empty = PreviewEligibilityRequest {
            marker_groups: BTreeMap::new(),
            before_treatment: None,
            draws_during_treatment: None,
            last_draw_day: None,
            filters: MethodFilters::default(),
            inventory: None,
            marker_plan: None,
        };
        let json = serde_json::to_value(&empty).expect("serialize");
        assert!(json.get("disease_group").is_none());
        assert!(json.get("treatment_classes").is_none());
        assert!(json.get("method_group").is_none());
    }

    /// The inventory carries the method filters as ONE `filters` object,
    /// skipped when absent — an absent answer means "any".
    #[test]
    fn inventory_filters_block_round_trips_and_is_skipped_when_absent() {
        let inv = InventoryEligibilityRequest {
            patients: 1,
            decision_day: 56.0,
            baseline_max_day: 0.0,
            markers: vec![],
            covariates: vec![],
            outcomes: None,
            filters: Some(MethodFilters {
                disease_group: Some("lung cancer".to_string()),
                ..Default::default()
            }),
            marker_plan: None,
            mode: None,
        };
        let json = serde_json::to_value(&inv).expect("serialize");
        assert_eq!(json["filters"]["disease_group"], "lung cancer");
        let back: InventoryEligibilityRequest = serde_json::from_value(json).expect("deserialize");
        assert_eq!(back.filters, inv.filters);

        let without = InventoryEligibilityRequest {
            filters: None,
            ..inv
        };
        let json = serde_json::to_value(&without).expect("serialize");
        assert!(json.get("filters").is_none(), "an absent filters block is skipped");

        // A body WITHOUT the `filters` key parses to `filters: None` — the wire
        // contract is "absent = any", not a hard default.
        let json = serde_json::json!({
            "patients": 1, "decision_day": 56.0, "baseline_max_day": 0.0,
            "markers": [], "covariates": []
        });
        let back: InventoryEligibilityRequest = serde_json::from_value(json).expect("parse");
        assert_eq!(back.filters, None);
    }
}
